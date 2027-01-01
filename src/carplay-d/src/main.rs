//! PlaidBox Native CarPlay Daemon (`carplay-d` v1.0.22)
//!
//! Pure-Rust, zero-dongle, offline-MFi wired USB (`nusb` + `smoltcp` NCM) & wireless
//! (`zbus` BlueZ + `wlan0` mDNS AirPlay + LAN upstream relay) CarPlay engine for Tesla INFOZ.
//! Exposes a zero-hop multi-netns HTTP/WebSocket API on `127.0.0.1:49530` across host + all 4
//! Tesla Chromium network namespaces.

mod bt_tesla;
mod car_ap;
mod mdns_tesla;
mod media_ws;
mod mfi_store;
mod netns;
mod selftest;
mod upstream_relay;
mod window_mgr;

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use base64::Engine as _;
use cars_airplay::{
    AirPlayConfig, AirPlayIdentity, AirPlayMediaHandler, AirPlaySession, AirPlaySessionListener, CarPlayMediaEngine,
    MediaSink, PairingStore,
};
use cars_core::net::{OsNetStack, ScopedAddress};
use cars_core::{Closeable, DuplexStream};
use cars_crypto::{OsRandom, RandomSource};
use cars_iap2::{CsmSession, Iap2WirelessControlResult, Iap2WirelessSecurity, WirelessControlArgs};
use cars_mfi::MfiAuthenticator;
use cars_platform::bluetooth::duplex::to_duplex_stream;
use cars_platform::bluetooth::select::iphone_candidates;
use cars_platform::{Bluetooth as _, PairingObserver};
use cars_session::carplay::config::CarPlayConfig;
use cars_session::carplay::link::{CarPlayLinks, reporting_feedback};
use cars_session::data::feed::NoPhoneDataTap;
use cars_session::discovery::bonjour::DesktopBonjour;
use cars_session::listener::AirPlayListener;
use cars_session::phone::{
    Dock, Insets, KnobInput, LinkStatus, MediaKey, PhoneConnection, PhoneLink, ScreenSpec, TouchMode, TouchPoint,
};
use cars_session::wired::bootstrap::{HostIds, WiredBootstrap};
use cars_session::wired::parts::DirectUsbParts;
use cars_session::wireless::bootstrap::{RETRY_DELAY_MILLIS as WIRELESS_RETRY_MS, WirelessBootstrap, WirelessCarPlay};
use cars_session::wireless::parts::{DesktopParts, IAP2_IPHONE_UUID, LastIphone, WirelessParts};
use cars_session::{
    SessionConfig, SessionError, WifiConfig, WirelessHotspotBackend, WirelessHotspotInfo, WirelessHotspotManager,
};
use cars_usb::direct::DirectPairRecords;
use cars_usb::{
    LockdownPairRecord, PairRecordSource, UsbConfigurationDesc, UsbDeviceHandle, UsbDeviceInfo, UsbError, UsbHost,
    UsbInterfaceHandle,
};
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::bt_tesla::{
    BtPairingPromptInfo, ManagedPhoneInfo, TeslaBluezBluetooth, TeslaWirelessProbe, cli_bt_post_wake,
    cli_bt_pre_off, cli_bt_rollback, ensure_bluez_adapter_powered_sync, ensure_isolated_bluez,
    has_native_bluez_bind_mounts, heal_native_bluez_after_s3, is_native_bt_switching,
    is_s3_suspend_in_progress, normalize_bt_mac, probe_tesla_wireless, set_bluez_discoverable_sync,
    set_native_bluez_mode, wait_bt_power_unlocked,
};
use crate::car_ap::{CAR_AP_IFACE, CAR_AP_IPV4, CarSoftApManager, CarSoftApStatus, is_softap_supported};
use crate::mdns_tesla::TeslaSharedMdns;
use crate::media_ws::{WS_TAG_CODEC_CONFIG, WS_TAG_VIDEO_FRAME, VideoStatsSnapshot, WebCodecsMediaSink};
use crate::mfi_store::{MfiStatus, MfiStore, QrPortalStatus, UploadMfiPayload};
use crate::netns::{NetnsStatus, spawn_multi_netns_acceptor};
use crate::selftest::{LiveSelfTest, run_cli_selftest};
use crate::upstream_relay::{UpstreamRelay, UpstreamRelayStatus};
use crate::window_mgr::{WindowManager, is_vehicle_display_sleeping};

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");
const CARPLAY_PORT: u16 = 49530;
const DATA_DIR: &str = "/opt/games/var/Plugin.carplay.native";
const SVC_RUN_DIR: &str = "/run/appstore/services/carplay.native";
const STATUSBAR_DIR: &str = "/run/appstore/statusbar";
const STATUSBAR_FILE: &str = "/run/appstore/statusbar/carplay.native.json";
const HEARTBEAT_FILE: &str = "/run/appstore/services/carplay.native/heartbeat.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CarPlayPrefs {
    /// "auto" | "wired" | "wireless" | "lan_relay"
    #[serde(default = "def_mode")]
    pub mode: String,
    #[serde(default = "def_width")]
    pub width: u32,
    #[serde(default = "def_height")]
    pub height: u32,
    #[serde(default = "def_fps")]
    pub fps: u32,
    /// 175 (4x3 big icons) | 240 (5x4 standard) | 320 (6x4 high density)
    #[serde(default = "def_width_mm")]
    pub width_mm: u32,
    #[serde(default)]
    pub hevc: bool,
    /// false (default v1.0.4+) = stream CarPlay PCM/AAC/Opus audio via WebAudio to Tesla speakers (left wheel controls volume)
    /// true = omit CarPlay audio output so audio stays on Tesla OEM Bluetooth (paired with appAudioBehavior=1)
    #[serde(default)]
    pub tesla_bt_audio_bypass: bool,
    #[serde(default)]
    pub audio_migrated_v104: bool,
    #[serde(default)]
    pub res_migrated_v106: bool,
    /// "contain" (1:1 aspect ratio, zero black bars at 16:10) | "fill" (stretch to fill viewport)
    #[serde(default = "def_canvas_fit")]
    pub canvas_fit: String,
    #[serde(default = "def_true")]
    pub statusbar_visible: bool,
    #[serde(default)]
    pub wifi_ssid: String,
    #[serde(default)]
    pub wifi_passphrase: String,
    #[serde(default)]
    pub iphone_bt_mac: String,
    #[serde(default)]
    pub uart_bt_tty: String,
    #[serde(default)]
    pub upstream_ws_url: String,
    /// When true, switches Tesla's front Bluetooth (`qca`/`qca-tcu`) to built-in BlueZ (`bluez-qca`/`bluez-tcu`)
    /// via a RAM-only bind mount over `/usr/bin/bt-type` for zero-dongle wireless CarPlay.
    #[serde(default)]
    pub native_bluez_mode: bool,
    /// When true (default on QCA6595 hardware), car creates a dedicated 5GHz virtual SoftAP (`ve-cp0`,
    /// `192.168.49.1/24`) with a routerless DHCPv4 server so iPhone joins automatically via Bluetooth
    /// iAP2 without turning on Personal Hotspot and keeps its own 5G cellular data for internet.
    #[serde(default = "def_true")]
    pub car_softap_enabled: bool,
    /// User's selected wireless transport channel: "car_ap" (dedicated 5GHz ve-cp0 SoftAP) |
    /// "shared_wifi" (car wlan0 joined to shared hotspot / router / portable Wi-Fi).
    /// Persisted across wireless off/on toggles so switching wireless off never resets shared_wifi.
    #[serde(default)]
    pub wireless_net_mode: String,
    #[serde(default)]
    pub net_mode_migrated_v117: bool,
    #[serde(default)]
    pub car_softap_ssid: String,
    #[serde(default)]
    pub car_softap_passphrase: String,
}

fn def_mode() -> String { "auto".to_owned() }
fn def_width() -> u32 { 1920 }
fn def_height() -> u32 { 1200 }
fn def_fps() -> u32 { 60 }
fn def_width_mm() -> u32 { 240 }
fn def_canvas_fit() -> String { "contain".to_owned() }
fn def_true() -> bool { true }

impl Default for CarPlayPrefs {
    fn default() -> Self {
        Self {
            mode: def_mode(),
            width: def_width(),
            height: def_height(),
            fps: def_fps(),
            width_mm: def_width_mm(),
            hevc: false,
            tesla_bt_audio_bypass: false,
            audio_migrated_v104: true,
            res_migrated_v106: true,
            canvas_fit: def_canvas_fit(),
            statusbar_visible: true,
            wifi_ssid: String::new(),
            wifi_passphrase: String::new(),
            iphone_bt_mac: String::new(),
            uart_bt_tty: String::new(),
            upstream_ws_url: String::new(),
            native_bluez_mode: false,
            car_softap_enabled: true,
            wireless_net_mode: "car_ap".to_owned(),
            net_mode_migrated_v117: true,
            car_softap_ssid: String::new(),
            car_softap_passphrase: String::new(),
        }
    }
}

fn generate_default_softap_ssid() -> String {
    let mut b = [0u8; 2];
    OsRandom.fill(&mut b);
    format!("Tesla-CarPlay-{:02X}{:02X}", b[0], b[1])
}

fn generate_default_softap_passphrase() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghjkmnpqrstuvwxyz23456789";
    let mut raw = [0u8; 10];
    OsRandom.fill(&mut raw);
    raw.iter()
        .map(|&v| ALPHABET[(v as usize) % ALPHABET.len()] as char)
        .collect()
}

impl CarPlayPrefs {
    pub(crate) fn sanitize(&mut self) -> bool {
        let mut dirty = false;
        let sw = self.width.clamp(800, 2560) & !1;
        let sh = self.height.clamp(480, 1600) & !1;
        if sw != self.width || sh != self.height {
            self.width = sw;
            self.height = sh;
            dirty = true;
        }
        if self.mode != "auto"
            && self.mode != "wired"
            && self.mode != "wireless"
            && self.mode != "lan_relay"
        {
            self.mode = "auto".to_owned();
            dirty = true;
        }
        if self.canvas_fit != "contain" && self.canvas_fit != "fill" {
            self.canvas_fit = "contain".to_owned();
            dirty = true;
        }
        if self.wireless_net_mode != "car_ap" && self.wireless_net_mode != "shared_wifi" {
            self.wireless_net_mode = if !self.car_softap_enabled && self.mode != "wired" {
                "shared_wifi".to_owned()
            } else {
                "car_ap".to_owned()
            };
            dirty = true;
        }
        if self.mode != "wired" {
            let want_ap = self.wireless_net_mode == "car_ap";
            if self.car_softap_enabled != want_ap {
                self.car_softap_enabled = want_ap;
                dirty = true;
            }
        }
        if self.car_softap_ssid.trim().is_empty() {
            self.car_softap_ssid = generate_default_softap_ssid();
            dirty = true;
        }
        if self.car_softap_passphrase.len() < 8 {
            self.car_softap_passphrase = generate_default_softap_passphrase();
            dirty = true;
        }
        dirty
    }

    pub(crate) fn load(path: &Path) -> Self {
        let mut p: Self = fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut dirty = false;
        if !p.audio_migrated_v104 {
            p.tesla_bt_audio_bypass = false;
            p.audio_migrated_v104 = true;
            dirty = true;
        }
        if !p.res_migrated_v106 {
            if (p.width == 1920 && p.height == 1080) || p.width < 800 || p.height < 480 {
                p.width = 1920;
                p.height = 1200;
            }
            p.res_migrated_v106 = true;
            dirty = true;
        }
        if !p.net_mode_migrated_v117 {
            if !p.car_softap_enabled && p.mode != "wired" {
                p.wireless_net_mode = "shared_wifi".to_owned();
            } else if p.wireless_net_mode != "shared_wifi" {
                p.wireless_net_mode = "car_ap".to_owned();
            }
            p.net_mode_migrated_v117 = true;
            dirty = true;
        }
        if p.sanitize() {
            dirty = true;
        }
        if dirty {
            p.save(path);
        }
        p
    }

    pub(crate) fn redacted_for_api(&self) -> Self {
        let mut copy = self.clone();
        copy.wifi_passphrase.clear();
        copy.car_softap_passphrase.clear();
        copy
    }

    fn save(&self, path: &Path) {
        if let Ok(s) = serde_json::to_string_pretty(self) {
            write_file_atomic(path, s.as_bytes());
        }
    }
}

/// Gate automatic Car SoftAP (`ve-cp0`) / TCU `ToggleSap(true)` bring-up so a fresh install
/// (where `mode="auto"`, `car_softap_enabled=true`, and `native_bluez_mode=false`) NEVER spins up
/// a hotspot or hijacks the car's OEM TCU Wi-Fi Hotspot behind the user's back before Wireless
/// CarPlay Bluetooth is actually enabled or a USB Bluetooth dongle is attached.
pub(crate) fn should_run_car_softap_given(
    prefs: &CarPlayPrefs,
    softap_supported: bool,
    probe: &TeslaWirelessProbe,
) -> bool {
    if !prefs.car_softap_enabled || !softap_supported {
        return false;
    }
    if prefs.mode == "wired" || prefs.mode == "lan_relay" {
        return false;
    }
    prefs.mode == "wireless"
        || prefs.native_bluez_mode
        || probe.native_bluez_active
        || probe.bluez_dbus_ready
        || !probe.usb_bt_dongles.is_empty()
}

fn should_run_car_softap(prefs: &CarPlayPrefs, probe: &TeslaWirelessProbe) -> bool {
    should_run_car_softap_given(prefs, is_softap_supported(), probe)
}

fn write_file_atomic(path: &Path, data: &[u8]) {
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if fs::write(&tmp, data).is_ok() {
        if fs::rename(&tmp, path).is_err() {
            let _ = fs::remove_file(&tmp);
            let _ = fs::write(path, data);
        }
    } else {
        let _ = fs::write(path, data);
    }
}

#[derive(Clone, Debug, Serialize)]
struct UsbBusDevice {
    bus_dev: String,
    vid_pid: String,
    product: String,
    speed: String,
    authorized: bool,
    is_apple: bool,
    is_internal: bool,
    is_hub: bool,
    is_storage: bool,
}

// ---------------- Resilient Tesla USB Host (Handles Plug Bounce, 0x52 Disconnect-on-Accept & Sysfs Settle) ----------------

pub(crate) fn has_apple_usb_in_sysfs() -> bool {
    let Ok(rd) = fs::read_dir("/sys/bus/usb/devices") else {
        return false;
    };
    for entry in rd.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        if !fname.as_bytes().first().is_some_and(|b| b.is_ascii_digit()) || fname.contains(':') {
            continue;
        }
        if read_sys_attr(&entry.path(), "idVendor").eq_ignore_ascii_case("05ac") {
            return true;
        }
    }
    false
}

fn authorize_and_read_apple_sysfs() -> (bool, HashMap<String, String>) {
    let mut any_apple = false;
    let mut serials = HashMap::new();
    let Ok(rd) = fs::read_dir("/sys/bus/usb/devices") else {
        return (false, serials);
    };
    for entry in rd.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        if !fname.as_bytes().first().is_some_and(|b| b.is_ascii_digit()) || fname.contains(':') {
            continue;
        }
        let p = entry.path();
        if !read_sys_attr(&p, "idVendor").eq_ignore_ascii_case("05ac") {
            continue;
        }
        any_apple = true;
        if read_sys_attr(&p, "authorized") == "0" {
            let _ = fs::write(p.join("authorized"), "1");
        }
        if read_sys_attr(&p, "power/control") != "on" {
            let _ = fs::write(p.join("power/control"), "on");
        }
        let autosuspend_path = p.join("power/autosuspend_delay_ms");
        if autosuspend_path.exists() && read_sys_attr(&p, "power/autosuspend_delay_ms") != "-1" {
            let _ = fs::write(autosuspend_path, "-1");
        }
        let ser = read_sys_attr(&p, "serial");
        if !ser.is_empty() {
            let bus = read_sys_attr(&p, "busnum").parse::<u32>().ok();
            let dev = read_sys_attr(&p, "devnum").parse::<u32>().ok();
            if let (Some(b), Some(d)) = (bus, dev) {
                serials.insert(format!("{b:03}:{d:03}"), ser.clone());
                serials.insert(format!("{b}:{d:03}"), ser);
            }
        }
    }
    (any_apple, serials)
}

struct ResilientTeslaUsbHost {
    inner: Arc<dyn UsbHost>,
    first_seen: Mutex<HashMap<String, Instant>>,
    /// Keyed by reset-stable identifier (iPhone serial if available, else USB bus ID without devnum)
    /// so post-reset devnum increments (`001:004 -> 001:005`) cannot bypass the cooldown/cap.
    pid_1905_resets: Mutex<HashMap<String, (Option<Instant>, u32)>>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
}

impl ResilientTeslaUsbHost {
    fn open_host(on_log: Arc<dyn Fn(String) + Send + Sync>) -> Result<Arc<dyn UsbHost>, UsbError> {
        let inner = cars_platform::usb_host()?;
        Ok(Arc::new(Self {
            inner,
            first_seen: Mutex::new(HashMap::new()),
            pid_1905_resets: Mutex::new(HashMap::new()),
            on_log,
        }))
    }
}

/// Sends `USBDEVFS_RESET` (`0x5514`) to an Apple `05ac:1905` (CDC-NCM-only non-CarPlay PID)
/// device node so iOS cleanly re-enumerates back to standard `05ac:12a8` for CarPlay bring-up.
fn try_reset_apple_1905_usbfs(bus_dev_key: &str) -> bool {
    use std::os::fd::{FromRawFd, OwnedFd};
    const USBDEVFS_RESET: libc::c_ulong = 0x5514;

    let mut targets: Vec<(u32, u32)> = Vec::new();
    if let Some((b_s, d_s)) = bus_dev_key.split_once(':')
        && let (Ok(b), Ok(d)) = (b_s.trim().parse::<u32>(), d_s.trim().parse::<u32>())
    {
        targets.push((b, d));
    }
    if targets.is_empty()
        && let Ok(rd) = fs::read_dir("/sys/bus/usb/devices")
    {
        for entry in rd.flatten() {
            let fname = entry.file_name().to_string_lossy().to_string();
            if !fname.as_bytes().first().is_some_and(|b| b.is_ascii_digit()) || fname.contains(':') {
                continue;
            }
            let p = entry.path();
            if read_sys_attr(&p, "idVendor").eq_ignore_ascii_case("05ac")
                && read_sys_attr(&p, "idProduct").eq_ignore_ascii_case("1905")
                && let (Ok(b), Ok(d)) = (
                    read_sys_attr(&p, "busnum").parse::<u32>(),
                    read_sys_attr(&p, "devnum").parse::<u32>(),
                )
            {
                targets.push((b, d));
            }
        }
    }

    let mut any_ok = false;
    for (bus, dev) in targets {
        let dev_path = format!("/dev/bus/usb/{bus:03}/{dev:03}");
        let Ok(c_path) = std::ffi::CString::new(dev_path) else {
            continue;
        };
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            continue;
        }
        let _guard = unsafe { OwnedFd::from_raw_fd(fd) };
        if unsafe { libc::ioctl(fd, USBDEVFS_RESET as libc::Ioctl, 0 as libc::c_int) } == 0 {
            any_ok = true;
        }
    }
    any_ok
}

impl UsbHost for ResilientTeslaUsbHost {
    fn devices(&self) -> Result<Vec<UsbDeviceInfo>, UsbError> {
        let (any_apple, mut serial_map) = authorize_and_read_apple_sysfs();
        if !any_apple {
            let mut seen = self.first_seen.lock();
            if !seen.is_empty() {
                seen.clear();
            }
            self.pid_1905_resets.lock().clear();
            return Ok(Vec::new());
        }
        let mut devs = self.inner.devices()?;

        // Auto-recover iPhones trapped in non-CarPlay CDC-NCM PID `05ac:1905` via rate-limited USBDEVFS_RESET
        // and filter `0x1905` out of `IphoneUsbHost` discovery (it lacks USBMUX/iAP2 and cannot handle 0x52).
        let now = Instant::now();
        let pid_1905_items: Vec<(String, String)> = devs
            .iter()
            .filter(|d| d.vendor_id == 0x05ac && d.product_id == 0x1905)
            .map(|d| {
                let stable_id = d
                    .serial
                    .clone()
                    .or_else(|| serial_map.get(&d.key).cloned())
                    .unwrap_or_else(|| format!("bus:{}", d.key.split(':').next().unwrap_or(&d.key)));
                (stable_id, d.key.clone())
            })
            .collect();
        let has_normal_apple = devs
            .iter()
            .any(|d| d.vendor_id == 0x05ac && d.product_id != 0x1905);
        {
            let mut resets = self.pid_1905_resets.lock();
            if has_normal_apple && pid_1905_items.is_empty() {
                resets.clear();
            }
            for (stable_id, key) in &pid_1905_items {
                let entry = resets.entry(stable_id.clone()).or_insert((None, 0));
                let cooled_down = entry
                    .0
                    .is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_secs(6));
                if entry.1 < 2 && cooled_down {
                    entry.0 = Some(now);
                    entry.1 += 1;
                    let attempt = entry.1;
                    let reset_ok = try_reset_apple_1905_usbfs(key);
                    (self.on_log)(format!(
                        "[有线 USB] 检测到 iPhone 处于非 CarPlay NCM 状态 (05ac:1905, {key})，已发送 USB 端口复位 ({attempt}/2, ok={reset_ok}) 切回 CarPlay 握手模式"
                    ));
                }
            }
        }
        devs.retain(|d| !(d.vendor_id == 0x05ac && d.product_id == 0x1905));

        // Stabilize newly inserted Apple devices (~320ms) so plug-in contact bounce & sysfs serial
        // attributes finish populating before IphoneUsbHost sends 0x52 or compares serials.
        let apple_keys: Vec<String> = devs
            .iter()
            .filter(|d| d.vendor_id == 0x05ac)
            .map(|d| d.key.clone())
            .collect();
        let need_settle = {
            let mut seen = self.first_seen.lock();
            seen.retain(|k, _| apple_keys.contains(k));
            let mut wait_needed = false;
            for d in &devs {
                if d.vendor_id != 0x05ac {
                    continue;
                }
                let first = *seen.entry(d.key.clone()).or_insert(now);
                if first.elapsed() < Duration::from_millis(320) || d.serial.is_none() {
                    wait_needed = true;
                }
            }
            wait_needed
        };

        if need_settle {
            let deadline = Instant::now() + Duration::from_millis(320);
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(80));
                let (_apple, next_serials) = authorize_and_read_apple_sysfs();
                serial_map = next_serials;
                if let Ok(next) = self.inner.devices() {
                    devs = next;
                }
                let all_have_serial = devs
                    .iter()
                    .filter(|d| d.vendor_id == 0x05ac)
                    .all(|d| d.serial.is_some() || serial_map.contains_key(&d.key));
                let all_old_enough = {
                    let seen = self.first_seen.lock();
                    devs.iter()
                        .filter(|d| d.vendor_id == 0x05ac)
                        .all(|d| seen.get(&d.key).is_some_and(|t| t.elapsed() >= Duration::from_millis(280)))
                };
                if all_have_serial && all_old_enough {
                    break;
                }
            }
        }

        for d in &mut devs {
            if d.vendor_id == 0x05ac && d.serial.is_none()
                && let Some(ser) = serial_map.get(&d.key)
            {
                d.serial = Some(ser.clone());
            }
        }
        Ok(devs)
    }

    fn open(&self, device: &UsbDeviceInfo) -> Result<Arc<dyn UsbDeviceHandle>, UsbError> {
        let _ = authorize_and_read_apple_sysfs();
        let raw_handle = match self.inner.open(device) {
            Ok(h) => h,
            Err(UsbError::DeviceUnavailable(orig)) if device.vendor_id == 0x05ac => {
                let deadline = Instant::now() + Duration::from_millis(2_500);
                let mut found_h = None;
                while Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(120));
                    let _ = authorize_and_read_apple_sysfs();
                    let Ok(devs) = self.inner.devices() else { continue };
                    let apple_devs: Vec<UsbDeviceInfo> = devs
                        .into_iter()
                        .filter(|d| d.vendor_id == 0x05ac)
                        .collect();
                    let candidate = apple_devs
                        .iter()
                        .find(|cand| device.serial.is_some() && cand.serial == device.serial)
                        .or_else(|| {
                            if device.serial.is_none() || apple_devs.len() == 1 {
                                apple_devs.first()
                            } else {
                                None
                            }
                        });
                    if let Some(cand) = candidate
                        && let Ok(h) = self.inner.open(cand)
                    {
                        found_h = Some(h);
                        break;
                    }
                }
                match found_h {
                    Some(h) => h,
                    None => return Err(UsbError::DeviceUnavailable(orig)),
                }
            }
            Err(e) => return Err(e),
        };
        Ok(Arc::new(ResilientTeslaUsbDevice {
            inner: raw_handle,
            host: self.inner.clone(),
            on_log: self.on_log.clone(),
        }))
    }
}

struct ResilientTeslaUsbDevice {
    inner: Arc<dyn UsbDeviceHandle>,
    host: Arc<dyn UsbHost>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
}

impl ResilientTeslaUsbDevice {
    fn key_still_attached(&self, key: &str) -> bool {
        self.host
            .devices()
            .map(|devs| devs.iter().any(|d| d.key == key && d.vendor_id == 0x05ac))
            .unwrap_or(false)
    }
}

fn is_transient_usb_err(err: &UsbError) -> bool {
    match err {
        UsbError::DeviceUnavailable(_) | UsbError::TimedOut(_) | UsbError::Protocol(_) | UsbError::Io(_) => true,
        UsbError::Cancelled(_)
        | UsbError::PermissionDenied(_)
        | UsbError::InvalidArgument(_)
        | UsbError::Unsupported(_)
        | UsbError::Security(_)
        | UsbError::Pairing(_)
        | UsbError::IllegalState(_)
        | UsbError::ShortWrite { .. } => false,
    }
}

impl UsbDeviceHandle for ResilientTeslaUsbDevice {
    fn info(&self) -> UsbDeviceInfo {
        self.inner.info()
    }

    fn configurations(&self) -> Result<Vec<UsbConfigurationDesc>, UsbError> {
        self.inner.configurations()
    }

    fn active_configuration(&self) -> Result<u8, UsbError> {
        self.inner.active_configuration()
    }

    fn set_configuration(&self, value: u8) -> Result<(), UsbError> {
        const BACKOFFS_MS: [u64; 4] = [80, 140, 220, 320];
        let key = self.inner.info().key;
        let mut last_err = None;
        for attempt in 0..=BACKOFFS_MS.len() {
            match self.inner.set_configuration(value) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    let retryable = is_transient_usb_err(&e);
                    last_err = Some(e);
                    if !retryable || attempt >= BACKOFFS_MS.len() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(BACKOFFS_MS[attempt]));
                    if !self.key_still_attached(&key) {
                        break;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| UsbError::Protocol("set_configuration failed".into())))
    }

    fn control_in(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        length: usize,
        timeout_millis: u64,
    ) -> Result<Vec<u8>, UsbError> {
        // Apple CarPlay USB role-switch request: 0xc0, 0x52, wValue=0, wIndex=4 (CarPlay).
        // Retry cadence, cancellation, and re-enumeration detection are owned by `IphoneUsbHost` in `host.rs`;
        // here we only normalize zero-length success and surface immediate detach as `DeviceUnavailable`.
        if request_type == 0xc0 && request == 0x52 && index == 0x0004 {
            let key = self.inner.info().key;
            let req_to = timeout_millis.max(1_500);
            match self.inner.control_in(request_type, request, value, index, length, req_to) {
                Ok(bytes) => {
                    if bytes.is_empty() {
                        return Ok(vec![0u8]);
                    }
                    return Ok(bytes);
                }
                Err(err) => {
                    if !self.key_still_attached(&key) {
                        return Err(UsbError::DeviceUnavailable(format!(
                            "iPhone detached during 0x52 mode={index} transition: {err}"
                        )));
                    }
                    (self.on_log)(format!(
                        "[有线 USB] 切换指令 0x52 (mode={index}) 暂未被接受 ({err})"
                    ));
                    return Err(err);
                }
            }
        }
        self.inner
            .control_in(request_type, request, value, index, length, timeout_millis)
    }

    fn control_out(
        &self,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &[u8],
        timeout_millis: u64,
    ) -> Result<(), UsbError> {
        self.inner
            .control_out(request_type, request, value, index, data, timeout_millis)
    }

    fn claim_interface(&self, number: u8) -> Result<Arc<dyn UsbInterfaceHandle>, UsbError> {
        const BACKOFFS_MS: [u64; 4] = [80, 140, 220, 320];
        let key = self.inner.info().key;
        let mut last_err = None;
        for attempt in 0..=BACKOFFS_MS.len() {
            match self.inner.claim_interface(number) {
                Ok(h) => return Ok(h),
                Err(e) => {
                    let retryable = is_transient_usb_err(&e);
                    last_err = Some(e);
                    if !retryable || attempt >= BACKOFFS_MS.len() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(BACKOFFS_MS[attempt]));
                    if !self.key_still_attached(&key) {
                        break;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| UsbError::DeviceUnavailable(format!("claim interface {number} failed"))))
    }

    fn close(&self) {
        self.inner.close();
    }
}

fn run_usb_power_bounded(arg: &str, max_wait: Duration) -> bool {
    let Ok(mut child) = std::process::Command::new("/usr/bin/usb-power").arg(arg).spawn() else {
        return false;
    };
    let deadline = Instant::now() + max_wait;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return false,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
struct StatusResponse {
    ok: bool,
    version: String,
    phase: String,
    phase_zh: String,
    connected_transport: String,
    selftest_running: bool,
    airplay_paired: bool,
    has_wifi_passphrase: bool,
    mfi: MfiStatus,
    qr_portal: QrPortalStatus,
    video: VideoStatsSnapshot,
    prefs: CarPlayPrefs,
    wireless_probe: TeslaWirelessProbe,
    car_ap: CarSoftApStatus,
    lan_relay: UpstreamRelayStatus,
    netns: NetnsStatus,
    usb_iphones: Vec<String>,
    usb_bus_devices: Vec<UsbBusDevice>,
    usb_power_disabled: bool,
    usb_diagnosis_zh: String,
    lockdown_paired: bool,
    lockdown_records: usize,
    window_maximized: Option<bool>,
    paired_phones: Vec<ManagedPhoneInfo>,
    bt_pairing_prompt: Option<BtPairingPromptInfo>,
    logs: Vec<String>,
}

struct RunningSupervisors {
    wired: Option<Arc<WiredBootstrap>>,
    wireless: Option<Arc<WirelessBootstrap>>,
    lan_mdns_listener: Option<Arc<AirPlayListener>>,
    lan_bonjour: Option<Box<dyn Closeable>>,
}

impl RunningSupervisors {
    fn empty() -> Self {
        Self {
            wired: None,
            wireless: None,
            lan_mdns_listener: None,
            lan_bonjour: None,
        }
    }

    fn set_wired(&mut self, next: Arc<WiredBootstrap>) {
        if let Some(old) = self.wired.replace(next) {
            old.stop();
            old.close();
        }
    }

    fn set_wireless(&mut self, next: Arc<WirelessBootstrap>) {
        if let Some(old) = self.wireless.replace(next) {
            old.stop();
            old.close();
        }
    }

    fn set_lan_bonjour(&mut self, next: Box<dyn Closeable>) {
        if let Some(old) = self.lan_bonjour.replace(next) {
            old.close();
        }
    }

    fn set_lan_mdns_listener(&mut self, next: Arc<AirPlayListener>) {
        if let Some(old) = self.lan_mdns_listener.replace(next) {
            old.close();
        }
    }

    fn stop_wireless(&mut self) {
        if let Some(wl) = self.wireless.take() {
            wl.stop();
            wl.close();
        }
        if let Some(b) = self.lan_bonjour.take() {
            b.close();
        }
        if let Some(l) = self.lan_mdns_listener.take() {
            l.close();
        }
    }

    fn stop_all(&mut self) {
        if let Some(w) = self.wired.take() {
            w.stop();
            w.close();
        }
        self.stop_wireless();
    }
}

pub(crate) fn is_wired_bringup_phase(code: &str) -> bool {
    matches!(
        code,
        "LOCKDOWN_TRUST" | "IPHONE_LOCKED" | "IAP2_MFI_AUTH" | "WIRED_START_TIMEOUT" | "IAP2_MFI_REJECTED"
    )
}

/// Tracks wired USB bring-up diagnostics so genuine Lockdown `PasswordProtected` lock-screen
/// errors are distinguished from AirPlay start-session watchdog timeouts (`WIRED_START_TIMEOUT`)
/// and iAP2 MFi `0xAA01 -> 0xAA02` certificate rejections (`IAP2_MFI_REJECTED`).
#[derive(Clone, Debug, Default)]
pub(crate) struct WiredHandshakeTracker {
    saw_password_protected: bool,
    sent_mfi_0xaa01: bool,
    rx_mfi_0xaa02: bool,
    saw_mfi_auth_error: bool,
    saw_start_watchdog_timeout: bool,
}

impl WiredHandshakeTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn observe_log(&mut self, message: &str) {
        let m = message.to_ascii_lowercase();
        if m.contains("wired opening iphone usb data paths") {
            self.reset();
            return;
        }
        if m.contains("wired iap2 csm channel opened") {
            self.saw_password_protected = false;
            self.sent_mfi_0xaa01 = false;
            self.rx_mfi_0xaa02 = false;
            self.saw_mfi_auth_error = false;
            self.saw_start_watchdog_timeout = false;
            return;
        }
        if m.contains("passwordprotected") || m.contains("password protected") {
            self.saw_password_protected = true;
        }
        if m.contains("tx=0xaa01") {
            self.sent_mfi_0xaa01 = true;
        }
        if m.contains("rx=0xaa02") {
            self.rx_mfi_0xaa02 = true;
        }
        if m.contains("authenticationfailed") || m.contains("timed out waiting for iap2 mfi") {
            self.saw_mfi_auth_error = true;
        }
        if m.contains("wired start: no airplay connection") || m.contains("wired start: no airplay session") {
            self.saw_start_watchdog_timeout = true;
        }
    }

    pub(crate) fn classify_wired_status(&mut self, status: &LinkStatus) -> (&'static str, String) {
        match status {
            LinkStatus::Locked { .. } => {
                if self.saw_password_protected && !self.saw_start_watchdog_timeout {
                    (
                        "IPHONE_LOCKED",
                        "iPhone 已锁屏，请解锁手机以启动 CarPlay".to_owned(),
                    )
                } else if self.sent_mfi_0xaa01 && !self.rx_mfi_0xaa02 {
                    (
                        "IAP2_MFI_REJECTED",
                        "iPhone 未接受当前 MFi 证书（发送 0xAA01 后未返回 0xAA02 质询），请检查或更换离线 MFi 证书"
                            .to_owned(),
                    )
                } else {
                    (
                        "WIRED_START_TIMEOUT",
                        "有线 CarPlay 启动超时（USB NCM 数据通道未收到 iPhone AirPlay 回连），请确认手机未限制 CarPlay 或点击重置恢复"
                            .to_owned(),
                    )
                }
            }
            LinkStatus::Failed { message, .. } => {
                let m = message.to_ascii_lowercase();
                let mfi_stuck = self.sent_mfi_0xaa01
                    && !self.rx_mfi_0xaa02
                    && (m.contains("control ended")
                        || m.contains("control channel closed")
                        || m.contains("timed out"));
                if self.saw_mfi_auth_error
                    || m.contains("authenticationfailed")
                    || m.contains("iap2 mfi")
                    || mfi_stuck
                {
                    self.sent_mfi_0xaa01 = false;
                    self.saw_mfi_auth_error = false;
                    (
                        "IAP2_MFI_REJECTED",
                        "MFi 证书鉴权失败或握手超时（0xAA01 -> 0xAA02 未通过），请确认离线 MFi 证书有效或更换数据线重试"
                            .to_owned(),
                    )
                } else if self.saw_start_watchdog_timeout
                    || m.contains("did not open carplay over usb in time")
                {
                    self.saw_start_watchdog_timeout = false;
                    (
                        "WIRED_START_TIMEOUT",
                        "有线 CarPlay 会话建立超时，正在自动重试（也可点击下方重置 USB 供电或信任）".to_owned(),
                    )
                } else {
                    translate_link_status("有线", status)
                }
            }
            LinkStatus::Pairing | LinkStatus::Starting => {
                self.saw_start_watchdog_timeout = false;
                self.saw_mfi_auth_error = false;
                translate_link_status("有线", status)
            }
            _ => translate_link_status("有线", status),
        }
    }
}

pub(crate) fn is_wireless_active_phase(code: &str) -> bool {
    matches!(code, "BT_PAIRING" | "WIFI_JOINING")
}

pub(crate) const WIRED_REENUM_GRACE: Duration = Duration::from_secs(8);

/// Coordinates UI-visible phase & connected transport across concurrent Wired and Wireless
/// supervisors in `mode == "auto"` so wireless polling never clobbers active wired USB
/// Trust/Lock/Auth/Streaming, while wired disconnects or silent unplugs cleanly yield back.
#[derive(Clone, Debug)]
pub(crate) struct PhaseArbiter {
    connected_transport: String,
    wired_phase: Option<(String, String)>,
    wired_bringup_updated_at: Option<Instant>,
    wireless_phase: Option<(String, String)>,
    effective_phase: (String, String),
}

impl PhaseArbiter {
    pub(crate) fn new(code: &str, zh: &str) -> Self {
        Self {
            connected_transport: "none".to_owned(),
            wired_phase: None,
            wired_bringup_updated_at: None,
            wireless_phase: None,
            effective_phase: (code.to_owned(), zh.to_owned()),
        }
    }

    pub(crate) fn snapshot(&self) -> (String, String, String) {
        (
            self.effective_phase.0.clone(),
            self.effective_phase.1.clone(),
            self.connected_transport.clone(),
        )
    }

    pub(crate) fn connected_transport(&self) -> &str {
        &self.connected_transport
    }

    pub(crate) fn set_direct(&mut self, code: &str, zh: &str) {
        self.effective_phase = (code.to_owned(), zh.to_owned());
    }

    pub(crate) fn set_selftest(&mut self, zh: &str) {
        self.connected_transport = "selftest".to_owned();
        self.wired_phase = None;
        self.wired_bringup_updated_at = None;
        self.wireless_phase = None;
        self.effective_phase = ("SELFTEST".to_owned(), zh.to_owned());
    }

    pub(crate) fn reset_for_restart(&mut self) {
        self.connected_transport = "none".to_owned();
        self.wired_phase = None;
        self.wired_bringup_updated_at = None;
        self.wireless_phase = None;
    }

    pub(crate) fn wired_active_bringup_at(&self, apple_usb_present: bool, now: Instant) -> bool {
        if self.connected_transport == "wired_usb" {
            return true;
        }
        if self.connected_transport != "none" {
            return false;
        }
        match &self.wired_phase {
            Some((code, _)) if is_wired_bringup_phase(code) => {
                if apple_usb_present {
                    true
                } else {
                    self.wired_bringup_updated_at
                        .is_some_and(|t| now.saturating_duration_since(t) < WIRED_REENUM_GRACE)
                }
            }
            Some((code, _)) if code == "WAITING" && apple_usb_present => true,
            _ => false,
        }
    }

    pub(crate) fn wired_active_bringup(&self, apple_usb_present: bool) -> bool {
        self.wired_active_bringup_at(apple_usb_present, Instant::now())
    }

    pub(crate) fn should_suppress_wireless_watcher(&self, apple_usb_present: bool) -> bool {
        self.connected_transport == "wired_usb" || self.wired_active_bringup(apple_usb_present)
    }

    /// Marks `transport` as streaming. Returns `true` if replacing a different active transport.
    pub(crate) fn set_transport_streaming(&mut self, transport: &str, zh: &str) -> bool {
        let prev = std::mem::replace(&mut self.connected_transport, transport.to_owned());
        self.effective_phase = ("STREAMING".to_owned(), zh.to_owned());
        if transport == "wired_usb" {
            self.wired_phase = Some(("STREAMING".to_owned(), zh.to_owned()));
            self.wired_bringup_updated_at = Some(Instant::now());
            if self.wireless_phase.as_ref().is_some_and(|(c, _)| c == "STREAMING") {
                self.wireless_phase = None;
            }
        } else if transport == "wireless" || transport == "wireless_lan" {
            self.wireless_phase = Some(("STREAMING".to_owned(), zh.to_owned()));
            if self.wired_phase.as_ref().is_some_and(|(c, _)| c == "STREAMING") {
                self.wired_phase = None;
                self.wired_bringup_updated_at = None;
            }
        }
        prev != "none" && prev != transport
    }

    /// Clears `transport`'s own tracked phase unconditionally (so displaced sessions never leave
    /// stale `"STREAMING"` markers behind), and transitions `connected_transport` to `"none"`
    /// ONLY if `transport` is currently active. Returns `true` iff `transport` was active.
    pub(crate) fn clear_transport(&mut self, transport: &str, fallback_code: &str, fallback_zh: &str) -> bool {
        if transport == "wired_usb" {
            self.wired_phase = None;
            self.wired_bringup_updated_at = None;
        } else if transport == "wireless" || transport == "wireless_lan" {
            self.wireless_phase = None;
        }
        if self.connected_transport != transport {
            return false;
        }
        self.connected_transport = "none".to_owned();
        if transport == "wired_usb" {
            if let Some((wc, wzh)) = &self.wireless_phase
                && is_wireless_active_phase(wc)
            {
                self.effective_phase = (wc.clone(), wzh.clone());
            } else {
                self.effective_phase = (fallback_code.to_owned(), fallback_zh.to_owned());
            }
        } else if let Some((wc, wzh)) = &self.wired_phase
            && is_wired_bringup_phase(wc)
        {
            self.effective_phase = (wc.clone(), wzh.clone());
        } else {
            self.effective_phase = (fallback_code.to_owned(), fallback_zh.to_owned());
        }
        true
    }

    pub(crate) fn on_wired_status_at(&mut self, code: &str, zh: &str, apple_usb_present: bool, now: Instant) {
        let prev_was_bringup = self
            .wired_phase
            .as_ref()
            .is_some_and(|(c, _)| is_wired_bringup_phase(c));
        self.wired_phase = Some((code.to_owned(), zh.to_owned()));
        if is_wired_bringup_phase(code) {
            self.wired_bringup_updated_at = Some(now);
        } else {
            self.wired_bringup_updated_at = None;
        }
        if self.connected_transport != "none" {
            return;
        }
        if is_wired_bringup_phase(code) || apple_usb_present {
            self.effective_phase = (code.to_owned(), zh.to_owned());
            return;
        }
        // Wired transitioned out of active bring-up after unplug: clear stale Trust/Lock/Auth UI
        if prev_was_bringup || is_wired_bringup_phase(&self.effective_phase.0) {
            if let Some((wc, wzh)) = &self.wireless_phase
                && (is_wireless_active_phase(wc) || wc == "BT_CALLING" || wc == "WAIT_WIRELESS")
            {
                self.effective_phase = (wc.clone(), wzh.clone());
            } else {
                self.effective_phase = (code.to_owned(), zh.to_owned());
            }
            return;
        }
        // No Apple USB attached and wired is idle: do not clobber active wireless bring-up
        let wireless_owns = self
            .wireless_phase
            .as_ref()
            .is_some_and(|(wc, _)| is_wireless_active_phase(wc) || wc == "BT_CALLING");
        if !wireless_owns {
            self.effective_phase = (code.to_owned(), zh.to_owned());
        }
    }

    pub(crate) fn on_wired_status(&mut self, code: &str, zh: &str, apple_usb_present: bool) {
        self.on_wired_status_at(code, zh, apple_usb_present, Instant::now());
    }

    pub(crate) fn on_wireless_status_at(&mut self, code: &str, zh: &str, apple_usb_present: bool, now: Instant) {
        self.wireless_phase = Some((code.to_owned(), zh.to_owned()));
        if apple_usb_present
            && self
                .wired_phase
                .as_ref()
                .is_some_and(|(c, _)| is_wired_bringup_phase(c))
        {
            self.wired_bringup_updated_at = Some(now);
        }
        if self.connected_transport != "none" {
            return;
        }
        if self.wired_active_bringup_at(apple_usb_present, now) {
            return;
        }
        // Even before WiredBootstrap emits Pairing/Locked, do not let idle wireless ticks
        // clobber wired status while an Apple USB device is physically plugged in.
        if apple_usb_present && !is_wireless_active_phase(code) {
            return;
        }
        self.effective_phase = (code.to_owned(), zh.to_owned());
    }

    pub(crate) fn on_wireless_status(&mut self, code: &str, zh: &str, apple_usb_present: bool) {
        self.on_wireless_status_at(code, zh, apple_usb_present, Instant::now());
    }

    /// Refreshes the USB-last-seen timestamp whenever an Apple USB device is present during
    /// wired bring-up (so >8s Trust/passcode entry never starves the re-enumeration grace window),
    /// and expires stale wired bring-up if USB has been absent beyond `WIRED_REENUM_GRACE`.
    pub(crate) fn expire_stale_wired_bringup_at(&mut self, apple_usb_present: bool, now: Instant) {
        if apple_usb_present {
            if self.connected_transport == "wired_usb"
                || self
                    .wired_phase
                    .as_ref()
                    .is_some_and(|(c, _)| is_wired_bringup_phase(c))
            {
                self.wired_bringup_updated_at = Some(now);
            }
            return;
        }
        if self.connected_transport != "none" {
            return;
        }
        let stale = self
            .wired_phase
            .as_ref()
            .is_some_and(|(c, _)| is_wired_bringup_phase(c))
            && self
                .wired_bringup_updated_at
                .is_some_and(|t| now.saturating_duration_since(t) >= WIRED_REENUM_GRACE);
        if stale {
            self.wired_phase = None;
            self.wired_bringup_updated_at = None;
            if is_wired_bringup_phase(&self.effective_phase.0) {
                if let Some((wc, wzh)) = &self.wireless_phase
                    && wc != "STREAMING"
                {
                    self.effective_phase = (wc.clone(), wzh.clone());
                } else {
                    self.effective_phase = (
                        "WAIT_CABLE".to_owned(),
                        "等待插入 iPhone 数据线至手套箱 USB 口...".to_owned(),
                    );
                }
            }
        }
    }

    pub(crate) fn expire_stale_wired_bringup(&mut self, apple_usb_present: bool) {
        self.expire_stale_wired_bringup_at(apple_usb_present, Instant::now());
    }
}

struct AppState {
    data_dir: PathBuf,
    prefs_path: PathBuf,
    prefs: RwLock<CarPlayPrefs>,
    mfi: Arc<MfiStore>,
    sink: Arc<WebCodecsMediaSink>,
    active_link: Arc<RwLock<Option<Arc<dyn PhoneLink>>>>,
    phase_state: RwLock<PhaseArbiter>,
    logs: Arc<Mutex<VecDeque<String>>>,
    netns_status: Arc<RwLock<NetnsStatus>>,
    bt: Arc<TeslaBluezBluetooth>,
    car_ap: Arc<CarSoftApManager>,
    lan_relay: Arc<UpstreamRelay>,
    selftest: Arc<LiveSelfTest>,
    /// Serializes supervisor start/stop/restart lifecycle operations strictly outside `supervisors`.
    supervisor_op_lock: Mutex<()>,
    supervisors: Mutex<RunningSupervisors>,
    has_wireless_bt: AtomicBool,
    identity: AirPlayIdentity,
    pairings: Arc<PairingStore>,
    host_ids_path: PathBuf,
    host_ids: RwLock<HostIds>,
    last_iphone: LastIphone,
    last_wlan_ip: Mutex<Option<String>>,
    night_mode: AtomicBool,
    wireless_toggling: AtomicBool,
    rt_handle: tokio::runtime::Handle,
    hfp_op_lock: Mutex<()>,
    hfp_generation: AtomicU64,
    hfp_released_profiles: Mutex<Vec<(String, String)>>,
    wired_tracker: Mutex<WiredHandshakeTracker>,
    window_mgr: Arc<WindowManager>,
}

struct WirelessToggleGuard(Arc<AppState>);
impl Drop for WirelessToggleGuard {
    fn drop(&mut self) {
        self.0.wireless_toggling.store(false, Ordering::Release);
    }
}

impl AppState {
    fn log(&self, msg: impl Into<String>) {
        let s = msg.into();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() % 86400)
            .unwrap_or(0);
        let hh = ts / 3600;
        let mm = (ts % 3600) / 60;
        let ss = ts % 60;
        let line = format!("[{hh:02}:{mm:02}:{ss:02}] {s}");
        tracing::info!("{line}");
        append_handshake_log(&line);
        let mut q = self.logs.lock();
        if q.len() >= 120 {
            q.pop_front();
        }
        q.push_back(line);
    }

    fn set_phase(&self, code: &str, zh: &str) {
        self.phase_state.write().set_direct(code, zh);
    }

    fn release_hfp_for_carplay_audio(self: &Arc<Self>) {
        if self.prefs.read().tesla_bt_audio_bypass {
            return;
        }
        let generation = self.hfp_generation.load(Ordering::Acquire);
        let st_bg = self.clone();
        std::thread::spawn(move || {
            let _op = st_bg.hfp_op_lock.lock();
            if st_bg.hfp_generation.load(Ordering::Acquire) != generation
                || st_bg.prefs.read().tesla_bt_audio_bypass
                || st_bg.phase_state.read().connected_transport() == "none"
            {
                return;
            }
            let newly = crate::bt_tesla::release_connected_hfp_profiles_sync(&st_bg.rt_handle);
            if newly.is_empty() {
                return;
            }
            // Re-check after D-Bus I/O: if CarPlay disconnected/restarted/switched to bypass
            // while DisconnectProfile was in flight, immediately restore HFP instead of leaking it!
            if st_bg.hfp_generation.load(Ordering::Acquire) != generation
                || st_bg.prefs.read().tesla_bt_audio_bypass
                || st_bg.phase_state.read().connected_transport() == "none"
            {
                crate::bt_tesla::restore_hfp_profiles_sync(&st_bg.rt_handle, &newly);
                return;
            }
            let mut held = st_bg.hfp_released_profiles.lock();
            for p in newly {
                if !held.contains(&p) {
                    held.push(p);
                }
            }
            st_bg.log("[音频路由] 已临时释放蓝牙 HFP 通话音频占道，麦克风由车机阵列接管");
        });
    }

    fn restore_hfp_after_carplay(self: &Arc<Self>, sync_now: bool) {
        self.hfp_generation.fetch_add(1, Ordering::AcqRel);
        if sync_now {
            let _op = self.hfp_op_lock.lock();
            let entries: Vec<(String, String)> = {
                let mut held = self.hfp_released_profiles.lock();
                std::mem::take(&mut *held)
            };
            if !entries.is_empty() {
                crate::bt_tesla::restore_hfp_profiles_sync(&self.rt_handle, &entries);
            }
        } else {
            let st_bg = self.clone();
            std::thread::spawn(move || {
                let _op = st_bg.hfp_op_lock.lock();
                let entries: Vec<(String, String)> = {
                    let mut held = st_bg.hfp_released_profiles.lock();
                    std::mem::take(&mut *held)
                };
                if !entries.is_empty() {
                    crate::bt_tesla::restore_hfp_profiles_sync(&st_bg.rt_handle, &entries);
                }
            });
        }
    }

    fn build_session_config(&self) -> SessionConfig {
        let p = self.prefs.read().clone();
        let w = (p.width.clamp(800, 2560) & !1) as i32;
        let h = (p.height.clamp(480, 1600) & !1) as i32;
        let mm_w = p.width_mm.clamp(120, 420) as i32;
        let mm_h = ((mm_w as f64) * (h as f64) / (w as f64)).round().max(80.0) as i32;
        let wifi = if p.car_softap_enabled
            && let Some((ap_ssid, ap_pass, ap_iface, _ap_ip)) = self.car_ap.active_wireless_config()
        {
            Some(WifiConfig {
                ssid: ap_ssid,
                passphrase: ap_pass,
                security: Iap2WirelessSecurity::WpaWpa2,
                interface: Some(ap_iface),
            })
        } else {
            let probe = probe_tesla_wireless();
            let ssid = if !p.wifi_ssid.trim().is_empty() {
                p.wifi_ssid.trim().to_owned()
            } else {
                probe.wlan_ssid.clone().unwrap_or_default()
            };
            if !ssid.is_empty() {
                let (passphrase, security) = if !p.wifi_passphrase.is_empty() {
                    (p.wifi_passphrase.clone(), Iap2WirelessSecurity::WpaWpa2)
                } else if let Some((cm_pw, cm_sec)) = crate::bt_tesla::read_connman_wifi_credentials(&ssid) {
                    (cm_pw, cm_sec)
                } else {
                    (String::new(), Iap2WirelessSecurity::None)
                };
                let iface = if probe.wlan_iface.as_deref() == Some(CAR_AP_IFACE) {
                    None
                } else if probe.wlan_ip.is_some() || probe.wlan_ssid.as_deref() == Some(ssid.as_str()) {
                    probe.wlan_iface
                } else {
                    None
                };
                Some(WifiConfig {
                    ssid,
                    passphrase,
                    security,
                    interface: iface,
                })
            } else {
                None
            }
        };
        SessionConfig {
            device_name: "PlaidBox CarPlay".to_owned(),
            car_label: "Tesla".to_owned(),
            car_icons: Vec::new(),
            screen: ScreenSpec {
                width: w,
                height: h,
                fps: if p.fps >= 50 { 60 } else { 30 },
                physical_mm: (mm_w, mm_h),
                safe: Insets::default(),
                rounded_corners: false,
                dock: Dock::Auto,
                touch: TouchMode::Swipe,
                draw_outside_safe: true,
            },
            cluster: None,
            identity: self.identity.clone(),
            pairings: self.pairings.clone(),
            wifi,
            iphone_bluetooth_address: if p.iphone_bt_mac.trim().is_empty() {
                None
            } else {
                Some(p.iphone_bt_mac.trim().to_owned())
            },
            hevc: p.hevc,
            microphone: !p.tesla_bt_audio_bypass,
            buffered_music: !p.tesla_bt_audio_bypass,
            speech_without_8_and_16_khz: true,
            right_hand_drive: false,
            join_timeout_millis: 45_000,
        }
    }

    fn restart_supervisors(self: &Arc<Self>) {
        let _op = self.supervisor_op_lock.lock();
        self.restart_supervisors_serialized();
    }

    fn restart_supervisors_serialized(self: &Arc<Self>) {
        self.selftest.stop();
        self.lan_relay.stop();
        {
            let mut sup = self.supervisors.lock();
            sup.stop_all();
            self.has_wireless_bt.store(false, Ordering::Release);
        }
        *self.active_link.write() = None;
        self.phase_state.write().reset_for_restart();
        self.wired_tracker.lock().reset();
        self.restore_hfp_after_carplay(false);
        self.sink.clear_stream();
        set_wireless_firewall(false);

        let prefs = self.prefs.read().clone();
        if prefs.mode == "wired" || prefs.mode == "lan_relay" || !prefs.car_softap_enabled {
            self.car_ap.stop();
        }
        if prefs.mode == "wired" || prefs.mode == "lan_relay" {
            self.bt.shutdown_registrar_sync();
        }
        if prefs.mode == "lan_relay" {
            if prefs.upstream_ws_url.trim().is_empty() {
                self.set_phase("LAN_RELAY_WAIT_URL", "局域网桥接模式：请在设置中填入上游接收端 ws:// 地址");
                self.log("局域网桥接模式未配置上游 URL");
            } else {
                self.set_phase("LAN_RELAY_CONNECTING", "正在连接局域网无线 CarPlay 上游接收端...");
                self.log(format!("启动局域网桥接 -> {}", prefs.upstream_ws_url));
                self.lan_relay.start(prefs.upstream_ws_url.clone(), self.sink.clone());
            }
            return;
        }

        let Some(mfi_auth) = self.mfi.authenticator() else {
            self.set_phase("WAIT_MFI", "未检测到板载硬件 MFi 芯片，请导入离线 MFi 证书");
            self.log("未检测到板载硬件 MFi 芯片且离线证书未就绪，引擎待机中（支持扫描 U 盘或手机扫码导入）");
            return;
        };

        let cfg = self.build_session_config();
        let mut sup = self.supervisors.lock();

        // Step 1: Pure-software DirectUsb Wired CarPlay (`auto` or `wired`)
        if prefs.mode == "auto" || prefs.mode == "wired" {
            let st_usb_log = Arc::downgrade(self);
            match ResilientTeslaUsbHost::open_host(Arc::new(move |msg| {
                if let Some(st) = st_usb_log.upgrade() {
                    st.log(msg);
                }
            })) {
                Ok(usb_host) => {
                    let lockdown_dir = self.data_dir.join("lockdown");
                    let _ = fs::create_dir_all(&lockdown_dir);
                    let st_pr_log = Arc::downgrade(self);
                    let pr_logger: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |msg| {
                        if let Some(st) = st_pr_log.upgrade() {
                            st.log(msg);
                        }
                    });
                    let pair_records: Arc<cars_usb::PairRecordsFor> = Arc::new(move |udid: Option<&str>| {
                        Ok(Arc::new(ResilientPairRecords::new(&lockdown_dir, udid, Some(pr_logger.clone()))?)
                            as Arc<dyn PairRecordSource>)
                    });
                    let parts = Arc::new(DirectUsbParts::new(usb_host, pair_records, Some(mfi_auth.clone())));
                    let listener = Arc::new(DaemonAirPlayListener {
                        state: Arc::downgrade(self),
                        transport: "wired_usb",
                    });
                    let sink_kf = self.sink.clone();
                    let wb = WiredBootstrap::new(
                        cfg.clone(),
                        self.sink.clone(),
                        listener,
                        Arc::new(NoPhoneDataTap),
                        1_000,
                        parts,
                        self.host_ids.read().clone(),
                        Arc::new(move |_| sink_kf.request_keyframe()),
                    );
                    let st_weak = Arc::downgrade(self);
                    wb.set_on_status(Arc::new(move |status| {
                        if let Some(st) = st_weak.upgrade() {
                            let (code, zh) = st.wired_tracker.lock().classify_wired_status(&status);
                            let apple_present = has_apple_usb_in_sysfs();
                            st.phase_state.write().on_wired_status(code, &zh, apple_present);
                            st.log(format!("[有线 USB] {zh}"));
                        }
                    }));
                    let st_weak2 = Arc::downgrade(self);
                    wb.set_on_link(Arc::new(move |lnk| {
                        if let Some(st) = st_weak2.upgrade() {
                            if let Some(l) = lnk {
                                let _ = l.night_mode(st.night_mode.load(Ordering::Acquire));
                                *st.active_link.write() = Some(l);
                                let audio_zh = if st.prefs.read().tesla_bt_audio_bypass {
                                    "原车蓝牙音频直通"
                                } else {
                                    "车机原生音响直出"
                                };
                                let zh = format!("有线 USB CarPlay 60fps 投屏中（{audio_zh}）");
                                st.wired_tracker.lock().reset();
                                st.phase_state.write().set_transport_streaming("wired_usb", &zh);
                                st.release_hfp_for_carplay_audio();
                                st.log("[有线 USB] CarPlay 会话已上线");
                            } else if st.phase_state.write().clear_transport(
                                "wired_usb",
                                "WAIT_CABLE",
                                "等待插入 iPhone 数据线至手套箱 USB 口...",
                            ) {
                                *st.active_link.write() = None;
                                st.sink.clear_stream();
                                st.restore_hfp_after_carplay(false);
                                st.log("[有线 USB] CarPlay 会话已断开，等待重新连接");
                            }
                        }
                    }));
                    wb.start();
                    sup.set_wired(wb);
                    self.set_phase("WAIT_CABLE", "已就绪：请用数据线将 iPhone 插入手套箱 USB 口（零盒子直连）");
                    self.log("Step 1 有线 DirectUsb CarPlay 引擎已启动 (nusb + userspace USBMUX/NCM)");
                }
                Err(e) => {
                    self.log(format!("[有线 USB] 初始化 usbfs 失败: {e}"));
                }
            }
        }

        // Step 2: Pure-software Wireless CarPlay (`auto` or `wireless`)
        self.start_wireless_locked(&mut sup, &prefs, &mfi_auth);
    }

    /// Re-binds only the wireless AirPlay + mDNS / BlueZ supervisor (e.g. on Wi-Fi IP change or
    /// USB Bluetooth dongle hotplug) without interrupting an active or handshaking wired USB session.
    fn restart_wireless_only(self: &Arc<Self>) {
        let _op = self.supervisor_op_lock.lock();
        self.restart_wireless_only_serialized();
    }

    fn restart_wireless_only_serialized(self: &Arc<Self>) {
        if self.selftest.is_running() {
            return;
        }
        let prefs = self.prefs.read().clone();
        if prefs.mode != "auto" && prefs.mode != "wireless" {
            {
                let mut sup = self.supervisors.lock();
                sup.stop_wireless();
                self.has_wireless_bt.store(false, Ordering::Release);
            }
            self.bt.shutdown_registrar_sync();
            set_wireless_firewall(false);
            self.car_ap.stop();
            return;
        }
        if !prefs.car_softap_enabled {
            self.car_ap.stop();
        }
        let Some(mfi_auth) = self.mfi.authenticator() else {
            return;
        };
        let mut sup = self.supervisors.lock();
        sup.stop_wireless();
        self.has_wireless_bt.store(false, Ordering::Release);
        set_wireless_firewall(false);
        self.start_wireless_locked(&mut sup, &prefs, &mfi_auth);
    }

    fn stop_wireless_before_bt_teardown(&self) {
        let _op = self.supervisor_op_lock.lock();
        {
            let mut sup = self.supervisors.lock();
            sup.stop_wireless();
            self.has_wireless_bt.store(false, Ordering::Release);
        }
        set_wireless_firewall(false);
        self.bt.clear_pairing_windows();
        self.bt.shutdown_registrar_sync();
        let _ = set_bluez_discoverable_sync(false);
        self.car_ap.stop();
    }

    fn refresh_wireless_or_all(self: &Arc<Self>) {
        let _op = self.supervisor_op_lock.lock();
        let mode = self.prefs.read().mode.clone();
        let has_wired = self.supervisors.lock().wired.is_some();
        if has_wired && (mode == "auto" || mode == "wired") {
            self.restart_wireless_only_serialized();
        } else {
            self.restart_supervisors_serialized();
        }
    }

    fn start_lan_airplay_companion(
        self: &Arc<Self>,
        sup: &mut RunningSupervisors,
        cfg: &SessionConfig,
        prefs: &CarPlayPrefs,
        mfi_auth: &Arc<dyn cars_mfi::MfiAuthenticator>,
        bind_iface: Option<&str>,
        bind_ip: IpAddr,
        force_raw_iface: Option<&str>,
        label: &str,
    ) -> bool {
        let Ok(mut air_play) = CarPlayConfig::air_play(cfg) else {
            return false;
        };
        air_play.disable_audio_output = prefs.tesla_bt_audio_bypass;
        air_play.main_buffered_audio = !prefs.tesla_bt_audio_bypass;
        air_play.microphone = !prefs.tesla_bt_audio_bypass;
        air_play.microphone_opus = !prefs.tesla_bt_audio_bypass;
        let os = OsNetStack::shared();
        let binds = collect_wlan_bind_addrs(bind_iface, bind_ip);

        let st_link_weak = Arc::downgrade(self);
        let sink_kf = self.sink.clone();
        let links = Arc::new(CarPlayLinks::new(
            Arc::new(move |_| sink_kf.request_keyframe()),
            Arc::new(move |lnk| {
                if let Some(st) = st_link_weak.upgrade() {
                    if let Some(l) = lnk {
                        let _ = l.night_mode(st.night_mode.load(Ordering::Acquire));
                        *st.active_link.write() = Some(l);
                        let audio_zh = if st.prefs.read().tesla_bt_audio_bypass {
                            "原车蓝牙音频直通"
                        } else {
                            "车机原生音响直出"
                        };
                        let zh = format!("无线同网 CarPlay 60fps 投屏中（{audio_zh}）");
                        st.phase_state.write().set_transport_streaming("wireless_lan", &zh);
                        st.release_hfp_for_carplay_audio();
                        st.log("[无线同网] CarPlay 会话已上线");
                    } else if st.phase_state.write().clear_transport(
                        "wireless_lan",
                        "WAIT_CABLE",
                        "无线 CarPlay 会话已断开，等待重新连接...",
                    ) {
                        *st.active_link.write() = None;
                        st.sink.clear_stream();
                        st.restore_hfp_after_carplay(false);
                        st.log("[无线同网] CarPlay 会话已断开");
                    }
                }
            }),
        ));

        let listener_cb = Arc::new(DaemonLanAirPlayListener {
            state: Arc::downgrade(self),
            links: links.clone(),
        });
        let base_media = CarPlayMediaEngine::new(
            self.sink.clone() as Arc<dyn MediaSink>,
            !prefs.tesla_bt_audio_bypass,
        );
        let links_fb = links.clone();
        let media: Arc<dyn AirPlayMediaHandler> = reporting_feedback(
            base_media as Arc<dyn AirPlayMediaHandler>,
            Arc::new(move |session| links_fb.heard(session)),
        );

        let id = self.identity.clone();
        let pr = self.pairings.clone();
        let mf = mfi_auth.clone();
        let ap_clone = air_play.clone();
        let os_clone = os.clone();
        let st_err_weak = Arc::downgrade(self);
        let l = AirPlayListener::new(
            os.clone(),
            binds.clone(),
            CarPlayConfig::PORT,
            Arc::new(move |conn| {
                AirPlaySession::new(
                    conn,
                    os_clone.clone(),
                    ap_clone.clone(),
                    id.clone(),
                    pr.clone(),
                    Some(mf.clone()),
                    listener_cb.clone(),
                    media.clone(),
                    Arc::new(OsRandom),
                )
            }),
            Arc::new(move |e| {
                if let Some(st) = st_err_weak.upgrade() {
                    st.log(format!("[无线 AirPlay 监听错误] {e}"));
                }
            }),
        );
        match l.start() {
            Ok(bound_port) => {
                air_play.port = bound_port;
                let bonjour_log_weak = Arc::downgrade(self);
                let bonjour_diag: cars_core::Diag = Arc::new(move |m| {
                    if let Some(st) = bonjour_log_weak.upgrade() {
                        st.log(format!("[无线 Bonjour] {m}"));
                    }
                });
                let mut bonjour_ok = false;
                let mdns_res = match force_raw_iface {
                    Some(ifc) => Ok(TeslaSharedMdns::open_raw_on_iface(ifc)),
                    None => TeslaSharedMdns::open(),
                };
                if let Ok(mdns) = mdns_res {
                    let bonjour = DesktopBonjour::new(
                        air_play,
                        self.identity.clone(),
                        binds.clone(),
                        bonjour_diag,
                        mdns,
                        os,
                    );
                    match bonjour.start() {
                        Ok(()) => {
                            bonjour_ok = true;
                            sup.set_lan_bonjour(Box::new(bonjour));
                        }
                        Err(e) => {
                            self.log(format!("[无线 Bonjour] 启动失败: {e}"));
                        }
                    }
                }
                sup.set_lan_mdns_listener(l);
                let addr_desc: Vec<String> = binds.iter().map(|a| a.address().to_string()).collect();
                self.log(format!(
                    "{label} AirPlay{}已就绪 ([{}] :{bound_port}，防火墙已放行 67/5353/7000/高端口)",
                    if bonjour_ok { "+Bonjour " } else { " " },
                    addr_desc.join(", ")
                ));
                true
            }
            Err(e) => {
                self.log(format!("[无线 AirPlay] {label} 监听 {bind_ip}:7000 失败: {e}"));
                false
            }
        }
    }

    fn start_wireless_locked(
        self: &Arc<Self>,
        sup: &mut RunningSupervisors,
        prefs: &CarPlayPrefs,
        mfi_auth: &Arc<dyn cars_mfi::MfiAuthenticator>,
    ) {
        if prefs.mode == "auto" || prefs.mode == "wireless" {
            let probe = probe_tesla_wireless();
            *self.last_wlan_ip.lock() = probe.wlan_ip.clone();

            // Bring up Car-Hosted 5GHz SoftAP (`ve-cp0`) or TCU OEM Hotspot ONLY when Wireless
            // CarPlay Bluetooth is actually enabled/present (never hijack hotspot on fresh install).
            if should_run_car_softap(prefs, &probe) {
                let was_active = self.car_ap.status().active;
                match self
                    .car_ap
                    .ensure_started(&prefs.car_softap_ssid, &prefs.car_softap_passphrase)
                {
                    Ok(ap_st) => {
                        if !was_active {
                            self.log(format!(
                                "[车载热点] 车机自建 {} 专属热点已就绪：{} (Ch {} / {} MHz · {} · 无网关 DHCP 保留手机 5G 上网)",
                                ap_st.band, ap_st.ssid, ap_st.channel, ap_st.frequency_mhz, ap_st.ipv4
                            ));
                        }
                    }
                    Err(e) => {
                        self.log(format!("[车载热点] 启动失败（已自动回退车机 Wi-Fi 路径）: {e}"));
                    }
                }
            } else if self.car_ap.status().active {
                self.car_ap.stop();
            }

            let car_ap_st = self.car_ap.status();
            let cfg = self.build_session_config();
            let want_lan_fallback =
                prefs.mode == "wireless" || car_ap_st.active || probe.wlan_ip.is_some() || !self.pairings.is_empty();
            if probe.bluez_dbus_ready {
                let want_pair = self.bt.is_pairing_window_open();
                match self.bt.sync_registrar_sync(want_pair, want_pair) {
                    Ok(()) => {
                        if want_pair {
                            let _ = set_bluez_discoverable_sync(true);
                        }
                    }
                    Err(e) => {
                        self.log(format!("[无线蓝牙] 注册 CarPlay 广播与配对代理失败: {e}"));
                    }
                }
            }
            if probe.bluez_dbus_ready || car_ap_st.active || want_lan_fallback {
                set_wireless_firewall(true);
            }
            // 2A: If BlueZ D-Bus is ready AND Wi-Fi SSID is known, start full WirelessBootstrap (BT iAP2 + AirPlay :7000)
            if probe.bluez_dbus_ready && cfg.wifi.is_some() {
                let st_weak_log = Arc::downgrade(self);
                let bt = self.bt.clone();
                let car_ap_mgr = self.car_ap.clone();
                let mfi_clone = mfi_auth.clone();
                let last_ip = self.last_iphone.clone();
                let sink_kf = self.sink.clone();
                let carplay = WirelessCarPlay::new(&cfg, Arc::new(move |_| sink_kf.request_keyframe()));
                let listener = Arc::new(DaemonAirPlayListener {
                    state: Arc::downgrade(self),
                    transport: "wireless",
                });
                let wb = WirelessBootstrap::new(
                    cfg.clone(),
                    self.sink.clone(),
                    listener,
                    Arc::new(NoPhoneDataTap),
                    carplay,
                    WIRELESS_RETRY_MS,
                    Arc::new(move || {
                        let ap_now = car_ap_mgr.status();
                        let mdns = if ap_now.active && !ap_now.iface.is_empty() {
                            TeslaSharedMdns::open_raw_on_iface(&ap_now.iface)
                        } else {
                            TeslaSharedMdns::open()?
                        };
                        let pc_net = cars_platform::pc_network();
                        let lg_weak = st_weak_log.clone();
                        let diag: cars_core::Diag = Arc::new(move |m| {
                            if let Some(s) = lg_weak.upgrade() {
                                s.log(format!("[无线] {m}"));
                            }
                        });
                        let inner = DesktopParts::with_platform(
                            Some(mfi_clone.clone()),
                            bt.clone(),
                            mdns,
                            pc_net,
                            OsNetStack::shared(),
                            last_ip.clone(),
                            diag.clone(),
                        );
                        Ok(Arc::new(TeslaWirelessParts {
                            inner,
                            car_ap: car_ap_mgr.clone(),
                            bt: bt.clone(),
                            last_iphone: last_ip.clone(),
                            log: diag,
                            state: st_weak_log.clone(),
                            stack_abort: Arc::new(AtomicBool::new(false)),
                        }))
                    }),
                );
                let st_cfg_weak = Arc::downgrade(self);
                wb.set_read_config(Arc::new(move || {
                    st_cfg_weak
                        .upgrade()
                        .map(|s| s.build_session_config())
                        .ok_or_else(|| cars_session::SessionError::InvalidArgument("daemon closed".to_owned()))
                }));
                let st_weak = Arc::downgrade(self);
                wb.set_on_status(Arc::new(move |status| {
                    if let Some(st) = st_weak.upgrade() {
                        let (code, zh) = translate_link_status("无线", &status);
                        let apple_present = has_apple_usb_in_sysfs();
                        st.phase_state.write().on_wireless_status(code, &zh, apple_present);
                        st.log(format!("[无线 CarPlay] {zh}"));
                    }
                }));
                let st_weak2 = Arc::downgrade(self);
                wb.set_on_link(Arc::new(move |lnk| {
                    if let Some(st) = st_weak2.upgrade() {
                        if let Some(l) = lnk {
                            let _ = l.night_mode(st.night_mode.load(Ordering::Acquire));
                            *st.active_link.write() = Some(l);
                            let audio_zh = if st.prefs.read().tesla_bt_audio_bypass {
                                "原车蓝牙音频直通"
                            } else {
                                "车机原生音响直出"
                            };
                            let zh = format!("无线 CarPlay 60fps 投屏中（{audio_zh}）");
                            st.phase_state.write().set_transport_streaming("wireless", &zh);
                            st.release_hfp_for_carplay_audio();
                            st.log("[无线 CarPlay] 无线会话已上线");
                        } else if st.phase_state.write().clear_transport(
                            "wireless",
                            "WAIT_WIRELESS",
                            "无线 CarPlay 会话已断开，等待重新连接...",
                        ) {
                            *st.active_link.write() = None;
                            st.sink.clear_stream();
                            st.restore_hfp_after_carplay(false);
                            st.log("[无线 CarPlay] 无线会话已断开");
                        }
                    }
                }));
                wb.start();
                sup.set_wireless(wb);
                self.has_wireless_bt.store(true, Ordering::Release);

                let wifi_path_desc = if car_ap_st.active {
                    format!(
                        "车机自建 {} 热点 {} (Ch {} · {})",
                        car_ap_st.band, car_ap_st.ssid, car_ap_st.channel, car_ap_st.ipv4
                    )
                } else {
                    format!(
                        "共享 Wi-Fi ({})",
                        probe.wlan_ssid.as_deref().unwrap_or_else(|| {
                            let s = prefs.wifi_ssid.trim();
                            if s.is_empty() { "已连热点" } else { s }
                        })
                    )
                };
                self.log(format!(
                    "Step 2 无线 CarPlay 引擎已启动 ({} BlueZ iAP2 + {} + mDNS + AirPlay :7000 + 防火墙已放行)",
                    if probe.native_bluez_active { "原车零外设" } else { "隔离" },
                    wifi_path_desc
                ));
                if prefs.mode == "wireless" {
                    let alias_hint = probe
                        .adapter_alias
                        .as_deref()
                        .map(|a| format!("「{a}」"))
                        .unwrap_or_default();
                    let msg = if car_ap_st.active {
                        format!(
                            "无线 CarPlay 全自动就绪（车机自建 {} 热点 {} + 原车蓝牙{alias_hint}）：手机无需开热点，在特斯拉蓝牙连接 iPhone 即可自动秒连且保持 5G 上网",
                            car_ap_st.band, car_ap_st.ssid
                        )
                    } else {
                        let ssid_label = probe.wlan_ssid.as_deref().unwrap_or("共享 Wi-Fi");
                        format!(
                            "无线 CarPlay 就绪（共享 Wi-Fi「{ssid_label}」+ 原车蓝牙{alias_hint}）：在特斯拉蓝牙连接 iPhone 即可自动无线投屏"
                        )
                    };
                    self.set_phase("WAIT_WIRELESS", &msg);
                }
            } else if probe.bluez_dbus_ready && cfg.wifi.is_none() {
                if prefs.mode == "wireless" {
                    let msg = if prefs.wireless_net_mode == "shared_wifi" {
                        "原车蓝牙无线引导已就绪：请在特斯拉右上角 Wi-Fi 连接共享热点，或切回「车载 5GHz 专网」"
                    } else {
                        "原车蓝牙无线引导已就绪：请开启「车载 5GHz 专网」，或切换「共享 Wi-Fi」并连入同一热点"
                    };
                    self.set_phase("WAIT_HOTSPOT", msg);
                }
                self.log("[无线 CarPlay] BlueZ 蓝牙已就绪，等待车载专网或共享 Wi-Fi 上线...");
            } else if want_lan_fallback {
                let (bind_iface, bind_ip): (Option<&str>, Option<IpAddr>) = if car_ap_st.active {
                    (
                        Some(car_ap_st.iface.as_str()),
                        car_ap_st
                            .ipv4
                            .parse::<IpAddr>()
                            .ok()
                            .or(Some(IpAddr::V4(CAR_AP_IPV4))),
                    )
                } else {
                    (
                        probe.wlan_iface.as_deref(),
                        probe.wlan_ip.as_deref().and_then(|s| s.parse::<IpAddr>().ok()),
                    )
                };
                if let Some(wlan_ip) = bind_ip {
                    let force_raw = if car_ap_st.active && !car_ap_st.iface.is_empty() {
                        Some(car_ap_st.iface.as_str())
                    } else {
                        None
                    };
                    let _ = self.start_lan_airplay_companion(
                        sup,
                        &cfg,
                        prefs,
                        mfi_auth,
                        bind_iface,
                        wlan_ip,
                        force_raw,
                        "Step 2 无线同网",
                    );
                    if prefs.mode == "wireless" {
                        let ssid_label = if car_ap_st.active {
                            car_ap_st.ssid.as_str()
                        } else {
                            probe.wlan_ssid.as_deref().unwrap_or("共享 Wi-Fi")
                        };
                        let hint = if probe.native_bluez_supported {
                            format!(
                                "无线热点 {ssid_label} ({wlan_ip}) 已就绪：开启无线 CarPlay 原车蓝牙引导即可自动唤醒 iPhone 无线 CarPlay"
                            )
                        } else {
                            format!(
                                "无线热点 {ssid_label} ({wlan_ip}) 已就绪，等待蓝牙 iAP2 触发：原车 {} 蓝牙由电话钥匙独占，请在手套箱插免驱 USB 蓝牙棒（CSR8510）或切换有线直连",
                                probe.tesla_bt_type
                            )
                        };
                        self.set_phase("WAIT_BT_DONGLE", &hint);
                    }
                } else if prefs.mode == "wireless" {
                    let hint = if probe.native_bluez_supported {
                        "无线待机中：开启「车载 5GHz 专网」或连接「共享 Wi-Fi」并开启无线 CarPlay 即可零外设投屏".to_owned()
                    } else {
                        format!(
                            "无线待机中：请开启「车载 5GHz 专网」或连接「共享 Wi-Fi」，并在手套箱插入免驱 USB 蓝牙棒（原车 {} 蓝牙由电话钥匙独占）",
                            probe.tesla_bt_type
                        )
                    };
                    self.set_phase("WAIT_BT_DONGLE", &hint);
                }
            } else if prefs.mode == "wireless" {
                let hint = if probe.native_bluez_supported {
                    "无线待机中：开启「车载 5GHz 专网」或连接「共享 Wi-Fi」并开启无线 CarPlay 即可零外设投屏".to_owned()
                } else {
                    format!(
                        "无线待机中：请开启「车载 5GHz 专网」或连接「共享 Wi-Fi」，并在手套箱插入免驱 USB 蓝牙棒（原车 {} 蓝牙由电话钥匙独占）",
                        probe.tesla_bt_type
                    )
                };
                self.set_phase("WAIT_BT_DONGLE", &hint);
            }
        }
    }
}

struct TeslaHotspotManager {
    inner: Box<dyn WirelessHotspotManager>,
    car_ap: Arc<CarSoftApManager>,
}

impl WirelessHotspotManager for TeslaHotspotManager {
    fn start(&self, timeout_millis: u64) -> Result<WirelessHotspotInfo, SessionError> {
        let mut info = self.inner.start(timeout_millis)?;
        let ap = self.car_ap.status();
        if ap.active {
            if ap.channel > 0 {
                info.channel = ap.channel;
            }
            if ap.frequency_mhz > 0 {
                info.frequency_mhz = Some(ap.frequency_mhz);
            }
            if let Some(bssid) = ap.bssid_bytes() {
                info.access_point_bssid = Some(bssid);
            }
            if !ap.band.is_empty() {
                info.band_label = ap.band;
            }
            info.backend = WirelessHotspotBackend::LocalOnlyHotspot;
            if !ap.iface.is_empty() {
                info.interface_name = Some(ap.iface);
            }
        }
        Ok(info)
    }

    fn validate_ready(&self) -> Result<(), SessionError> {
        self.inner.validate_ready()
    }

    fn on_car_play_confirmed(&self) {
        self.inner.on_car_play_confirmed();
    }

    fn connection_diagnostic_snapshot(&self) -> String {
        let ap = self.car_ap.status();
        if ap.active {
            format!(
                "car_softap={} ch={} leases={}",
                ap.iface, ap.channel, ap.dhcp_leases
            )
        } else {
            self.inner.connection_diagnostic_snapshot()
        }
    }

    fn close(&self) {
        self.inner.close();
    }
}

struct AbortOnClose {
    inner: Box<dyn Closeable>,
    abort: Arc<AtomicBool>,
    bt: Arc<TeslaBluezBluetooth>,
}

impl Closeable for AbortOnClose {
    fn close(&self) {
        self.abort.store(true, Ordering::Release);
        self.bt.notify_waiters();
        self.inner.close();
    }
}

struct TeslaWirelessParts {
    inner: DesktopParts,
    car_ap: Arc<CarSoftApManager>,
    bt: Arc<TeslaBluezBluetooth>,
    last_iphone: LastIphone,
    log: cars_core::Diag,
    state: std::sync::Weak<AppState>,
    stack_abort: Arc<AtomicBool>,
}

impl WirelessParts for TeslaWirelessParts {
    fn mfi(&self) -> Option<Arc<dyn MfiAuthenticator>> {
        self.inner.mfi()
    }

    fn network(&self, now: &SessionConfig) -> Result<Box<dyn WirelessHotspotManager>, SessionError> {
        let mgr = self.inner.network(now)?;
        if self.car_ap.status().active {
            Ok(Box::new(TeslaHotspotManager {
                inner: mgr,
                car_ap: self.car_ap.clone(),
            }))
        } else {
            Ok(mgr)
        }
    }

    fn radio_address(&self) -> Result<String, SessionError> {
        self.inner.radio_address()
    }

    fn media(&self, sink: Arc<dyn MediaSink>, microphone_enabled: bool) -> Arc<dyn AirPlayMediaHandler> {
        self.inner.media(sink, microphone_enabled)
    }

    fn advertise(
        &self,
        config: &AirPlayConfig,
        identity: &AirPlayIdentity,
        addresses: &[ScopedAddress],
    ) -> Result<Box<dyn Closeable>, SessionError> {
        self.stack_abort.store(false, Ordering::Release);
        let want_pair = self.bt.is_pairing_window_open();
        let _ = self.bt.sync_registrar_sync(want_pair, false);
        let adv = self.inner.advertise(config, identity, addresses)?;
        Ok(Box::new(AbortOnClose {
            inner: adv,
            abort: self.stack_abort.clone(),
            bt: self.bt.clone(),
        }))
    }

    fn connect_iphone(
        &self,
        now: &SessionConfig,
        on_pairing: PairingObserver,
    ) -> Result<Arc<dyn DuplexStream>, SessionError> {
        while !self.stack_abort.load(Ordering::Acquire) {
            if let Some((mac, link)) = self.bt.take_inbound_iap2_link() {
                *self.last_iphone.lock() = Some(mac.clone());
                self.bt.record_connected_phone(&mac, None);
                (self.log)(&format!("收到 iPhone ({mac}) 主动接入蓝牙 iAP2 RFCOMM，直接启动无线握手"));
                if let Some(st) = self.state.upgrade() {
                    st.phase_state.write().on_wireless_status(
                        "BT_CALLING",
                        "iPhone 已发起 CarPlay 蓝牙配对，正在拉起无线通道...",
                        has_apple_usb_in_sysfs(),
                    );
                }
                return to_duplex_stream(link, self.log.clone()).map_err(SessionError::Io);
            }

            // PlaidBox#9 sleep-quietness guard: while display backlight is off or S3 suspend is active,
            // do NOT poll BlueZ D-Bus, spawn /usr/bin/bt-type, or dial outbound RFCOMM.
            if is_vehicle_display_sleeping() || is_s3_suspend_in_progress() {
                self.bt.wait_for_activity(Duration::from_millis(2_000), &|| {
                    self.stack_abort.load(Ordering::Acquire)
                });
                continue;
            }

            if let Ok(paired) = self.bt.paired_devices() {
                let preferred_mac = self
                    .state
                    .upgrade()
                    .and_then(|s| {
                        let m = s.prefs.read().iphone_bt_mac.trim().to_owned();
                        (!m.is_empty()).then_some(m)
                    })
                    .or_else(|| now.iphone_bluetooth_address.clone());
                let manual_mac = self.bt.active_manual_target();
                // Pass `None` so preferred phone never locks out other paired iPhones when absent or held
                if let Ok(mut candidates) = iphone_candidates(&paired, None) {
                    let last = self.last_iphone.lock().clone();
                    candidates.sort_by_key(|device| {
                        let is_manual = manual_mac
                            .as_deref()
                            .is_some_and(|m| device.address.eq_ignore_ascii_case(m));
                        let is_pref = preferred_mac
                            .as_deref()
                            .is_some_and(|m| device.address.eq_ignore_ascii_case(m));
                        let is_last = last
                            .as_deref()
                            .is_some_and(|m| device.address.eq_ignore_ascii_case(m));
                        (!is_manual, !device.connected, !is_pref, !is_last)
                    });
                    for iphone in candidates {
                        if self.stack_abort.load(Ordering::Acquire) {
                            break;
                        }
                        if let Some((mac, link)) = self.bt.take_inbound_iap2_link() {
                            *self.last_iphone.lock() = Some(mac.clone());
                            self.bt.record_connected_phone(&mac, None);
                            (self.log)(&format!("收到 iPhone ({mac}) 主动接入蓝牙 iAP2 RFCOMM"));
                            return to_duplex_stream(link, self.log.clone()).map_err(SessionError::Io);
                        }
                        if self.bt.is_fresh_pair_grace_active(&iphone.address)
                            || self.bt.should_skip_dial_cooldown(&iphone.address)
                        {
                            continue;
                        }
                        self.bt.mark_dial_attempt(&iphone.address);
                        if let Some(st) = self.state.upgrade() {
                            st.phase_state.write().on_wireless_status(
                                "BT_CALLING",
                                &format!("正在通过蓝牙 iAP2 呼叫 {}...", iphone.name),
                                has_apple_usb_in_sysfs(),
                            );
                        }
                        (self.log)(&format!(
                            "RFCOMM connecting to {} {}",
                            iphone.name, iphone.address
                        ));
                        match self
                            .bt
                            .connect_rfcomm(&iphone.address, IAP2_IPHONE_UUID, on_pairing.clone())
                        {
                            Ok(link) => {
                                *self.last_iphone.lock() = Some(iphone.address.clone());
                                self.bt.record_connected_phone(&iphone.address, Some(&iphone.name));
                                self.bt.clear_dial_cooldown(&iphone.address);
                                return to_duplex_stream(link, self.log.clone()).map_err(SessionError::Io);
                            }
                            Err(err) => {
                                (self.log)(&format!(
                                    "RFCOMM to {} {} failed: {err}",
                                    iphone.name, iphone.address
                                ));
                                if let Some(st) = self.state.upgrade() {
                                    st.phase_state.write().on_wireless_status(
                                        "WAIT_WIRELESS",
                                        "无线 CarPlay 待机中，等待 iPhone 配对或自动回连...",
                                        has_apple_usb_in_sysfs(),
                                    );
                                }
                            }
                        }
                    }
                }
            }

            self.bt.wait_for_activity(Duration::from_millis(1_000), &|| {
                self.stack_abort.load(Ordering::Acquire)
            });
        }
        Err(SessionError::Io(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "wireless bootstrap stopped",
        )))
    }

    fn control(
        &self,
        session: Arc<dyn CsmSession>,
        args: WirelessControlArgs,
    ) -> Result<Iap2WirelessControlResult, SessionError> {
        self.inner.control(session, args)
    }
}

struct DaemonLanAirPlayListener {
    state: std::sync::Weak<AppState>,
    links: Arc<CarPlayLinks>,
}

impl AirPlaySessionListener for DaemonLanAirPlayListener {
    fn on_session_active(&self, session: &Arc<AirPlaySession>) {
        self.links.active(session);
    }

    fn on_session_ended(&self, session: &Arc<AirPlaySession>) {
        if let Some(st) = self.state.upgrade()
            && st.phase_state.read().connected_transport() == "wireless_lan"
        {
            st.sink.clear_stream();
        }
        self.links.ended(session);
    }

    fn on_debug_log(&self, message: &str) {
        if let Some(st) = self.state.upgrade() {
            st.log(format!("[无线 AirPlay] {message}"));
        }
    }

    fn on_transport_error(&self, message: &str) {
        if let Some(st) = self.state.upgrade() {
            st.log(format!("[无线 AirPlay 错误] {message}"));
        }
    }
}

fn run_fw_cmd_quiet(bin: &str, args: &[&str]) -> bool {
    std::process::Command::new(bin)
        .arg("-w")
        .arg("2")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn set_wireless_firewall(open: bool) {
    for bin in ["iptables", "ip6tables"] {
        if bin == "ip6tables" && !std::path::Path::new("/proc/net/ip6_tables_names").exists() {
            continue;
        }
        for iface_pat in ["wlan+", "ve-cp+", "eth0.22"] {
            for _ in 0..4 {
                if !run_fw_cmd_quiet(bin, &["-D", "INPUT", "-i", iface_pat, "-j", "CARPLAY_WLAN_IN"]) {
                    break;
                }
            }
        }
        let _ = run_fw_cmd_quiet(bin, &["-F", "CARPLAY_WLAN_IN"]);
        let _ = run_fw_cmd_quiet(bin, &["-X", "CARPLAY_WLAN_IN"]);
        if open {
            let _ = run_fw_cmd_quiet(bin, &["-N", "CARPLAY_WLAN_IN"]);
            if bin == "iptables" {
                let _ = run_fw_cmd_quiet(
                    bin,
                    &["-A", "CARPLAY_WLAN_IN", "-p", "udp", "--dport", "67", "-j", "ACCEPT"],
                );
            }
            let _ = run_fw_cmd_quiet(
                bin,
                &["-A", "CARPLAY_WLAN_IN", "-p", "udp", "--dport", "5353", "-j", "ACCEPT"],
            );
            let _ = run_fw_cmd_quiet(
                bin,
                &["-A", "CARPLAY_WLAN_IN", "-p", "tcp", "--dport", "7000:7020", "-j", "ACCEPT"],
            );
            let _ = run_fw_cmd_quiet(
                bin,
                &["-A", "CARPLAY_WLAN_IN", "-p", "tcp", "--dport", "32768:65535", "-j", "ACCEPT"],
            );
            let _ = run_fw_cmd_quiet(
                bin,
                &["-A", "CARPLAY_WLAN_IN", "-p", "udp", "--dport", "32768:65535", "-j", "ACCEPT"],
            );
            for iface_pat in ["wlan+", "ve-cp+", "eth0.22"] {
                let _ = run_fw_cmd_quiet(bin, &["-I", "INPUT", "1", "-i", iface_pat, "-j", "CARPLAY_WLAN_IN"]);
            }
        }
    }
}

fn collect_wlan_bind_addrs(wlan_iface: Option<&str>, fallback_ip: IpAddr) -> Vec<ScopedAddress> {
    let mut out = Vec::new();
    let mut seen_v4 = false;
    if let (Some(target_if), Ok(nics)) = (wlan_iface, cars_platform::pc_network().interfaces()) {
        for nic in nics {
            if nic.name != target_if {
                continue;
            }
            for addr in nic.addresses {
                if addr.is_loopback() || addr.is_unspecified() || addr.is_multicast() {
                    continue;
                }
                match addr {
                    IpAddr::V4(v4) if !v4.is_link_local() => {
                        seen_v4 = true;
                        out.push(ScopedAddress::unscoped(IpAddr::V4(v4)));
                    }
                    IpAddr::V6(v6) => {
                        let scope = if (v6.segments()[0] & 0xffc0) == 0xfe80 {
                            nic.index
                        } else {
                            0
                        };
                        out.push(ScopedAddress::new(IpAddr::V6(v6), scope));
                    }
                    _ => {}
                }
            }
        }
    }
    if !seen_v4 {
        out.insert(0, ScopedAddress::unscoped(fallback_ip));
    }
    out
}

fn read_sys_attr(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name))
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

fn quarantine_or_remove_corrupt_pairrecord(path: &Path) {
    let corrupt_path = path.with_extension("pairrecord.corrupt");
    let _ = fs::remove_file(&corrupt_path);
    if fs::rename(path, &corrupt_path).is_err() {
        let _ = fs::remove_file(path);
    }
}

fn is_pairrecord_corrupt_err(err: &UsbError) -> bool {
    matches!(
        err,
        UsbError::InvalidArgument(_)
            | UsbError::IllegalState(_)
            | UsbError::Protocol(_)
            | UsbError::Security(_)
    )
}

pub(crate) struct ResilientPairRecords {
    dir: PathBuf,
    udid: Option<String>,
    primary: DirectPairRecords,
    on_log: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

impl ResilientPairRecords {
    pub(crate) fn new(
        dir: &Path,
        udid: Option<&str>,
        on_log: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ) -> Result<Self, UsbError> {
        let clean_udid = udid.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let primary = DirectPairRecords::new(dir, clean_udid.as_deref())?;
        Ok(Self {
            dir: dir.to_path_buf(),
            udid: clean_udid,
            primary,
            on_log,
        })
    }

    fn warn_corrupt(&self, path: &Path, err: &UsbError) {
        let msg = format!(
            "[有线 USB] 检测到损坏的 Lockdown 配对文件 {} ({err})，已自动隔离并重建信任配对",
            path.display()
        );
        tracing::warn!("{msg}");
        if let Some(cb) = &self.on_log {
            cb(msg);
        }
    }
}

impl PairRecordSource for ResilientPairRecords {
    fn load(&self) -> Result<Option<LockdownPairRecord>, UsbError> {
        match self.primary.load() {
            Ok(Some(rec)) => return Ok(Some(rec)),
            Ok(None) => {}
            Err(err) if is_pairrecord_corrupt_err(&err) => {
                self.warn_corrupt(self.primary.path(), &err);
                quarantine_or_remove_corrupt_pairrecord(self.primary.path());
                if self.udid.is_some() {
                    return Ok(None);
                }
            }
            Err(err) => return Err(err),
        }

        if self.udid.is_some() {
            if let Ok(fallback) = DirectPairRecords::new(&self.dir, None) {
                match fallback.load() {
                    Ok(Some(rec)) => {
                        // DirectPairRecords::save writes via temp file + atomic rename;
                        // only remove legacy iphone.pairrecord after migration succeeds.
                        if self.primary.save(&rec).is_ok() {
                            let _ = fs::remove_file(fallback.path());
                        }
                        return Ok(Some(rec));
                    }
                    Ok(None) => {}
                    Err(err) if is_pairrecord_corrupt_err(&err) => {
                        self.warn_corrupt(fallback.path(), &err);
                        quarantine_or_remove_corrupt_pairrecord(fallback.path());
                    }
                    Err(_) => {}
                }
            }
        } else if let Ok(rd) = fs::read_dir(&self.dir) {
            let mut candidates: Vec<(SystemTime, PathBuf)> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("pairrecord"))
                .map(|p| {
                    let mtime = p
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(UNIX_EPOCH);
                    (mtime, p)
                })
                .collect();
            // Sort newest-modified first so a freshly saved record is found even if USB serial is transiently None
            candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            for (_, path) in candidates {
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                match LockdownPairRecord::restore_stored(&bytes) {
                    Ok(rec) => return Ok(Some(rec)),
                    Err(err) => {
                        self.warn_corrupt(&path, &err);
                        quarantine_or_remove_corrupt_pairrecord(&path);
                    }
                }
            }
        }
        Ok(None)
    }

    fn save(&self, record: &LockdownPairRecord) -> Result<(), UsbError> {
        self.primary.save(record)?;
        if self.udid.is_some() {
            let _ = fs::remove_file(self.dir.join("iphone.pairrecord"));
        }
        Ok(())
    }

    fn clear(&self) -> Result<(), UsbError> {
        self.primary.clear()?;
        if self.udid.is_some() {
            let _ = fs::remove_file(self.dir.join("iphone.pairrecord"));
        }
        Ok(())
    }

    fn can_pair(&self) -> bool {
        true
    }
}

pub(crate) fn count_lockdown_pair_records(data_dir: &Path) -> usize {
    let dir = data_dir.join("lockdown");
    let Ok(rd) = fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten()
        .filter(|e| {
            let p = e.path();
            p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("pairrecord")
        })
        .count()
}

pub(crate) fn format_apple_usb_diagnosis(
    vid_pid: &str,
    product: &str,
    speed: &str,
    phase: &str,
    phase_zh: &str,
    mfi_ready: bool,
    lockdown_paired: bool,
) -> String {
    if !mfi_ready {
        format!(
            "已检测到 iPhone ({vid_pid}, {product}, {speed})，但尚未导入离线 MFi 证书：请先在左侧导入 identity.pk8 与 certificate.p7b。"
        )
    } else if phase == "STREAMING" {
        format!("已连接 iPhone ({vid_pid}, {product}, {speed})：有线 USB CarPlay 全屏投屏运行中。")
    } else if phase == "LOCKDOWN_TRUST" {
        format!(
            "已检测到 iPhone ({vid_pid}, {product}, {speed})：请在手机解锁状态下点击弹窗「信任此电脑」，并输入手机锁屏密码完成确认（信任完成后无需拔线，车机将自动切入 CarPlay）。"
        )
    } else if phase == "IPHONE_LOCKED" {
        format!(
            "已检测到 iPhone ({vid_pid}, {product}, {speed})：手机处于锁屏或「USB 配件受限」状态，请解锁 iPhone 屏幕后自动继续握手（若仍无反应可点「重置手套箱 USB 供电」）。"
        )
    } else if phase == "IAP2_MFI_AUTH" {
        format!(
            "已检测到 iPhone ({vid_pid}, {product}, {speed})：手机已信任，正在执行 iAP2 与离线 MFi 加密握手并拉起 CarPlay 画面，请勿拔线..."
        )
    } else if phase == "IAP2_MFI_REJECTED" {
        format!(
            "已检测到 iPhone ({vid_pid}, {product}, {speed})：MFi 证书鉴权未通过（发送 0xAA01 后未收到 0xAA02 质询），请确认离线 MFi 证书有效或更换数据线重试。"
        )
    } else if phase == "WIRED_START_TIMEOUT" {
        format!(
            "已检测到 iPhone ({vid_pid}, {product}, {speed})：手机已解锁并通过信任，但 USB NCM 通道未收到 AirPlay 回连；请确认未禁用 CarPlay 或点击「重置手套箱 USB 供电」。"
        )
    } else if lockdown_paired {
        format!(
            "已检测到 iPhone ({vid_pid}, {product}, {speed}) · 手机信任记录已就绪：当前状态 — {phase_zh}（若长期停留在等待状态，可点击「重置手机信任」或「重置手套箱 USB 供电」）。"
        )
    } else {
        format!("已检测到 iPhone ({vid_pid}, {product}, {speed})：{phase_zh}")
    }
}

fn inspect_usb_bus(
    phase: &str,
    phase_zh: &str,
    mfi_ready: bool,
    lockdown_paired: bool,
    wireless_probe: &TeslaWirelessProbe,
    car_ap: &CarSoftApStatus,
) -> (Vec<UsbBusDevice>, bool, String) {
    let mut devs = Vec::new();
    if let Ok(rd) = fs::read_dir("/sys/bus/usb/devices") {
        for entry in rd.flatten() {
            let fname = entry.file_name().to_string_lossy().to_string();
            if !fname.as_bytes().first().is_some_and(|b| b.is_ascii_digit()) || fname.contains(':') {
                continue;
            }
            let p = entry.path();
            let vid = read_sys_attr(&p, "idVendor").to_ascii_lowercase();
            let pid = read_sys_attr(&p, "idProduct").to_ascii_lowercase();
            if vid.is_empty() || pid.is_empty() {
                continue;
            }
            let mut auth_s = read_sys_attr(&p, "authorized");
            let is_apple = vid == "05ac";
            if is_apple && auth_s == "0" {
                if fs::write(p.join("authorized"), "1").is_ok() {
                    auth_s = "1".to_owned();
                }
            }
            let busnum = read_sys_attr(&p, "busnum");
            let devnum = read_sys_attr(&p, "devnum");
            let bus_dev = if !busnum.is_empty() && !devnum.is_empty() {
                format!("{busnum}:{devnum} ({fname})")
            } else {
                fname.clone()
            };
            let prod = read_sys_attr(&p, "product");
            let mfg = read_sys_attr(&p, "manufacturer");
            let product = match (mfg.is_empty(), prod.is_empty()) {
                (false, false) if !prod.to_ascii_lowercase().starts_with(&mfg.to_ascii_lowercase()) => {
                    format!("{mfg} {prod}")
                }
                (_, false) => prod,
                (false, true) => mfg,
                (true, true) => format!("{vid}:{pid}"),
            };
            let speed = read_sys_attr(&p, "speed");
            let mut is_storage = false;
            if let Ok(sub) = fs::read_dir(&p) {
                for se in sub.flatten() {
                    let sname = se.file_name().to_string_lossy().to_string();
                    if sname.starts_with(&fname) && sname.contains(':') {
                        if read_sys_attr(&se.path(), "bInterfaceClass").eq_ignore_ascii_case("08") {
                            is_storage = true;
                        }
                    }
                }
            }
            let is_internal = (vid == "064b" && pid == "0007") || vid == "2c7c" || vid == "1d6b";
            let is_hub = !is_internal && read_sys_attr(&p, "bDeviceClass").eq_ignore_ascii_case("09");
            devs.push(UsbBusDevice {
                bus_dev,
                vid_pid: format!("{vid}:{pid}"),
                product,
                speed: if speed.is_empty() { "?".to_owned() } else { format!("{speed}M") },
                authorized: auth_s != "0",
                is_apple,
                is_internal,
                is_hub,
                is_storage,
            });
        }
    }
    devs.sort_by(|a, b| {
        b.is_apple
            .cmp(&a.is_apple)
            .then(a.is_internal.cmp(&b.is_internal))
            .then(a.is_hub.cmp(&b.is_hub))
            .then(a.bus_dev.cmp(&b.bus_dev))
    });

    let usb_power_disabled = Path::new("/var/etc/usb_power_disabled").exists();
    let apple = devs.iter().find(|d| d.is_apple);
    let ext_non_apple: Vec<&UsbBusDevice> = devs
        .iter()
        .filter(|d| !d.is_internal && !d.is_hub && !d.is_apple)
        .collect();
    let ext_hubs: Vec<&UsbBusDevice> = devs
        .iter()
        .filter(|d| !d.is_internal && d.is_hub)
        .collect();

    let diag = if let Some(ip) = apple {
        format_apple_usb_diagnosis(
            &ip.vid_pid,
            &ip.product,
            &ip.speed,
            phase,
            phase_zh,
            mfi_ready,
            lockdown_paired,
        )
    } else if usb_power_disabled {
        "检测到车机 /var/etc/usb_power_disabled 标志生效（手套箱 USB 供电被关闭）！请点击右侧「重置手套箱 USB 供电」恢复。".to_owned()
    } else if !ext_non_apple.is_empty() {
        let names: Vec<String> = ext_non_apple.iter().map(|d| format!("{} ({})", d.product, d.vid_pid)).collect();
        format!(
            "检测到手套箱总线当前连接着：{}，尚未发现 iPhone。⚠️ 特斯拉中控扶手箱与后排所有 Type-C 口均为【纯充电口、无数据线】；请将 iPhone 用数据线插入【副驾手套箱 USB-A 口】（或带供电 USB 集线器）。",
            names.join("、")
        )
    } else if !ext_hubs.is_empty() {
        let names: Vec<String> = ext_hubs.iter().map(|d| format!("{} ({})", d.product, d.vid_pid)).collect();
        format!(
            "已检测到手套箱 USB 集线器 ({}) 在线，等待插入 iPhone 数据线（若使用无源集线器出现断连，请直插手套箱口或换带供电集线器）。",
            names.join("、")
        )
    } else if wireless_probe.native_bluez_active && wireless_probe.bluez_dbus_ready {
        let alias_hint = wireless_probe
            .adapter_alias
            .as_deref()
            .map(|a| format!("「{a}」"))
            .unwrap_or_default();
        if car_ap.active {
            format!(
                "📶 车机自建 {} 专属热点 + 原车蓝牙零外设无线已就绪：热点「{}」(Ch {} · {}) + 蓝牙{alias_hint} 均在线。iPhone 无需开个人热点，保持自身 5G 流量，在特斯拉蓝牙连接 iPhone 即可自动无线 CarPlay！",
                car_ap.band, car_ap.ssid, car_ap.channel, car_ap.ipv4
            )
        } else if let Some(ip) = wireless_probe.wlan_ip.as_deref() {
            let ssid = wireless_probe.wlan_ssid.as_deref().unwrap_or("Wi-Fi");
            format!(
                "📶 原车蓝牙零外设无线模式已就绪：蓝牙{alias_hint} + 热点「{ssid}」({ip}) 均已上线。请在特斯拉原厂蓝牙菜单连接 iPhone，手机将自动弹出 CarPlay 无线投屏（建议开启左侧「车机自建 5GHz 热点」免开手机热点）。"
            )
        } else {
            "📶 原车蓝牙零外设模式已激活：请点击左侧「开启车机 5GHz 专属热点」，手机无需开个人热点即可自动连车机热点并保持 5G 上网。".to_owned()
        }
    } else if !wireless_probe.bluez_dbus_ready
        && wireless_probe.usb_bt_dongles.is_empty()
        && (car_ap.active || wireless_probe.wlan_ip.is_some())
    {
        let net_desc = if car_ap.active {
            format!("车机自建 {} 热点「{}」({})", car_ap.band, car_ap.ssid, car_ap.ipv4)
        } else {
            format!(
                "车机 Wi-Fi 热点「{}」({})",
                wireless_probe.wlan_ssid.as_deref().unwrap_or("Wi-Fi"),
                wireless_probe.wlan_ip.as_deref().unwrap_or("")
            )
        };
        if wireless_probe.native_bluez_supported {
            format!(
                "📶 {net_desc} 已上线：点击左侧「一键开启原车蓝牙零外设无线模式」即可免硬件直接唤醒 iOS 无线 CarPlay，或插手套箱数据线有线直连。"
            )
        } else {
            format!(
                "当前手套箱 USB 口未检测到 iPhone 或 USB 蓝牙棒。📶 {net_desc} 已上线：原车 {} 蓝牙由电话钥匙独占，如需无线请在手套箱分线器插免驱 USB 蓝牙棒（CSR8510），或插回手套箱 USB 数据线有线投屏。",
                wireless_probe.tesla_bt_type
            )
        }
    } else {
        "当前手套箱 USB 口未检测到 iPhone（仅检测到车机内置模块）。⚠️ 2022+ Model 3/Y 中控扶手箱与后排所有 Type-C 口均为【纯充电口、无数据线】；请将 iPhone 用数据线插入【副驾手套箱 USB-A 口】；若已插入无反应请换一根数据线或点击「重置手套箱 USB 供电」。".to_owned()
    };

    (devs, usb_power_disabled, diag)
}

fn load_or_create_pairing_store(path: PathBuf) -> Arc<PairingStore> {
    let file_lock = Arc::new(Mutex::new(()));
    let mut initial: std::collections::HashMap<String, String> = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let hook_path = path.clone();
    let hook_lock = file_lock.clone();
    let store = Arc::new(PairingStore::new(Some(Arc::new(move |id: &str, pk: &[u8]| {
        let _g = hook_lock.lock();
        let mut map: std::collections::HashMap<String, String> = fs::read_to_string(&hook_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        map.insert(id.to_owned(), hex::encode(pk));
        if let Ok(s) = serde_json::to_string_pretty(&map) {
            write_file_atomic(&hook_path, s.as_bytes());
        }
    }))));

    for (id, pk_hex) in initial.drain() {
        if let Ok(pk) = hex::decode(&pk_hex) {
            store.save(&id, &pk);
        }
    }
    store
}

struct DaemonAirPlayListener {
    state: std::sync::Weak<AppState>,
    transport: &'static str,
}

impl AirPlaySessionListener for DaemonAirPlayListener {
    fn on_session_active(&self, _session: &Arc<AirPlaySession>) {
        if let Some(st) = self.state.upgrade() {
            let audio_zh = if st.prefs.read().tesla_bt_audio_bypass {
                "音频走原车蓝牙"
            } else {
                "车机原生音响直出"
            };
            let zh = format!("CarPlay 60fps 加密画面投屏中（{audio_zh}）");
            if self.transport == "wired_usb" {
                st.wired_tracker.lock().reset();
            }
            st.phase_state.write().set_transport_streaming(self.transport, &zh);
            st.release_hfp_for_carplay_audio();
        }
    }

    fn on_session_ended(&self, _session: &Arc<AirPlaySession>) {
        if let Some(st) = self.state.upgrade() {
            if self.transport == "wireless" {
                st.car_ap.clear_last_client_ip();
            }
            let (fb_code, fb_zh) = if self.transport == "wireless" {
                ("WAIT_WIRELESS", "无线 CarPlay 会话已断开，等待重新连接...")
            } else {
                ("WAIT_CABLE", "CarPlay 会话已断开，等待重新连接...")
            };
            if st.phase_state.write().clear_transport(self.transport, fb_code, fb_zh) {
                *st.active_link.write() = None;
                st.sink.clear_stream();
                st.restore_hfp_after_carplay(false);
            }
        }
    }

    fn on_debug_log(&self, message: &str) {
        if let Some(st) = self.state.upgrade() {
            if self.transport == "wired_usb" {
                st.wired_tracker.lock().observe_log(message);
            }
            st.log(format!("[{}] {message}", self.transport));
        }
    }

    fn on_transport_error(&self, message: &str) {
        if let Some(st) = self.state.upgrade() {
            if self.transport == "wired_usb" {
                st.wired_tracker.lock().observe_log(message);
            }
            st.log(format!("[{} 错误] {message}", self.transport));
        }
    }
}

fn translate_link_status(prefix: &str, status: &LinkStatus) -> (&'static str, String) {
    match status {
        LinkStatus::Starting => (
            if prefix == "无线" { "WAIT_WIRELESS" } else { "WAIT_CABLE" },
            format!("{prefix}通道监听中，等待 iPhone 连接..."),
        ),
        LinkStatus::CallingPhone => (
            "WAIT_WIRELESS",
            "无线 CarPlay 待机中：在 iPhone「设置 → 通用 → CarPlay 车载 → 其他汽车」点击车机即可直接配对".to_owned(),
        ),
        LinkStatus::BluetoothPairing(p) => ("BT_PAIRING", format!("蓝牙配对请求: {p:?}")),
        LinkStatus::Joining { known_phone } => (
            "WIFI_JOINING",
            if *known_phone {
                "iPhone 正在通过 Wi-Fi 接入 AirPlay 通道...".to_owned()
            } else {
                "请在 iPhone 弹窗点击「使用 CarPlay 车载」...".to_owned()
            },
        ),
        LinkStatus::Pairing => ("LOCKDOWN_TRUST", "请解锁 iPhone，点击弹窗「信任」并输入手机锁屏密码完成确认...".to_owned()),
        LinkStatus::ConnectingControl => ("IAP2_MFI_AUTH", "手机已信任，正在执行 iAP2 与离线 MFi 加密签名握手...".to_owned()),
        LinkStatus::Locked { .. } => ("IPHONE_LOCKED", "iPhone 已锁屏，请解锁手机以启动 CarPlay".to_owned()),
        LinkStatus::Failed { message, .. } => ("WAITING", format!("{prefix}等待中: {message}")),
    }
}

fn list_usb_iphones() -> Vec<String> {
    let Ok(host) = cars_platform::usb_host() else {
        return Vec::new();
    };
    let Ok(devs) = host.devices() else {
        return Vec::new();
    };
    devs.into_iter()
        .filter(|d| d.vendor_id == 0x05ac)
        .map(|d| format!("Apple 05ac:{:04x} ({})", d.product_id, d.key))
        .collect()
}

fn load_or_create_airplay_identity(path: &Path) -> AirPlayIdentity {
    if let Ok(raw) = fs::read_to_string(path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let (Some(sk_h), Some(pk_h), Some(pid)) = (
                v.get("private_key").and_then(|x| x.as_str()),
                v.get("public_key").and_then(|x| x.as_str()),
                v.get("pairing_id").and_then(|x| x.as_str()),
            ) {
                if let (Ok(sk), Ok(pk)) = (hex::decode(sk_h), hex::decode(pk_h)) {
                    if sk.len() == 32 && pk.len() == 32 {
                        let mut priv_k = [0u8; 32];
                        let mut pub_k = [0u8; 32];
                        priv_k.copy_from_slice(&sk);
                        pub_k.copy_from_slice(&pk);
                        return AirPlayIdentity {
                            private_key: priv_k,
                            public_key: pub_k,
                            pairing_id: pid.to_owned(),
                        };
                    }
                }
            }
        }
    }
    let id = AirPlayIdentity::generate(&OsRandom);
    let obj = serde_json::json!({
        "private_key": hex::encode(id.private_key),
        "public_key": hex::encode(id.public_key),
        "pairing_id": id.pairing_id,
    });
    if let Ok(s) = serde_json::to_string_pretty(&obj) {
        write_file_atomic(path, s.as_bytes());
    }
    id
}

fn regenerate_host_ids(path: &Path) -> HostIds {
    let ids = HostIds {
        host_id: uuid::Uuid::new_v4().to_string().to_uppercase(),
        system_buid: uuid::Uuid::new_v4().to_string().to_uppercase(),
    };
    let obj = serde_json::json!({
        "host_id": ids.host_id,
        "system_buid": ids.system_buid,
    });
    if let Ok(s) = serde_json::to_string_pretty(&obj) {
        write_file_atomic(path, s.as_bytes());
    }
    ids
}

fn load_or_create_host_ids(path: &Path) -> HostIds {
    if let Ok(raw) = fs::read_to_string(path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let (Some(hid), Some(buid)) = (
                v.get("host_id").and_then(|x| x.as_str()),
                v.get("system_buid").and_then(|x| x.as_str()),
            ) {
                return HostIds {
                    host_id: hid.to_owned(),
                    system_buid: buid.to_owned(),
                };
            }
        }
    }
    regenerate_host_ids(path)
}

fn write_heartbeat_and_statusbar(st: &AppState) {
    let _ = fs::create_dir_all(SVC_RUN_DIR);
    let _ = fs::create_dir_all(STATUSBAR_DIR);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let hb = serde_json::json!({
        "app_id": "carplay.native",
        "version": VERSION,
        "pid": std::process::id(),
        "port": CARPLAY_PORT,
        "ts": now,
    });
    let _ = fs::write(HEARTBEAT_FILE, hb.to_string());

    let prefs = st.prefs.read();
    if !prefs.statusbar_visible {
        let _ = fs::remove_file(STATUSBAR_FILE);
        return;
    }
    let vstats = st.sink.stats();
    let mfi = st.mfi.status();
    let (detail, dot, online) = if vstats.stream_active {
        (format!("{}fps", prefs.fps), "green", true)
    } else if st.selftest.is_running() {
        ("自检中".to_owned(), "blue", true)
    } else if mfi.ready {
        ("就绪".to_owned(), "green", true)
    } else {
        ("待证书".to_owned(), "amber", false)
    };
    let subtitle = if vstats.stream_active {
        format!("{} · {} 帧", prefs.mode, vstats.frames_total)
    } else if mfi.ready {
        format!("{} · {}", prefs.mode, mfi.key_type)
    } else {
        "打开 CarPlay 导入离线 MFi 证书".to_owned()
    };
    let sb = serde_json::json!({
        "app_id": "carplay.native",
        "label": "CarPlay",
        "detail": detail,
        "title": "PlaidBox 原生 CarPlay",
        "subtitle": subtitle,
        "nwid": format!("127.0.0.1:{CARPLAY_PORT}"),
        "dot": dot,
        "online": online,
        "theme": "auto",
        "display_mode": "full",
        "anchor": "auto_left",
        "bg_color": "",
        "text_color": "",
        "border_color": "",
        "radius": 16,
        "show_dot": true,
        "updated_at": now.to_string(),
    });
    let tmp = format!("{STATUSBAR_FILE}.tmp.{}", std::process::id());
    if fs::write(&tmp, sb.to_string()).is_ok() {
        let _ = fs::rename(&tmp, STATUSBAR_FILE);
    }
}

// ---------------- HTTP / WebSocket Handlers ----------------

#[derive(Deserialize, Default)]
struct StatusQuery {
    #[serde(default)]
    ui_waiting: Option<u8>,
}

async fn api_status(
    State(st): State<Arc<AppState>>,
    Query(q): Query<StatusQuery>,
) -> Json<StatusResponse> {
    st.window_mgr.touch_ui_poll();
    let ui_waiting = q.ui_waiting == Some(1);
    let st_bg = st.clone();
    let (
        phase,
        phase_zh,
        connected_transport,
        mfi_st,
        qr_portal,
        wireless_probe,
        car_ap,
        usb_iphones,
        usb_bus_devices,
        usb_power_disabled,
        usb_diagnosis_zh,
        lockdown_paired,
        lockdown_records,
    ) = tokio::task::spawn_blocking(move || {
        let (phase, phase_zh, connected_transport) = st_bg.phase_state.read().snapshot();
        let mfi_st = st_bg.mfi.status();
        let qr_portal = st_bg.mfi.qr_portal_status();
        let lockdown_records = count_lockdown_pair_records(&st_bg.data_dir);
        let lockdown_paired = lockdown_records > 0;
        let mut wireless_probe = probe_tesla_wireless();
        wireless_probe.switching =
            wireless_probe.switching || st_bg.wireless_toggling.load(Ordering::Acquire);
        if ui_waiting
            && connected_transport == "none"
            && mfi_st.ready
            && !st_bg.selftest.is_running()
            && !wireless_probe.switching
        {
            let mode = st_bg.prefs.read().mode.clone();
            if (mode == "auto" || mode == "wireless") && wireless_probe.bluez_dbus_ready {
                let was_open = st_bg.bt.is_pairing_window_open();
                st_bg.bt.touch_ui_waiting_lease();
                if !was_open || !wireless_probe.bluez_discoverable {
                    let _ = st_bg.bt.sync_registrar_sync(true, true);
                    if !wireless_probe.bluez_discoverable && set_bluez_discoverable_sync(true) {
                        wireless_probe.bluez_discoverable = true;
                    }
                }
            }
        }
        let car_ap = st_bg.car_ap.status();
        let (usb_bus_devices, usb_power_disabled, usb_diagnosis_zh) = inspect_usb_bus(
            &phase,
            &phase_zh,
            mfi_st.ready,
            lockdown_paired,
            &wireless_probe,
            &car_ap,
        );
        let usb_iphones = list_usb_iphones();
        (
            phase,
            phase_zh,
            connected_transport,
            mfi_st,
            qr_portal,
            wireless_probe,
            car_ap,
            usb_iphones,
            usb_bus_devices,
            usb_power_disabled,
            usb_diagnosis_zh,
            lockdown_paired,
            lockdown_records,
        )
    })
    .await
    .unwrap_or_else(|_| {
        let (phase, phase_zh, connected_transport) = st.phase_state.read().snapshot();
        (
            phase,
            phase_zh,
            connected_transport,
            st.mfi.status(),
            QrPortalStatus {
                active: false,
                port: crate::mfi_store::QR_PORTAL_PORT,
                urls: Vec::new(),
                remaining_secs: 0,
            },
            TeslaWirelessProbe {
                tesla_bt_type: "unknown".to_owned(),
                oem_btd_running: false,
                bluez_dbus_ready: false,
                bluez_adapter_powered: false,
                bluez_discoverable: false,
                native_bluez_supported: false,
                native_bluez_active: false,
                native_bluez_overridden: false,
                switching: st.wireless_toggling.load(Ordering::Acquire),
                adapter_alias: None,
                adapter_class: None,
                vhci_available: false,
                hci_adapters: Vec::new(),
                usb_bt_dongles: Vec::new(),
                serial_bt_ttys: Vec::new(),
                wlan_iface: None,
                wlan_ip: None,
                wlan_ssid: None,
                wlan_has_saved_passphrase: false,
                summary_zh: String::new(),
            },
            CarSoftApStatus::idle(),
            Vec::new(),
            Vec::new(),
            false,
            String::new(),
            false,
            0,
        )
    });

    let (prefs_public, has_wifi_passphrase, preferred_mac) = {
        let p = st.prefs.read();
        (
            p.redacted_for_api(),
            !p.wifi_passphrase.is_empty(),
            p.iphone_bt_mac.clone(),
        )
    };
    let streaming_mac = if connected_transport == "wireless" || connected_transport == "wireless_lan" {
        st.last_iphone.lock().clone()
    } else {
        None
    };
    let paired_phones = st
        .bt
        .list_managed_phones(
            &preferred_mac,
            streaming_mac.as_deref(),
            wireless_probe.bluez_dbus_ready,
        )
        .await;
    let bt_pairing_prompt = st.bt.current_pairing_prompt();
    let logs_redacted: Vec<String> = st.logs.lock().iter().map(|l| redact_diag_line(l)).collect();

    Json(StatusResponse {
        ok: true,
        version: VERSION.to_owned(),
        phase,
        phase_zh,
        connected_transport,
        selftest_running: st.selftest.is_running(),
        airplay_paired: !st.pairings.is_empty(),
        has_wifi_passphrase,
        mfi: mfi_st,
        qr_portal,
        video: st.sink.stats(),
        prefs: prefs_public,
        wireless_probe,
        car_ap,
        lan_relay: st.lan_relay.status(),
        netns: st.netns_status.read().clone(),
        usb_iphones,
        usb_bus_devices,
        usb_power_disabled,
        usb_diagnosis_zh,
        lockdown_paired,
        lockdown_records,
        window_maximized: st.window_mgr.cached_maximized(),
        paired_phones,
        bt_pairing_prompt,
        logs: logs_redacted,
    })
}

#[derive(Deserialize, Default)]
struct WindowFullscreenReq {
    #[serde(default)]
    maximize: Option<bool>,
}

async fn api_window_fullscreen(
    State(st): State<Arc<AppState>>,
    req: Option<Json<WindowFullscreenReq>>,
) -> impl IntoResponse {
    let target = req
        .and_then(|j| j.0.maximize)
        .unwrap_or_else(|| !st.window_mgr.cached_maximized().unwrap_or(false));
    match st.window_mgr.set_maximized(target).await {
        Ok(()) => {
            st.log(if target {
                "[窗口管理] 已通过 CenterDisplayDbus 切换 CarPlay 至全屏模式"
            } else {
                "[窗口管理] 已通过 CenterDisplayDbus 切换 CarPlay 至卡片窗口模式"
            });
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "ok": true,
                    "window_maximized": target,
                    "message": if target { "已切换全屏显示" } else { "已切换卡片窗口" }
                })),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "window_maximized": st.window_mgr.cached_maximized(),
                "error": e
            })),
        ),
    }
}

pub(crate) fn redact_diag_line(line: &str) -> String {
    // Scrub private key blocks completely if ever surfaced in an error log
    if line.contains("PRIVATE KEY") {
        return "[REDACTED_PRIVATE_KEY]".to_owned();
    }
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    while i < len {
        // 1. Scrub passphrase / wifi_passphrase / car_softap_passphrase / psk in both key=val and JSON "key": "val" forms
        let at_key_boundary = i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_');
        if at_key_boundary {
            let matched_name = [
                b"car_softap_passphrase".as_slice(),
                b"wifi_passphrase".as_slice(),
                b"passphrase".as_slice(),
                b"sap_pwd".as_slice(),
                b"sappwd".as_slice(),
                b"psk".as_slice(),
            ]
            .into_iter()
            .find(|k| i + k.len() < len && bytes[i..i + k.len()].eq_ignore_ascii_case(k))
            .map(|k| k.len());
            if let Some(klen) = matched_name {
                let mut sep = i + klen;
                if sep < len && matches!(bytes[sep], b'"' | b'\'') {
                    sep += 1;
                }
                while sep < len && bytes[sep] == b' ' {
                    sep += 1;
                }
                if sep < len && matches!(bytes[sep], b'=' | b':') {
                    sep += 1;
                    while sep < len && bytes[sep] == b' ' {
                        sep += 1;
                    }
                    out.push_str(&line[i..sep]);
                    if sep < len && matches!(bytes[sep], b'"' | b'\'') {
                        let quote = bytes[sep];
                        out.push(quote as char);
                        out.push_str("***");
                        out.push(quote as char);
                        i = sep + 1;
                        while i < len && bytes[i] != quote {
                            if bytes[i] == b'\\' && i + 1 < len {
                                i += 2;
                            } else {
                                i += 1;
                            }
                        }
                        if i < len && bytes[i] == quote {
                            i += 1;
                        }
                    } else {
                        out.push_str("***");
                        i = sep;
                        while i < len
                            && !bytes[i].is_ascii_whitespace()
                            && !matches!(bytes[i], b',' | b';' | b')' | b']' | b'}' | b'"' | b'\'')
                        {
                            i += 1;
                        }
                    }
                    continue;
                }
            }
        }

        // 2. Scrub 6-octet MAC addresses (XX:XX:XX:XX:XX:XX) without touching [HH:MM:SS] or VID:PID
        if i + 17 <= len
            && (i == 0 || (!bytes[i - 1].is_ascii_hexdigit() && bytes[i - 1] != b':'))
            && (i + 17 == len || (!bytes[i + 17].is_ascii_hexdigit() && bytes[i + 17] != b':'))
            && (0..6).all(|g| {
                let off = i + g * 3;
                bytes[off].is_ascii_hexdigit()
                    && bytes[off + 1].is_ascii_hexdigit()
                    && (g == 5 || bytes[off + 2] == b':')
            })
        {
            out.push_str(&line[i..i + 5]);
            out.push_str(":**:**:**:");
            out.push_str(&line[i + 15..i + 17]);
            i += 17;
            continue;
        }

        // 3. Scrub Apple UDIDs at hex-token boundaries (does not greedily absorb adjacent word-)
        if bytes[i].is_ascii_hexdigit() && (i == 0 || !bytes[i - 1].is_ascii_hexdigit()) {
            // 3a. Modern 8-16 hyphenated UDID (e.g. 00008110-0011223344556677)
            if i + 25 <= len
                && bytes[i + 8] == b'-'
                && bytes[i..i + 8].iter().all(|b| b.is_ascii_hexdigit())
                && bytes[i + 9..i + 25].iter().all(|b| b.is_ascii_hexdigit())
                && (i + 25 == len || !bytes[i + 25].is_ascii_hexdigit())
            {
                out.push_str(&line[i..i + 6]);
                out.push_str("***");
                out.push_str(&line[i + 21..i + 25]);
                i += 25;
                continue;
            }
            // 3b. Pure 24-hex or 40-hex UDID/serial
            let mut j = i;
            while j < len && bytes[j].is_ascii_hexdigit() {
                j += 1;
            }
            let hex_len = j - i;
            if hex_len == 24 || hex_len == 40 {
                out.push_str(&line[i..i + 6]);
                out.push_str("***");
                out.push_str(&line[j - 4..j]);
                i = j;
                continue;
            }
        }

        let ch = line[i..].chars().next().unwrap_or('?');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn append_handshake_log(line: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    const LOG_DIR: &str = "/run/appstore/services/carplay.native";
    const LOG_PATH: &str = "/run/appstore/services/carplay.native/handshake.log";
    const LOG_OLD: &str = "/run/appstore/services/carplay.native/handshake.log.1";
    const MAX_BYTES: u64 = 32 * 1024;
    static FILE_LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    let _g = FILE_LOCK.get_or_init(|| Mutex::new(())).lock();
    if let Ok(meta) = fs::symlink_metadata(LOG_DIR) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return;
        }
    } else if fs::create_dir_all(LOG_DIR).is_err() {
        return;
    }
    if let Ok(meta) = fs::symlink_metadata(LOG_PATH) {
        if meta.file_type().is_symlink() {
            return;
        }
        if meta.len() >= MAX_BYTES && fs::rename(LOG_PATH, LOG_OLD).is_err() {
            let _ = fs::remove_file(LOG_PATH);
        }
    }
    let mut opts = fs::OpenOptions::new();
    opts.create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    if let Ok(mut f) = opts.open(LOG_PATH) {
        if f.metadata().map(|m| m.len() >= MAX_BYTES).unwrap_or(false) {
            let _ = f.set_len(0);
        }
        let clean = redact_diag_line(line);
        let _ = writeln!(f, "{clean}");
    }
}

async fn api_diag(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let st_bg = st.clone();
    let (phase, phase_zh, connected_transport, lockdown_records, usb_iphones, usb_bus_devices, logs) =
        tokio::task::spawn_blocking(move || {
            let (phase, phase_zh, connected_transport) = st_bg.phase_state.read().snapshot();
            let lockdown_records = count_lockdown_pair_records(&st_bg.data_dir);
            let mfi_st = st_bg.mfi.status();
            let wireless_probe = probe_tesla_wireless();
            let car_ap = st_bg.car_ap.status();
            let (usb_bus_devices, _, _) = inspect_usb_bus(
                &phase,
                &phase_zh,
                mfi_st.ready,
                lockdown_records > 0,
                &wireless_probe,
                &car_ap,
            );
            let usb_iphones = list_usb_iphones();
            let logs: Vec<String> = st_bg.logs.lock().iter().map(|l| redact_diag_line(l)).collect();
            (
                phase,
                phase_zh,
                connected_transport,
                lockdown_records,
                usb_iphones,
                usb_bus_devices,
                logs,
            )
        })
        .await
        .unwrap_or_else(|_| {
            let (phase, phase_zh, connected_transport) = st.phase_state.read().snapshot();
            (phase, phase_zh, connected_transport, 0, Vec::new(), Vec::new(), Vec::new())
        });

    Json(serde_json::json!({
        "ok": true,
        "version": VERSION,
        "phase": phase,
        "phase_zh": phase_zh,
        "connected_transport": connected_transport,
        "lockdown_paired": lockdown_records > 0,
        "lockdown_records": lockdown_records,
        "usb_iphones": usb_iphones,
        "usb_bus_devices": usb_bus_devices,
        "logs": logs,
    }))
}

async fn api_usb_recover(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let st_bg = st.clone();
    let (notes, usb_bus_devices, usb_power_disabled, usb_diagnosis_zh) = tokio::task::spawn_blocking(move || {
        let mut msgs = Vec::new();
        if Path::new("/var/etc/usb_power_disabled").exists() {
            let _ = fs::remove_file("/var/etc/usb_power_disabled");
            msgs.push("已清除 usb_power_disabled 标志".to_owned());
        }
        if Path::new("/usr/bin/usb-power").exists() {
            let off_ok = run_usb_power_bounded("off", Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(700));
            let on_ok = run_usb_power_bounded("on", Duration::from_secs(2));
            let boost_ok = run_usb_power_bounded("boost", Duration::from_secs(3));
            msgs.push(format!("VBUS 断电重上电 off={off_ok} on={on_ok} boost={boost_ok}"));
        } else {
            msgs.push("未发现 /usr/bin/usb-power（跳过硬件供电命令）".to_owned());
        }
        for udev in ["/bin/udevadm", "/sbin/udevadm", "/usr/bin/udevadm"] {
            if Path::new(udev).exists() {
                let _ = std::process::Command::new(udev)
                    .args(["trigger", "--subsystem-match=usb", "--action=change"])
                    .status();
                msgs.push("已触发 udev USB 重枚举".to_owned());
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(800));
        let notes = msgs.join("；");
        st_bg.log(format!("[有线 USB] 已执行手套箱 USB 供电恢复与总线重枚举 ({notes})"));
        st_bg.restart_supervisors();
        let (phase, phase_zh, _) = st_bg.phase_state.read().snapshot();
        let lockdown_paired = count_lockdown_pair_records(&st_bg.data_dir) > 0;
        let mut wireless_probe = probe_tesla_wireless();
        wireless_probe.switching =
            wireless_probe.switching || st_bg.wireless_toggling.load(Ordering::Acquire);
        let car_ap = st_bg.car_ap.status();
        let (usb_bus_devices, usb_power_disabled, usb_diagnosis_zh) = inspect_usb_bus(
            &phase,
            &phase_zh,
            st_bg.mfi.status().ready,
            lockdown_paired,
            &wireless_probe,
            &car_ap,
        );
        (notes, usb_bus_devices, usb_power_disabled, usb_diagnosis_zh)
    })
    .await
    .unwrap_or_else(|e| (format!("执行异常: {e}"), Vec::new(), false, String::new()));

    Json(serde_json::json!({
        "ok": true,
        "message": format!("已执行手套箱 USB 恢复：{notes}"),
        "usb_bus_devices": usb_bus_devices,
        "usb_power_disabled": usb_power_disabled,
        "usb_diagnosis_zh": usb_diagnosis_zh,
    }))
}

async fn api_mfi_status(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let st_bg = st.clone();
    let (mfi, qr_portal) = tokio::task::spawn_blocking(move || (st_bg.mfi.status(), st_bg.mfi.qr_portal_status()))
        .await
        .unwrap_or_else(|_| (st.mfi.status(), QrPortalStatus {
            active: false,
            port: crate::mfi_store::QR_PORTAL_PORT,
            urls: Vec::new(),
            remaining_secs: 0,
        }));
    Json(serde_json::json!({
        "ok": true,
        "mfi": mfi,
        "qr_portal": qr_portal,
    }))
}

async fn api_mfi_scan_usb(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let st_bg = st.clone();
    match tokio::task::spawn_blocking(move || match st_bg.mfi.scan_usb_and_import() {
        Ok(res) => Ok(res),
        Err(usb_err) => {
            // Opportunistically retry onboard hardware MFi once if cold-boot I2C probe missed
            if !st_bg.mfi.status().ready
                && let Ok(hw_mfi) = st_bg.mfi.activate_hardware_mfi()
            {
                return Ok(("hardware_i2c".to_owned(), hw_mfi));
            }
            Err(usb_err)
        }
    })
    .await
    {
        Ok(Ok((src, mfi))) => {
            if src == "hardware_i2c" {
                st.log(format!(
                    "已自动探测并启用原车板载硬件 MFi 协处理器 ({})",
                    mfi.key_type
                ));
            } else {
                st.log(format!(
                    "已从 U 盘 ({src}) 自动导入并验签 MFi 证书 ({})",
                    mfi.key_type
                ));
            }
            (StatusCode::OK, Json(serde_json::json!({"ok": true, "source": src, "mfi": mfi})))
        }
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e.to_string()}))),
    }
}

async fn api_mfi_upload(State(st): State<Arc<AppState>>, Json(p): Json<UploadMfiPayload>) -> impl IntoResponse {
    let kb = match base64::engine::general_purpose::STANDARD.decode(p.identity_b64.trim()) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": format!("私钥解码失败: {e}")}))),
    };
    let cb = match base64::engine::general_purpose::STANDARD.decode(p.certificate_b64.trim()) {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": format!("证书解码失败: {e}")}))),
    };
    let st_bg = st.clone();
    match tokio::task::spawn_blocking(move || st_bg.mfi.import_bytes(&kb, &cb)).await {
        Ok(Ok(mfi)) => {
            st.log(format!("已通过界面上传并验签离线 MFi 证书 ({})", mfi.key_type));
            (StatusCode::OK, Json(serde_json::json!({"ok": true, "mfi": mfi})))
        }
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e.to_string()}))),
    }
}

#[derive(Deserialize)]
struct FsListQuery {
    path: Option<String>,
}

async fn api_mfi_fs_list(Query(q): Query<FsListQuery>) -> impl IntoResponse {
    match tokio::task::spawn_blocking(move || MfiStore::list_local_fs(q.path.as_deref())).await {
        Ok(Ok(v)) => (StatusCode::OK, Json(v)),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e.to_string()}))),
    }
}

#[derive(Deserialize)]
struct ImportPathsReq {
    key_path: String,
    cert_path: String,
}

async fn api_mfi_import_paths(State(st): State<Arc<AppState>>, Json(req): Json<ImportPathsReq>) -> impl IntoResponse {
    let st_bg = st.clone();
    match tokio::task::spawn_blocking(move || st_bg.mfi.import_from_paths(&req.key_path, &req.cert_path)).await {
        Ok(Ok(mfi)) => {
            st.log(format!("已从车机本地路径导入并验签 MFi 证书 ({})", mfi.key_type));
            (StatusCode::OK, Json(serde_json::json!({"ok": true, "mfi": mfi})))
        }
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e.to_string()}))),
    }
}

#[derive(Deserialize)]
struct QrToggleReq {
    enable: bool,
}

async fn api_mfi_use_hardware(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let st_bg = st.clone();
    match tokio::task::spawn_blocking(move || st_bg.mfi.activate_hardware_mfi()).await {
        Ok(Ok(mfi)) => {
            st.log(format!(
                "已启用并验签原车板载硬件 MFi 协处理器 ({}, cert={}B)",
                mfi.key_type, mfi.cert_bytes
            ));
            (StatusCode::OK, Json(serde_json::json!({"ok": true, "mfi": mfi})))
        }
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e.to_string()}))),
    }
}

async fn api_mfi_qr_portal(State(st): State<Arc<AppState>>, Json(req): Json<QrToggleReq>) -> impl IntoResponse {
    if req.enable {
        match st.mfi.start_qr_portal().await {
            Ok(qr) => (StatusCode::OK, Json(serde_json::json!({"ok": true, "qr_portal": qr}))),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e}))),
        }
    } else {
        let st_bg = st.clone();
        let qr = tokio::task::spawn_blocking(move || st_bg.mfi.stop_qr_portal())
            .await
            .unwrap_or(QrPortalStatus {
                active: false,
                port: crate::mfi_store::QR_PORTAL_PORT,
                urls: Vec::new(),
                remaining_secs: 0,
            });
        (StatusCode::OK, Json(serde_json::json!({"ok": true, "qr_portal": qr})))
    }
}

async fn api_prefs_update(State(st): State<Arc<AppState>>, Json(mut new_prefs): Json<CarPlayPrefs>) -> Json<serde_json::Value> {
    new_prefs.res_migrated_v106 = true;
    new_prefs.net_mode_migrated_v117 = true;
    let st_bg = st.clone();
    let returned_prefs = tokio::task::spawn_blocking(move || {
        let (need_restart, public_prefs) = {
            let mut p = st_bg.prefs.write();
            // Because `/api/status` redacts passphrases to empty strings, preserve stored passphrases
            // when clients POST back modified `lastStatus.prefs` (use `/api/wifi/channel` with
            // `clear_passphrase: true` to explicitly clear `wifi_passphrase`).
            if new_prefs.wifi_passphrase.is_empty() && !p.wifi_passphrase.is_empty() {
                new_prefs.wifi_passphrase = p.wifi_passphrase.clone();
            }
            if new_prefs.car_softap_passphrase.is_empty() && !p.car_softap_passphrase.is_empty() {
                new_prefs.car_softap_passphrase = p.car_softap_passphrase.clone();
            }
            new_prefs.sanitize();
            let session_changed = p.mode != new_prefs.mode
                || p.width != new_prefs.width
                || p.height != new_prefs.height
                || p.fps != new_prefs.fps
                || p.width_mm != new_prefs.width_mm
                || p.hevc != new_prefs.hevc
                || p.tesla_bt_audio_bypass != new_prefs.tesla_bt_audio_bypass
                || p.wifi_ssid != new_prefs.wifi_ssid
                || p.wifi_passphrase != new_prefs.wifi_passphrase
                || p.iphone_bt_mac != new_prefs.iphone_bt_mac
                || p.uart_bt_tty != new_prefs.uart_bt_tty
                || p.upstream_ws_url != new_prefs.upstream_ws_url
                || p.car_softap_enabled != new_prefs.car_softap_enabled
                || p.wireless_net_mode != new_prefs.wireless_net_mode
                || p.car_softap_ssid != new_prefs.car_softap_ssid
                || p.car_softap_passphrase != new_prefs.car_softap_passphrase;
            *p = new_prefs.clone();
            p.save(&st_bg.prefs_path);
            (session_changed, p.redacted_for_api())
        };
        st_bg.log(format!(
            "已更新配置: mode={} {}x{}@{}fps fit={} dpi={}mm hevc={} bt_bypass={} net_mode={} car_ap={}",
            public_prefs.mode,
            public_prefs.width,
            public_prefs.height,
            public_prefs.fps,
            public_prefs.canvas_fit,
            public_prefs.width_mm,
            public_prefs.hevc,
            public_prefs.tesla_bt_audio_bypass,
            public_prefs.wireless_net_mode,
            public_prefs.car_softap_enabled
        ));
        if public_prefs.tesla_bt_audio_bypass {
            st_bg.restore_hfp_after_carplay(false);
        }
        if need_restart {
            st_bg.restart_supervisors();
        }
        write_heartbeat_and_statusbar(&st_bg);
        public_prefs
    })
    .await
    .unwrap_or_else(|_| st.prefs.read().redacted_for_api());
    Json(serde_json::json!({"ok": true, "prefs": returned_prefs}))
}

#[derive(Deserialize)]
struct ActionReq {
    action: String,
    #[serde(default)]
    dark: Option<bool>,
}

async fn api_control(State(st): State<Arc<AppState>>, Json(req): Json<ActionReq>) -> Json<serde_json::Value> {
    match req.action.as_str() {
        "restart" => {
            let st_bg = st.clone();
            let _ = tokio::task::spawn_blocking(move || st_bg.restart_supervisors()).await;
        }
        "reset_trust" => {
            let st_bg = st.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let ldir = st_bg.data_dir.join("lockdown");
                let mut cleared = 0usize;
                if let Ok(rd) = fs::read_dir(&ldir) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        let ext = p.extension().and_then(|s| s.to_str());
                        if matches!(ext, Some("pairrecord") | Some("corrupt"))
                            && fs::remove_file(&p).is_ok()
                        {
                            if ext == Some("pairrecord") {
                                cleared += 1;
                            }
                        }
                    }
                }
                let fresh_ids = regenerate_host_ids(&st_bg.host_ids_path);
                *st_bg.host_ids.write() = fresh_ids;
                {
                    let mut ps = st_bg.phase_state.write();
                    ps.reset_for_restart();
                    ps.set_direct(
                        "WAIT_CABLE",
                        "已重置手机信任记录，请保持 iPhone 解锁并等待弹出「信任此电脑」...",
                    );
                }
                st_bg.log(format!(
                    "[有线 USB] 已清除 {cleared} 条旧 Lockdown 配对记录并生成全新车机 HostID，请解锁 iPhone 重新点击「信任」并输入手机密码"
                ));
                st_bg.restart_supervisors();
            })
            .await;
        }
        "keyframe" => {
            st.sink.request_keyframe();
        }
        "night_mode" => {
            if let Some(d) = req.dark {
                st.night_mode.store(d, Ordering::Release);
                if let Some(lnk) = st.active_link.read().as_ref() {
                    let _ = lnk.night_mode(d);
                }
            }
        }
        other => dispatch_key_action(&st, other),
    }
    Json(serde_json::json!({"ok": true}))
}

async fn api_selftest_start(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let st_bg = st.clone();
    let res = tokio::task::spawn_blocking(move || {
        let _op = st_bg.supervisor_op_lock.lock();
        st_bg.lan_relay.stop();
        {
            let mut sup = st_bg.supervisors.lock();
            sup.stop_all();
            st_bg.has_wireless_bt.store(false, Ordering::Release);
        }
        let st_log = Arc::downgrade(&st_bg);
        let r = st_bg.selftest.start(
            st_bg.sink.clone(),
            st_bg.active_link.clone(),
            Arc::new(move |m| {
                if let Some(s) = st_log.upgrade() {
                    s.log(m);
                }
            }),
        );
        if r.is_ok() {
            st_bg
                .phase_state
                .write()
                .set_selftest("[自检模式] 正在运行真实 AirPlay ChaCha20 H.264 加密回路自检");
        }
        r
    })
    .await;
    match res {
        Ok(Ok(())) => (StatusCode::OK, Json(serde_json::json!({"ok": true}))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e.to_string()}))),
    }
}

async fn api_selftest_stop(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let st_bg = st.clone();
    let _ = tokio::task::spawn_blocking(move || {
        st_bg.restart_supervisors();
    })
    .await;
    Json(serde_json::json!({"ok": true}))
}

async fn api_bt_status(State(st): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let probe = tokio::task::spawn_blocking(probe_tesla_wireless)
        .await
        .unwrap_or_else(|_| probe_tesla_wireless());
    let devices = if probe.bluez_dbus_ready {
        st.bt.list_devices().await.unwrap_or_default()
    } else {
        Vec::new()
    };
    Json(serde_json::json!({
        "ok": true,
        "probe": probe,
        "devices": devices,
    }))
}

#[derive(Deserialize)]
struct BtEnableReq {
    #[serde(default)]
    uart_tty: Option<String>,
}

async fn api_bt_enable(State(st): State<Arc<AppState>>, Json(req): Json<BtEnableReq>) -> impl IntoResponse {
    let tty = req.uart_tty.or_else(|| {
        let u = st.prefs.read().uart_bt_tty.clone();
        if u.is_empty() { None } else { Some(u) }
    });
    let st_bg = st.clone();
    match tokio::task::spawn_blocking(move || {
        let msg = ensure_isolated_bluez(tty.as_deref())?;
        st_bg.log(format!("[无线蓝牙] {msg}"));
        st_bg.restart_supervisors();
        Ok::<String, String>(msg)
    })
    .await
    {
        Ok(Ok(msg)) => (StatusCode::OK, Json(serde_json::json!({"ok": true, "message": msg}))),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"ok": false, "error": e.to_string()}))),
    }
}

#[derive(Deserialize)]
struct BtNativeModeReq {
    enable: bool,
}

async fn api_bt_native_mode(
    State(st): State<Arc<AppState>>,
    Json(req): Json<BtNativeModeReq>,
) -> impl IntoResponse {
    let enable = req.enable;
    st.log(if enable {
        "[原车蓝牙] 正在切换至特斯拉内置 BlueZ 零外设无线模式（内存无损挂载）..."
    } else {
        "[原车蓝牙] 正在卸载内存挂载并恢复特斯拉原厂蓝牙栈..."
    });
    let st_bg = st.clone();
    match tokio::task::spawn_blocking(move || {
        if !enable {
            st_bg.stop_wireless_before_bt_teardown();
        }
        match set_native_bluez_mode(enable) {
            Ok(msg) => {
                {
                    let mut p = st_bg.prefs.write();
                    p.native_bluez_mode = enable;
                    p.save(&st_bg.prefs_path);
                }
                st_bg.log(format!("[原车蓝牙] {msg}"));
                st_bg.restart_supervisors();
                Ok((msg, probe_tesla_wireless()))
            }
            Err(e) => {
                st_bg.log(format!("[原车蓝牙 错误] {e}"));
                Err((e, probe_tesla_wireless()))
            }
        }
    })
    .await
    {
        Ok(Ok((msg, probe))) => (
            StatusCode::OK,
            Json(serde_json::json!({"ok": true, "message": msg, "probe": probe})),
        ),
        Ok(Err((e, probe))) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": e, "probe": probe})),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

#[derive(Deserialize)]
struct WifiSoftApReq {
    enable: bool,
}

#[derive(Deserialize)]
struct WifiChannelReq {
    mode: String,
    #[serde(default)]
    wifi_ssid: Option<String>,
    #[serde(default)]
    wifi_passphrase: Option<String>,
    #[serde(default)]
    clear_passphrase: Option<bool>,
}

async fn api_wifi_channel(
    State(st): State<Arc<AppState>>,
    Json(req): Json<WifiChannelReq>,
) -> impl IntoResponse {
    let channel = req.mode.trim().to_ascii_lowercase();
    if channel != "car_ap" && channel != "shared_wifi" {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "无效的无线网络通道（仅支持 car_ap 或 shared_wifi）"
            })),
        );
    }
    let st_bg = st.clone();
    match tokio::task::spawn_blocking(move || {
        let (want_ap, is_wired_only, ap_ssid, ap_pass) = {
            let mut p = st_bg.prefs.write();
            p.wireless_net_mode = channel.clone();
            p.net_mode_migrated_v117 = true;
            if let Some(ssid) = req.wifi_ssid {
                p.wifi_ssid = ssid.trim().to_owned();
            }
            if req.clear_passphrase == Some(true) {
                p.wifi_passphrase.clear();
            } else if let Some(pw) = req.wifi_passphrase {
                p.wifi_passphrase = pw;
            }
            let wired_only = p.mode == "wired";
            p.car_softap_enabled = !wired_only && channel == "car_ap";
            p.sanitize();
            p.save(&st_bg.prefs_path);
            (
                p.car_softap_enabled,
                wired_only,
                p.car_softap_ssid.clone(),
                p.car_softap_passphrase.clone(),
            )
        };

        let msg = if channel == "shared_wifi" {
            st_bg.car_ap.stop();
            let probe = probe_tesla_wireless();
            let ssid_note = probe
                .wlan_ssid
                .as_deref()
                .map(|s| format!("（当前车机 Wi-Fi「{s}」）"))
                .unwrap_or_else(|| "（请在车机右上角连接共享 Wi-Fi / 热点）".to_owned());
            st_bg.log(format!("[无线通道] 已切换为共享 Wi-Fi 模式{ssid_note}"));
            format!("已切换为共享 Wi-Fi 模式{ssid_note}")
        } else if is_wired_only {
            st_bg.log("[无线通道] 已设为车载 5GHz 专网（开启无线 CarPlay 后生效）");
            "已设为车载 5GHz 专网（开启无线 CarPlay 后生效）".to_owned()
        } else if want_ap && is_softap_supported() {
            match st_bg.car_ap.ensure_started(&ap_ssid, &ap_pass) {
                Ok(ap_st) => {
                    let m = format!(
                        "已切换为车载 {} 专网「{}」(Ch {} · {})，手机保持 5G 流量上网",
                        ap_st.band, ap_st.ssid, ap_st.channel, ap_st.ipv4
                    );
                    st_bg.log(format!("[无线通道] {m}"));
                    m
                }
                Err(e) => {
                    st_bg.log(format!("[无线通道] 车载专网拉起失败（已回退车机 Wi-Fi）: {e}"));
                    format!("车载专网拉起失败（已回退车机 Wi-Fi）：{e}")
                }
            }
        } else {
            st_bg.log("[无线通道] 当前车机无内置 Wi-Fi AP 射频 (ieee80211 phy)，已自动回退使用车机共享 Wi-Fi");
            "当前车机不支持内置虚拟热点，已自动回退使用车机共享 Wi-Fi".to_owned()
        };

        st_bg.refresh_wireless_or_all();
        write_heartbeat_and_statusbar(&st_bg);
        let probe = probe_tesla_wireless();
        let car_ap = st_bg.car_ap.status();
        (msg, car_ap, probe, channel)
    })
    .await
    {
        Ok((msg, car_ap, probe, channel)) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "ok": true,
                "wireless_net_mode": channel,
                "message": msg,
                "car_ap": car_ap,
                "wireless_probe": probe
            })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

async fn api_wifi_softap(
    State(st): State<Arc<AppState>>,
    Json(req): Json<WifiSoftApReq>,
) -> impl IntoResponse {
    let enable = req.enable;
    let st_bg = st.clone();
    if enable {
        match tokio::task::spawn_blocking(move || {
            let (ssid, passphrase) = {
                let mut p = st_bg.prefs.write();
                p.wireless_net_mode = "car_ap".to_owned();
                p.net_mode_migrated_v117 = true;
                p.car_softap_enabled = true;
                p.sanitize();
                p.save(&st_bg.prefs_path);
                (p.car_softap_ssid.clone(), p.car_softap_passphrase.clone())
            };
            st_bg.log(format!("[车载热点] 正在启动车机自建 5GHz 专属热点 ({ssid})..."));
            match st_bg.car_ap.ensure_started(&ssid, &passphrase) {
                Ok(ap_st) => {
                    let msg = format!(
                        "车机 {} 专属热点「{}」已开启 (Ch {} / {} MHz · {})，手机无需开热点并保持 5G 上网",
                        ap_st.band, ap_st.ssid, ap_st.channel, ap_st.frequency_mhz, ap_st.ipv4
                    );
                    st_bg.log(format!("[车载热点] {msg}"));
                    st_bg.restart_wireless_only();
                    Ok((msg, st_bg.car_ap.status()))
                }
                Err(e) => {
                    st_bg.log(format!("[车载热点 错误] {e}"));
                    Err((e, st_bg.car_ap.status()))
                }
            }
        })
        .await
        {
            Ok(Ok((msg, car_ap))) => (
                StatusCode::OK,
                Json(serde_json::json!({"ok": true, "message": msg, "car_ap": car_ap})),
            ),
            Ok(Err((e, car_ap))) => (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"ok": false, "error": e, "car_ap": car_ap})),
            ),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"ok": false, "error": e.to_string(), "car_ap": CarSoftApStatus::idle()})),
            ),
        }
    } else {
        let car_ap = tokio::task::spawn_blocking(move || {
            {
                let mut p = st_bg.prefs.write();
                p.wireless_net_mode = "shared_wifi".to_owned();
                p.net_mode_migrated_v117 = true;
                p.car_softap_enabled = false;
                p.sanitize();
                p.save(&st_bg.prefs_path);
            }
            st_bg.log("[车载热点] 正在关闭车机自建虚拟热点 (ve-cp0) 并切入共享 Wi-Fi 模式...");
            st_bg.car_ap.stop();
            st_bg.restart_wireless_only();
            let msg = "已关闭车机自建虚拟热点，无线通道已切回共享 Wi-Fi 模式";
            st_bg.log(format!("[车载热点] {msg}"));
            st_bg.car_ap.status()
        })
        .await
        .unwrap_or_else(|_| CarSoftApStatus::idle());
        let msg = "已关闭车机自建虚拟热点，无线通道已切回共享 Wi-Fi 模式";
        (
            StatusCode::OK,
            Json(serde_json::json!({"ok": true, "message": msg, "car_ap": car_ap})),
        )
    }
}

#[derive(Deserialize)]
struct WirelessToggleReq {
    enable: bool,
}

async fn api_wireless_toggle(
    State(st): State<Arc<AppState>>,
    Json(req): Json<WirelessToggleReq>,
) -> impl IntoResponse {
    if is_native_bt_switching()
        || st
            .wireless_toggling
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
    {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "ok": false,
                "error": "无线蓝牙通道正在切换中，请稍候约 6 秒后再试"
            })),
        );
    }
    let enable = req.enable;
    let st_bg = st.clone();
    match tokio::task::spawn_blocking(move || {
        let _toggle_guard = WirelessToggleGuard(st_bg.clone());
        let prev_prefs = st_bg.prefs.read().clone();
        if enable {
            let (use_car_ap, ssid, passphrase) = {
                let mut p = st_bg.prefs.write();
                let want_ap = p.wireless_net_mode != "shared_wifi";
                p.mode = "auto".to_owned();
                p.car_softap_enabled = want_ap;
                p.sanitize();
                p.save(&st_bg.prefs_path);
                (want_ap, p.car_softap_ssid.clone(), p.car_softap_passphrase.clone())
            };
            let probe_pre = probe_tesla_wireless();
            let has_any_bt = probe_pre.native_bluez_supported
                || probe_pre.bluez_dbus_ready
                || !probe_pre.usb_bt_dongles.is_empty();
            let mut ap_note = String::new();
            if use_car_ap {
                if !has_any_bt {
                    st_bg.car_ap.stop();
                } else if is_softap_supported() {
                    match st_bg.car_ap.ensure_started(&ssid, &passphrase) {
                        Ok(ap_st) => {
                            ap_note = format!("车载 {} 专网「{}」已开启", ap_st.band, ap_st.ssid);
                            st_bg.log(format!("[无线一体开关] {ap_note}"));
                        }
                        Err(e) => {
                            st_bg.log(format!("[无线一体开关] 车载热点拉起失败（已回退共享 Wi-Fi）: {e}"));
                        }
                    }
                } else {
                    let p_now = probe_tesla_wireless();
                    ap_note = match p_now.wlan_ssid.as_deref() {
                        Some(s) => format!("当前车机无虚拟热点射频，已回退共享 Wi-Fi「{s}」"),
                        None => "当前车机无虚拟热点射频，请切至共享 Wi-Fi 并连接手机热点".to_owned(),
                    };
                    st_bg.log(format!("[无线一体开关] {ap_note}"));
                }
            } else {
                st_bg.car_ap.stop();
                let p_now = probe_tesla_wireless();
                ap_note = match p_now.wlan_ssid.as_deref() {
                    Some(s) => format!("共享 Wi-Fi「{s}」"),
                    None => "共享 Wi-Fi（请确认车机已连接热点）".to_owned(),
                };
                st_bg.log(format!("[无线一体开关] 已启用{ap_note}无线通道"));
            }
            let probe = probe_tesla_wireless();
            if probe.native_bluez_supported && !probe.native_bluez_active {
                st_bg.log("[无线一体开关] 正在开启原车蓝牙零外设模式（内存无损挂载）...");
                match set_native_bluez_mode(true) {
                    Ok(msg) => {
                        {
                            let mut p = st_bg.prefs.write();
                            p.native_bluez_mode = true;
                            p.save(&st_bg.prefs_path);
                        }
                        st_bg.log(format!("[无线一体开关] {msg}"));
                    }
                    Err(e) => {
                        st_bg.log(format!("[无线一体开关 错误] 原车蓝牙切换失败，正在回滚热点与配置: {e}"));
                        st_bg.car_ap.stop();
                        {
                            let mut p = st_bg.prefs.write();
                            *p = prev_prefs;
                            p.save(&st_bg.prefs_path);
                        }
                        st_bg.refresh_wireless_or_all();
                        write_heartbeat_and_statusbar(&st_bg);
                        return (
                            StatusCode::BAD_REQUEST,
                            serde_json::json!({
                                "ok": false,
                                "error": format!("原车蓝牙零外设切换失败: {e}"),
                                "wireless_enabled": false
                            }),
                        );
                    }
                }
            } else if probe.native_bluez_active {
                let mut p = st_bg.prefs.write();
                p.native_bluez_mode = true;
                p.save(&st_bg.prefs_path);
            } else if !probe.usb_bt_dongles.is_empty() && !probe.bluez_dbus_ready && probe.vhci_available {
                let _ = ensure_isolated_bluez(None);
            }
            let post_probe = probe_tesla_wireless();
            if post_probe.bluez_dbus_ready {
                let _ = st_bg.bt.start_discoverable_window_sync(Duration::from_secs(180));
            }
            st_bg.refresh_wireless_or_all();
            write_heartbeat_and_statusbar(&st_bg);
            let msg = if !post_probe.bluez_dbus_ready && post_probe.usb_bt_dongles.is_empty() {
                let bt_hint = if post_probe.tesla_bt_type.eq_ignore_ascii_case("bcm") {
                    "Intel 车型原车博通 (bcm) 蓝牙不支持免外设接管，请插手套箱数据线有线使用，或插入免驱 CSR8510 USB 蓝牙适配器开启无线"
                } else {
                    "未检测到可用蓝牙 iAP2 适配器（请插手套箱有线或外接免驱 CSR8510 USB 蓝牙棒）"
                };
                if ap_note.is_empty() {
                    format!("已开启无线通道，但{bt_hint}")
                } else {
                    format!("{ap_note}；{bt_hint}")
                }
            } else if ap_note.is_empty() {
                "无线 CarPlay 自动连接已开启".to_owned()
            } else if use_car_ap {
                format!("无线 CarPlay 已开启（{ap_note}，手机保持 5G 上网）")
            } else {
                format!("无线 CarPlay 已开启（{ap_note}）")
            };
            (
                StatusCode::OK,
                serde_json::json!({
                    "ok": true,
                    "wireless_enabled": true,
                    "wireless_net_mode": if use_car_ap { "car_ap" } else { "shared_wifi" },
                    "message": msg
                }),
            )
        } else {
            {
                let mut p = st_bg.prefs.write();
                p.mode = "wired".to_owned();
                p.car_softap_enabled = false;
                p.native_bluez_mode = false;
                // Deliberately preserve `p.wireless_net_mode` so re-enabling remembers shared_wifi vs car_ap
                p.save(&st_bg.prefs_path);
            }
            st_bg.stop_wireless_before_bt_teardown();
            let mut bt_restore_err: Option<String> = None;
            if has_native_bluez_bind_mounts() {
                st_bg.log("[无线一体开关] 正在关闭无线 CarPlay 并恢复特斯拉原厂蓝牙栈...");
                match set_native_bluez_mode(false) {
                    Ok(msg) => st_bg.log(format!("[无线一体开关] {msg}")),
                    Err(e) => {
                        st_bg.log(format!("[无线一体开关 错误] 恢复原厂蓝牙失败: {e}"));
                        bt_restore_err = Some(e);
                    }
                }
            }
            st_bg.refresh_wireless_or_all();
            write_heartbeat_and_statusbar(&st_bg);
            if let Some(err) = bt_restore_err {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    serde_json::json!({
                        "ok": false,
                        "wireless_enabled": false,
                        "error": format!("无线已关闭，但恢复原厂蓝牙异常: {err}")
                    }),
                );
            }
            (
                StatusCode::OK,
                serde_json::json!({
                    "ok": true,
                    "wireless_enabled": false,
                    "message": "已关闭无线 CarPlay 并恢复原厂蓝牙（手套箱有线直连仍可用）"
                }),
            )
        }
    })
    .await
    {
        Ok((code, body)) => (code, Json(body)),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

async fn api_bt_scan(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    match st.bt.trigger_scan(12).await {
        Ok(()) => (StatusCode::OK, Json(serde_json::json!({"ok": true}))),
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}

#[derive(Deserialize)]
struct BtMacReq {
    address: String,
}

async fn api_bt_pair(State(st): State<Arc<AppState>>, Json(req): Json<BtMacReq>) -> impl IntoResponse {
    match st.bt.pair_device(&req.address).await {
        Ok(()) => {
            let st_bg = st.clone();
            let addr = normalize_bt_mac(&req.address).unwrap_or(req.address);
            let _ = tokio::task::spawn_blocking(move || {
                {
                    let mut p = st_bg.prefs.write();
                    p.iphone_bt_mac = addr.clone();
                    p.save(&st_bg.prefs_path);
                }
                st_bg.log(format!("[无线蓝牙] 已配对并绑定 iPhone {addr}"));
                st_bg.bt.notify_waiters();
            })
            .await;
            (StatusCode::OK, Json(serde_json::json!({"ok": true})))
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}

async fn api_bt_connect(State(st): State<Arc<AppState>>, Json(req): Json<BtMacReq>) -> impl IntoResponse {
    let mac = match normalize_bt_mac(&req.address) {
        Ok(m) => m,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    };
    let probe = tokio::task::spawn_blocking(probe_tesla_wireless)
        .await
        .unwrap_or_else(|_| probe_tesla_wireless());
    if !probe.bluez_dbus_ready {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "error": "当前处于原车蓝牙模式，请先开启「无线 CarPlay」后再连接该手机"
            })),
        );
    }
    match st.bt.connect_phone(&mac).await {
        Ok(norm) => {
            let st_bg = st.clone();
            let m_log = norm.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let mut need_refresh = false;
                {
                    let mut p = st_bg.prefs.write();
                    p.iphone_bt_mac = m_log.clone();
                    if p.mode == "wired" {
                        p.mode = "auto".to_owned();
                        need_refresh = true;
                    }
                    p.save(&st_bg.prefs_path);
                }
                st_bg.log(format!("[已配对手机] 已触发蓝牙连接 {m_log}，正在拉起无线 CarPlay..."));
                if need_refresh || !st_bg.has_wireless_bt.load(Ordering::Acquire) {
                    st_bg.refresh_wireless_or_all();
                } else {
                    st_bg.bt.notify_waiters();
                }
            })
            .await;
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "ok": true,
                    "address": norm,
                    "message": format!("已发起连接 {norm}，正在拉起无线 CarPlay...")
                })),
            )
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}

async fn api_bt_disconnect(State(st): State<Arc<AppState>>, Json(req): Json<BtMacReq>) -> impl IntoResponse {
    let mac = match normalize_bt_mac(&req.address) {
        Ok(m) => m,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    };
    match st.bt.disconnect_phone(&mac).await {
        Ok(norm) => {
            let st_bg = st.clone();
            let m_log = norm.clone();
            let _ = tokio::task::spawn_blocking(move || {
                st_bg.log(format!("[已配对手机] 已断开 {m_log}（45 秒内暂停自动回连）"));
                let transport = st_bg.phase_state.read().connected_transport().to_owned();
                if transport == "wireless" || transport == "wireless_lan" {
                    st_bg.restart_wireless_only();
                }
            })
            .await;
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "ok": true,
                    "address": norm,
                    "message": "已断开该手机连接（45 秒内暂停自动回连）"
                })),
            )
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}

async fn api_bt_forget(State(st): State<Arc<AppState>>, Json(req): Json<BtMacReq>) -> impl IntoResponse {
    let mac = match normalize_bt_mac(&req.address) {
        Ok(m) => m,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    };
    match st.bt.forget_phone(&mac).await {
        Ok(norm) => {
            let st_bg = st.clone();
            let m_log = norm.clone();
            let _ = tokio::task::spawn_blocking(move || {
                {
                    let mut p = st_bg.prefs.write();
                    if p.iphone_bt_mac.eq_ignore_ascii_case(&m_log) {
                        p.iphone_bt_mac.clear();
                        p.save(&st_bg.prefs_path);
                    }
                }
                let was_last = {
                    let mut last = st_bg.last_iphone.lock();
                    if last.as_deref().is_some_and(|m| m.eq_ignore_ascii_case(&m_log)) {
                        *last = None;
                        true
                    } else {
                        false
                    }
                };
                st_bg.log(format!("[已配对手机] 已忽略并移除蓝牙配对记录 {m_log}"));
                let transport = st_bg.phase_state.read().connected_transport().to_owned();
                if was_last && (transport == "wireless" || transport == "wireless_lan") {
                    st_bg.restart_wireless_only();
                }
            })
            .await;
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "ok": true,
                    "address": norm,
                    "message": "已忽略该手机的蓝牙配对记录"
                })),
            )
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}

#[derive(Deserialize, Default)]
struct BtDiscoverReq {
    #[serde(default)]
    duration_secs: Option<u64>,
}

async fn api_bt_discover(
    State(st): State<Arc<AppState>>,
    req: Option<Json<BtDiscoverReq>>,
) -> impl IntoResponse {
    let secs = req
        .and_then(|j| j.0.duration_secs)
        .unwrap_or(180)
        .clamp(30, 300);
    let st_bg = st.clone();
    match tokio::task::spawn_blocking(move || {
        st_bg
            .bt
            .start_discoverable_window_sync(Duration::from_secs(secs))?;
        let probe = probe_tesla_wireless();
        let alias = probe
            .adapter_alias
            .clone()
            .unwrap_or_else(|| "Tesla".to_owned());
        st_bg.log(format!(
            "[无线蓝牙] 已开启 CarPlay 广播与可发现模式（{secs} 秒，设备名「{alias}」）"
        ));
        Ok::<String, String>(alias)
    })
    .await
    {
        Ok(Ok(alias)) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "ok": true,
                "alias": alias,
                "duration_secs": secs,
                "message": format!("已开启可发现与 CarPlay 广播（{secs} 秒），请在 iPhone「设置 → 通用 → CarPlay 车载 → 其他汽车」点击「{alias}」配对")
            })),
        ),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

#[derive(Deserialize)]
struct BtPairConfirmReq {
    #[serde(default)]
    id: Option<u64>,
    accept: bool,
}

async fn api_bt_pair_confirm(
    State(st): State<Arc<AppState>>,
    Json(req): Json<BtPairConfirmReq>,
) -> impl IntoResponse {
    match st.bt.confirm_pending_pairing(req.id, req.accept) {
        Ok(msg) => {
            st.log(format!("[无线蓝牙配对] {msg}"));
            (StatusCode::OK, Json(serde_json::json!({"ok": true, "message": msg})))
        }
        Err(e) => (StatusCode::BAD_REQUEST, Json(serde_json::json!({"ok": false, "error": e}))),
    }
}

async fn api_bt_restore_oem(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    if is_native_bt_switching()
        || st
            .wireless_toggling
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
    {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "ok": false,
                "error": "蓝牙与无线通道正在切换中，请稍候约 6 秒后再试"
            })),
        );
    }
    let st_bg = st.clone();
    match tokio::task::spawn_blocking(move || {
        let _toggle_guard = WirelessToggleGuard(st_bg.clone());
        {
            let mut p = st_bg.prefs.write();
            p.mode = "wired".to_owned();
            p.car_softap_enabled = false;
            p.native_bluez_mode = false;
            // Preserve `wireless_net_mode` & `known_phones.json` for seamless future re-enable
            p.save(&st_bg.prefs_path);
        }
        st_bg.stop_wireless_before_bt_teardown();
        let mut bt_err: Option<String> = None;
        if has_native_bluez_bind_mounts() {
            st_bg.log("[恢复原车蓝牙] 正在卸载内存覆写并还原特斯拉原厂蓝牙与无线状态...");
            match set_native_bluez_mode(false) {
                Ok(msg) => st_bg.log(format!("[恢复原车蓝牙] {msg}")),
                Err(e) => {
                    st_bg.log(format!("[恢复原车蓝牙 错误] {e}"));
                    bt_err = Some(e);
                }
            }
        } else {
            st_bg.log("[恢复原车蓝牙] 已关闭无线 CarPlay、车载热点与可发现广播（原厂蓝牙保持运行）");
        }
        st_bg.refresh_wireless_or_all();
        write_heartbeat_and_statusbar(&st_bg);
        bt_err
    })
    .await
    {
        Ok(None) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "ok": true,
                "wireless_enabled": false,
                "message": "已恢复特斯拉原车蓝牙与原厂无线状态，原车旧设备将自动回连（手套箱有线 CarPlay 仍可用）"
            })),
        ),
        Ok(Some(err)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "ok": false,
                "wireless_enabled": false,
                "error": format!("已关闭无线 CarPlay，但恢复原厂蓝牙异常: {err}")
            })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"ok": false, "error": e.to_string()})),
        ),
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(st): State<Arc<AppState>>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, st))
}

#[derive(Deserialize)]
struct WsTouchContact {
    slot: i32,
    state: String,
    x: f64,
    y: f64,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsClientMsg {
    Touch { contacts: Vec<WsTouchContact> },
    NightMode { dark: bool },
    Key { action: String },
    RequestKeyframe,
    Viewport {
        #[allow(dead_code)]
        width: u32,
        #[allow(dead_code)]
        height: u32,
        fps: Option<u32>,
        width_mm: Option<u32>,
        #[serde(default)]
        #[allow(dead_code)]
        renegotiate: Option<bool>,
    },
}

fn dispatch_key_action(st: &AppState, action: &str) {
    let Some(lnk) = st.active_link.read().clone() else { return };
    let ctrl = lnk.control();
    match action {
        "home" => ctrl.knob(KnobInput { home: true, ..Default::default() }, true),
        "back" => ctrl.knob(KnobInput { back: true, ..Default::default() }, true),
        "select" | "knob_select" => ctrl.knob(KnobInput { select: true, ..Default::default() }, true),
        "knob_left" => ctrl.knob(KnobInput { wheel: -1, ..Default::default() }, true),
        "knob_right" => ctrl.knob(KnobInput { wheel: 1, ..Default::default() }, true),
        "siri" => ctrl.voice_assistant(),
        "play" | "pause" | "play_pause" => ctrl.media(MediaKey::PlayPause),
        "next" | "seek_forward" => ctrl.media(MediaKey::Next),
        "prev" | "seek_backward" => ctrl.media(MediaKey::Previous),
        _ => {}
    }
}

async fn handle_ws(socket: WebSocket, st: Arc<AppState>) {
    let (mut sender, mut receiver) = socket.split();
    let mut v_rx = st.sink.subscribe();
    let mut a_rx = st.sink.subscribe_audio();

    // Immediately send current codec config + current duck state + cached IDR frame (if stream active)
    // and ask iPhone for a fresh IDR.
    let _ = sender.send(Message::Binary(st.sink.codec_packet())).await;
    let _ = sender.send(Message::Binary(st.sink.current_duck_packet())).await;
    let mut need_keyframe = true;
    if st.sink.is_stream_active()
        && let Some(idr) = st.sink.cached_idr_packet()
    {
        if sender.send(Message::Binary(idr)).await.is_ok() {
            need_keyframe = false;
        }
    }
    if st.sink.is_stream_active() {
        st.sink.request_keyframe();
    }

    let sink_tx = st.sink.clone();
    let send_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                res = a_rx.recv() => {
                    match res {
                        Ok(pkt) => {
                            if sender.send(Message::Binary(pkt)).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            if sender
                                .send(Message::Binary(sink_tx.current_duck_packet()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        Err(_) => break,
                    }
                }
                res = v_rx.recv() => {
                    match res {
                        Ok(pkt) => {
                            let tag = pkt.first().copied().unwrap_or(0);
                            if tag == WS_TAG_CODEC_CONFIG {
                                need_keyframe = true;
                                if sender.send(Message::Binary(pkt)).await.is_err() {
                                    break;
                                }
                            } else if tag == WS_TAG_VIDEO_FRAME {
                                let is_idr = pkt.get(1).copied().unwrap_or(0) & 0x01 != 0;
                                if need_keyframe && !is_idr {
                                    continue;
                                }
                                if is_idr {
                                    need_keyframe = false;
                                }
                                if sender.send(Message::Binary(pkt)).await.is_err() {
                                    break;
                                }
                            } else if sender.send(Message::Binary(pkt)).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            need_keyframe = true;
                            if sender.send(Message::Binary(sink_tx.codec_packet())).await.is_err() {
                                break;
                            }
                            sink_tx.request_keyframe();
                            continue;
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    });

    // Chromium may disconnect before sending pointerup; release held touch points only on the same link.
    let mut held: Option<(std::sync::Weak<dyn PhoneLink>, Vec<TouchPoint>)> = None;
    while let Some(Ok(msg)) = receiver.next().await {
        if let Message::Text(txt) = msg {
            if st.lan_relay.status().active {
                st.lan_relay.send_control_json(txt.to_string());
                continue;
            }
            if let Ok(parsed) = serde_json::from_str::<WsClientMsg>(&txt) {
                match parsed {
                    WsClientMsg::Touch { contacts } => {
                        if let Some(lnk) = st.active_link.read().clone() {
                            let pts: Vec<TouchPoint> = contacts
                                .into_iter()
                                .map(|c| TouchPoint {
                                    id: c.slot,
                                    x: c.x.clamp(0.0, 1.0),
                                    y: c.y.clamp(0.0, 1.0),
                                    down: c.state != "up",
                                })
                                .collect();
                            if !pts.is_empty() {
                                lnk.control().touch(&pts);
                                held = pts.iter().any(|p| p.down).then(|| (Arc::downgrade(&lnk), pts));
                            }
                        }
                    }
                    WsClientMsg::NightMode { dark } => {
                        st.night_mode.store(dark, Ordering::Release);
                        if let Some(lnk) = st.active_link.read().clone() {
                            let _ = lnk.night_mode(dark);
                        }
                    }
                    WsClientMsg::Key { action } => dispatch_key_action(&st, &action),
                    WsClientMsg::RequestKeyframe => st.sink.request_keyframe(),
                    WsClientMsg::Viewport {
                        fps,
                        width_mm,
                        ..
                    } => {
                        if fps.is_some() || width_mm.is_some() {
                            let mut p = st.prefs.write();
                            let mut changed = false;
                            if let Some(f) = fps {
                                if f != p.fps {
                                    p.fps = f;
                                    changed = true;
                                }
                            }
                            if let Some(m) = width_mm {
                                if m != p.width_mm {
                                    p.width_mm = m;
                                    changed = true;
                                }
                            }
                            if changed {
                                p.save(&st.prefs_path);
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some((owner, mut pts)) = held {
        if let Some(link) = owner.upgrade() {
            let same = st
                .active_link
                .read()
                .as_ref()
                .is_some_and(|active| Arc::ptr_eq(&link, active));
            if same {
                pts.retain(|p| p.down);
                for point in &mut pts {
                    point.down = false;
                }
                if !pts.is_empty() {
                    link.control().touch(&pts);
                }
            }
        }
    }
    send_task.abort();
}

// Custom tower/hyper connector adapter feeding multi-netns accepted streams into axum Router
async fn serve_multi_netns(app: Router, mut rx: mpsc::Receiver<(tokio::net::TcpStream, SocketAddr)>) {
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto::Builder;
    use tower::Service as _;

    while let Some((stream, _peer)) = rx.recv().await {
        let tower_service = app.clone();
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let hyper_svc = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                let mut svc = tower_service.clone();
                async move { svc.call(req).await }
            });
            let _ = Builder::new(TokioExecutor::new())
                .serve_connection_with_upgrades(io, hyper_svc)
                .await;
        });
    }
}

fn clock_ms(clock_id: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(clock_id, &mut ts) } == 0 && ts.tv_sec >= 0 {
        (ts.tv_sec as u64)
            .saturating_mul(1_000)
            .saturating_add((ts.tv_nsec as u64) / 1_000_000)
    } else {
        0
    }
}

fn read_marker_sig(path: &Path) -> Option<(u128, String)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let content = fs::read_to_string(path).unwrap_or_default();
    Some((mtime, content.trim().to_owned()))
}

pub(crate) struct S3ResumeDetector {
    s3_marker_path: PathBuf,
    bt_woke_path: PathBuf,
    last_s3_sig: Option<(u128, String)>,
    last_bt_woke_sig: Option<(u128, String)>,
    last_suspend_gap_ms: u64,
    last_triggered_at: Option<Instant>,
    debounce_window: Duration,
}

impl S3ResumeDetector {
    pub(crate) fn new(s3_marker_path: PathBuf, bt_woke_path: PathBuf, initial_gap_ms: u64) -> Self {
        let last_s3_sig = read_marker_sig(&s3_marker_path);
        let last_bt_woke_sig = read_marker_sig(&bt_woke_path);
        Self {
            s3_marker_path,
            bt_woke_path,
            last_s3_sig,
            last_bt_woke_sig,
            last_suspend_gap_ms: initial_gap_ms,
            last_triggered_at: None,
            debounce_window: Duration::from_secs(25),
        }
    }

    pub(crate) fn new_system() -> Self {
        let gap = clock_ms(libc::CLOCK_BOOTTIME).saturating_sub(clock_ms(libc::CLOCK_MONOTONIC));
        Self::new(
            PathBuf::from(format!("{SVC_RUN_DIR}/s3_resume")),
            PathBuf::from(format!("{SVC_RUN_DIR}/bt_woke")),
            gap,
        )
    }

    /// Snapshots current marker files & clock gap after recovery finishes so follow-up waves
    /// (`bt_woke` written by `cli_bt_post_wake`, PlaidBox `fast`/`net`/`modem` waves) do not re-trigger teardown.
    pub(crate) fn acknowledge_after_recovery(&mut self) {
        self.last_s3_sig = read_marker_sig(&self.s3_marker_path);
        self.last_bt_woke_sig = read_marker_sig(&self.bt_woke_path);
        self.last_suspend_gap_ms =
            clock_ms(libc::CLOCK_BOOTTIME).saturating_sub(clock_ms(libc::CLOCK_MONOTONIC));
        self.last_triggered_at = Some(Instant::now());
    }

    pub(crate) fn poll_with_gap_at(&mut self, cur_gap_ms: u64, now: Instant) -> Option<String> {
        let mut reasons = Vec::new();
        if cur_gap_ms.saturating_sub(self.last_suspend_gap_ms) >= 2_000 {
            let jumped_secs = cur_gap_ms.saturating_sub(self.last_suspend_gap_ms) / 1_000;
            reasons.push(format!("内核 S3 休眠时钟跳变 +{jumped_secs}s"));
        }
        self.last_suspend_gap_ms = cur_gap_ms;

        let cur_s3 = read_marker_sig(&self.s3_marker_path);
        if cur_s3.is_some() && cur_s3 != self.last_s3_sig {
            self.last_s3_sig = cur_s3;
            reasons.push("PlaidBox s3_resume 信号".to_owned());
        }

        let cur_woke = read_marker_sig(&self.bt_woke_path);
        if cur_woke.is_some() && cur_woke != self.last_bt_woke_sig {
            self.last_bt_woke_sig = cur_woke;
            reasons.push("bt-power wake 钩子信号".to_owned());
        }

        if reasons.is_empty() {
            return None;
        }
        // Coalesce multi-wave post-wake signals (CLOCK_BOOTTIME + fast/net/modem s3_resume + bt_woke)
        // within a 25s window into a single non-disruptive recovery.
        if let Some(prev) = self.last_triggered_at {
            if now.saturating_duration_since(prev) < self.debounce_window {
                return None;
            }
        }
        self.last_triggered_at = Some(now);
        Some(reasons.join(" + "))
    }

    pub(crate) fn poll(&mut self) -> Option<String> {
        let cur_gap_ms = clock_ms(libc::CLOCK_BOOTTIME).saturating_sub(clock_ms(libc::CLOCK_MONOTONIC));
        self.poll_with_gap_at(cur_gap_ms, Instant::now())
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{VERSION}");
        return;
    }
    if let Some(pos) = args.iter().position(|a| a == "--bt-pre-off") {
        let reason = args.get(pos + 1).map(String::as_str).unwrap_or("off");
        std::process::exit(cli_bt_pre_off(reason));
    }
    if args.iter().any(|a| a == "--bt-post-wake") {
        std::process::exit(cli_bt_post_wake());
    }
    if args.iter().any(|a| a == "--bt-rollback") {
        std::process::exit(cli_bt_rollback());
    }
    if args.iter().any(|a| a == "--self-test") {
        match run_cli_selftest() {
            Ok(msg) => {
                println!("{msg}");
                std::process::exit(0);
            }
            Err(err) => {
                eprintln!("CARPLAY_SELFTEST_FAIL: {err}");
                std::process::exit(1);
            }
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    rt.block_on(async_main());
}

async fn async_main() {
    let data_dir = PathBuf::from(std::env::var("CARPLAY_DATA_DIR").unwrap_or_else(|_| DATA_DIR.to_owned()));
    let _ = fs::create_dir_all(&data_dir);
    let prefs_path = data_dir.join("prefs.json");
    let prefs = CarPlayPrefs::load(&prefs_path);
    let mfi = MfiStore::new(data_dir.join("offline-mfi"));
    let startup_mfi = mfi.status();
    if startup_mfi.ready {
        tracing::info!(
            "[carplay-d] MFi ready: source={} key_type={} cert_bytes={} sha256={}",
            startup_mfi.source,
            startup_mfi.key_type,
            startup_mfi.cert_bytes,
            startup_mfi.cert_sha256
        );
    }

    let identity = load_or_create_airplay_identity(&data_dir.join("airplay_identity.json"));
    let host_ids_path = data_dir.join("lockdown_host_ids.json");
    let host_ids = RwLock::new(load_or_create_host_ids(&host_ids_path));
    let pairings = load_or_create_pairing_store(data_dir.join("airplay_pairings.json"));
    let netns_status = Arc::new(RwLock::new(NetnsStatus::default()));
    let bt = TeslaBluezBluetooth::new(
        tokio::runtime::Handle::current(),
        data_dir.join("known_phones.json"),
    );
    let logs_buf = Arc::new(Mutex::new(VecDeque::with_capacity(80)));
    let car_ap_logs = logs_buf.clone();
    let car_ap = CarSoftApManager::new(
        tokio::runtime::Handle::current(),
        Arc::new(move |msg: String| {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() % 86400)
                .unwrap_or(0);
            let hh = ts / 3600;
            let mm = (ts % 3600) / 60;
            let ss = ts % 60;
            let line = format!("[{hh:02}:{mm:02}:{ss:02}] {msg}");
            tracing::info!("{line}");
            let mut q = car_ap_logs.lock();
            if q.len() >= 80 {
                q.pop_front();
            }
            q.push_back(line);
        }),
    );

    let state = Arc::new(AppState {
        data_dir,
        prefs_path,
        prefs: RwLock::new(prefs),
        mfi: mfi.clone(),
        sink: WebCodecsMediaSink::new(),
        active_link: Arc::new(RwLock::new(None)),
        phase_state: RwLock::new(PhaseArbiter::new("BOOTING", "PlaidBox CarPlay 引擎初始化中...")),
        logs: logs_buf,
        netns_status: netns_status.clone(),
        bt,
        car_ap,
        lan_relay: UpstreamRelay::new(),
        selftest: LiveSelfTest::new(),
        supervisor_op_lock: Mutex::new(()),
        supervisors: Mutex::new(RunningSupervisors::empty()),
        has_wireless_bt: AtomicBool::new(false),
        identity,
        pairings,
        host_ids_path,
        host_ids,
        last_iphone: Arc::new(Mutex::new(None)),
        last_wlan_ip: Mutex::new(None),
        night_mode: AtomicBool::new(true),
        wireless_toggling: AtomicBool::new(false),
        rt_handle: tokio::runtime::Handle::current(),
        hfp_op_lock: Mutex::new(()),
        hfp_generation: AtomicU64::new(1),
        hfp_released_profiles: Mutex::new(Vec::new()),
        wired_tracker: Mutex::new(WiredHandshakeTracker::new()),
        window_mgr: WindowManager::new(),
    });

    // Spawn sleep-aware QtCar CenterDisplay voice/window fullscreen recovery watcher (#23)
    {
        let st_win_active = Arc::downgrade(&state);
        let st_win_log = Arc::downgrade(&state);
        state.window_mgr.spawn_watcher(
            tokio::runtime::Handle::current(),
            Arc::new(move || {
                st_win_active.upgrade().is_some_and(|s| {
                    s.sink.is_stream_active() || s.phase_state.read().connected_transport() != "none"
                })
            }),
            Arc::new(move |msg| {
                if let Some(s) = st_win_log.upgrade() {
                    s.log(msg);
                }
            }),
        );
    }

    // Hot-reload supervisors whenever MFi certificates are imported/updated
    let st_weak = Arc::downgrade(&state);
    mfi.set_on_reload(Arc::new(move || {
        if let Some(st) = st_weak.upgrade() {
            st.restart_supervisors();
        }
    }));

    state.log(format!(
        "PlaidBox carplay-d v{VERSION} 启动 (pid={} port=:{CARPLAY_PORT})",
        std::process::id()
    ));
    // Write initial heartbeat/statusbar and bind :49530 IMMEDIATELY before any slow BT/USB/SoftAP
    // bring-up so newly installed or freshly booted WebApp clients connect in <50ms without ECONNREFUSED.
    write_heartbeat_and_statusbar(&state);

    let app = Router::new()
        .route("/ws", get(ws_handler))
        .route("/api/status", get(api_status))
        .route("/api/diag", get(api_diag))
        .route("/api/usb/recover", post(api_usb_recover))
        .route("/api/mfi/status", get(api_mfi_status))
        .route("/api/mfi/scan-usb", post(api_mfi_scan_usb))
        .route("/api/mfi/upload", post(api_mfi_upload))
        .route("/api/mfi/fs-list", get(api_mfi_fs_list))
        .route("/api/mfi/import-paths", post(api_mfi_import_paths))
        .route("/api/mfi/use-hardware", post(api_mfi_use_hardware))
        .route("/api/mfi/qr-portal", post(api_mfi_qr_portal))
        .route("/api/prefs", post(api_prefs_update))
        .route("/api/control", post(api_control))
        .route("/api/selftest/start", post(api_selftest_start))
        .route("/api/selftest/stop", post(api_selftest_stop))
        .route("/api/bt/status", get(api_bt_status))
        .route("/api/bt/enable", post(api_bt_enable))
        .route("/api/bt/native-mode", post(api_bt_native_mode))
        .route("/api/wifi/channel", post(api_wifi_channel))
        .route("/api/wifi/softap", post(api_wifi_softap))
        .route("/api/wireless/toggle", post(api_wireless_toggle))
        .route("/api/bt/scan", post(api_bt_scan))
        .route("/api/bt/pair", post(api_bt_pair))
        .route("/api/bt/connect", post(api_bt_connect))
        .route("/api/bt/disconnect", post(api_bt_disconnect))
        .route("/api/bt/forget", post(api_bt_forget))
        .route("/api/bt/discover", post(api_bt_discover))
        .route("/api/bt/pair-confirm", post(api_bt_pair_confirm))
        .route("/api/bt/restore-oem", post(api_bt_restore_oem))
        .route("/api/window/fullscreen", post(api_window_fullscreen))
        .layer(axum::middleware::from_fn(cors_middleware))
        .with_state(state.clone());

    let (tx, rx) = mpsc::channel(256);
    if let Err(e) = spawn_multi_netns_acceptor(CARPLAY_PORT, tx, netns_status) {
        eprintln!("[carplay-d] FATAL bind 127.0.0.1:{CARPLAY_PORT}: {e}");
        std::process::exit(1);
    }

    // Ensure glovebox USB port is powered on at startup (non-blocking)
    std::thread::spawn(|| {
        if Path::new("/var/etc/usb_power_disabled").exists() {
            let _ = fs::remove_file("/var/etc/usb_power_disabled");
        }
        if Path::new("/usr/bin/usb-power").exists() {
            let _ = run_usb_power_bounded("on", Duration::from_secs(2));
            let _ = run_usb_power_bounded("boost", Duration::from_secs(2));
        }
    });

    // Boot bring-up + heartbeat, statusbar capsule, S3 resume self-healing & dynamic watcher loop
    // (runs asynchronously AFTER :49530 is bound so UI/helper.sh never block on boot BT/USB bring-up)
    let st_hb = state.clone();
    tokio::spawn(async move {
        // Auto-scan USB drives at startup if neither onboard hardware MFi nor offline files are ready
        if !st_hb.mfi.status().ready {
            let st_mfi = st_hb.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Ok((src, mfi_st)) = st_mfi.mfi.scan_usb_and_import() {
                    st_mfi.log(format!(
                        "[MFi] 启动自动从 U 盘 ({src}) 导入并验签证书 ({})",
                        mfi_st.key_type
                    ));
                }
            })
            .await;
        }

        // Restore user's native BlueZ zero-dongle mode after reboot if persisted in prefs.json;
        // only recover a parked OEM Synergy store when staying in OEM mode (or if bluez-* activation fails/is unsupported),
        // avoiding a redundant `btd` stop/start bounce on every reboot when native BlueZ is enabled.
        if st_hb.prefs.read().native_bluez_mode {
            let _boot_bt_guard = st_hb
                .wireless_toggling
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .ok()
                .map(|_| WirelessToggleGuard(st_hb.clone()));
            let probe_boot = tokio::task::spawn_blocking(probe_tesla_wireless).await.ok();
            let mut need_oem_synergy_recovery = false;
            if probe_boot.as_ref().is_some_and(|p| {
                p.native_bluez_supported
                    && (!p.native_bluez_active || !p.bluez_dbus_ready || !p.bluez_adapter_powered)
            }) {
                st_hb.log("[原车蓝牙] 检测到已开启「原车蓝牙零外设无线模式」，启动时自动恢复内置 BlueZ...");
                match tokio::task::spawn_blocking(|| set_native_bluez_mode(true)).await {
                    Ok(Ok(msg)) => st_hb.log(format!("[原车蓝牙] {msg}")),
                    Ok(Err(e)) => {
                        st_hb.log(format!("[原车蓝牙] 自动恢复失败: {e}"));
                        need_oem_synergy_recovery = true;
                    }
                    Err(e) => {
                        st_hb.log(format!("[原车蓝牙] 自动恢复异常: {e}"));
                        need_oem_synergy_recovery = true;
                    }
                }
            } else if probe_boot.as_ref().is_some_and(|p| p.native_bluez_active) {
                // Ensure v1.0.17 bt-power-mcu / bt-power-tcu S3 hooks are staged even when upgrading live
                let _ = tokio::task::spawn_blocking(|| set_native_bluez_mode(true)).await;
            } else if probe_boot.as_ref().is_none_or(|p| !p.native_bluez_supported) {
                need_oem_synergy_recovery = true;
            }
            if need_oem_synergy_recovery {
                let _ = tokio::task::spawn_blocking(crate::bt_tesla::recover_parked_synergy_store_if_oem).await;
            }
        } else {
            // Vehicle is in OEM Synergy mode: if a prior bluez-* run left Synergy pairings parked, restore cleanly.
            let _ = tokio::task::spawn_blocking(crate::bt_tesla::recover_parked_synergy_store_if_oem).await;
        }
        let st_boot = st_hb.clone();
        let _ = tokio::task::spawn_blocking(move || {
            st_boot.restart_supervisors();
            write_heartbeat_and_statusbar(&st_boot);
        })
        .await;

        let mut last_native_bt_retry: Option<Instant> = None;
        let mut last_car_ap_retry: Option<Instant> = None;
        let mut s3_detector = S3ResumeDetector::new_system();
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let st_tick = st_hb.clone();
            let apple_usb_present = tokio::task::spawn_blocking(move || {
                write_heartbeat_and_statusbar(&st_tick);
                has_apple_usb_in_sysfs()
            })
            .await
            .unwrap_or(false);

            // Auto-expire stale wired bring-up if USB was silently unplugged beyond grace window
            st_hb.phase_state.write().expire_stale_wired_bringup(apple_usb_present);

            if is_s3_suspend_in_progress() {
                continue;
            }

            if let Some(s3_reason) = s3_detector.poll() {
                st_hb.log(format!(
                    "[S3 唤醒恢复] 检测到车机休眠唤醒 ({s3_reason})，正在自检并恢复蓝牙、热点与 USB 通道..."
                ));
                last_native_bt_retry = None;
                last_car_ap_retry = None;
                let st_rec = st_hb.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if Path::new("/var/etc/usb_power_disabled").exists() {
                        let _ = fs::remove_file("/var/etc/usb_power_disabled");
                    }
                    if Path::new("/usr/bin/usb-power").exists() {
                        let _ = run_usb_power_bounded("on", Duration::from_secs(2));
                        let _ = run_usb_power_bounded("boost", Duration::from_secs(2));
                    }
                    // Wait for Tesla's `40-bluetooth resume` -> `bt-power wake` to finish first
                    wait_bt_power_unlocked(Duration::from_secs(20));

                    // Never tear down an already-reconnected CarPlay session
                    if st_rec.phase_state.read().connected_transport() != "none" {
                        st_rec.log("[S3 唤醒恢复] 检测到 CarPlay 会话已在线，跳过破坏性重建");
                        return;
                    }

                    let p_snap = st_rec.prefs.read().clone();
                    if p_snap.native_bluez_mode {
                        match heal_native_bluez_after_s3() {
                            Ok(msg) => {
                                st_rec.log(format!("[S3 唤醒恢复] {msg}"));
                                let want_pair = st_rec.bt.is_pairing_window_open();
                                let _ = st_rec.bt.sync_registrar_sync(want_pair, false);
                            }
                            Err(e) => st_rec.log(format!("[S3 唤醒恢复 警告] 原车蓝牙自愈失败: {e}")),
                        }
                    }
                    if st_rec.phase_state.read().connected_transport() == "none" {
                        let probe_s3 = probe_tesla_wireless();
                        if should_run_car_softap(&p_snap, &probe_s3) {
                            st_rec.car_ap.stop();
                            match st_rec
                                .car_ap
                                .ensure_started(&p_snap.car_softap_ssid, &p_snap.car_softap_passphrase)
                            {
                                Ok(ap_st) => st_rec.log(format!(
                                    "[S3 唤醒恢复] 已重建车载 {} 专网「{}」(Ch {} · {})",
                                    ap_st.band, ap_st.ssid, ap_st.channel, ap_st.ipv4
                                )),
                                Err(e) => st_rec.log(format!("[S3 唤醒恢复 警告] 车载专网重建失败: {e}")),
                            }
                        }
                        st_rec.refresh_wireless_or_all();
                    }
                    write_heartbeat_and_statusbar(&st_rec);
                })
                .await;
                s3_detector.acknowledge_after_recovery();
                continue;
            }

            let p_snap = st_hb.prefs.read().clone();
            let (cur_transport, suppress_wireless) = {
                let ps = st_hb.phase_state.read();
                (
                    ps.connected_transport().to_owned(),
                    ps.should_suppress_wireless_watcher(apple_usb_present),
                )
            };
            if is_native_bt_switching()
                || st_hb.wireless_toggling.load(Ordering::Acquire)
                || suppress_wireless
                || (cur_transport == "none" && is_vehicle_display_sleeping())
            {
                continue;
            }
            if (cur_transport == "wireless" || cur_transport == "wireless_lan")
                && !st_hb.bt.is_manual_discover_active()
            {
                let st_stream = st_hb.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let probe = probe_tesla_wireless();
                    if probe.bluez_dbus_ready {
                        let _ = st_stream.bt.sync_registrar_sync(false, false);
                        if probe.bluez_discoverable {
                            let _ = set_bluez_discoverable_sync(false);
                        }
                    }
                })
                .await;
                continue;
            }
            if (p_snap.mode == "auto" || p_snap.mode == "wireless")
                && st_hb.mfi.status().ready
                && !st_hb.selftest.is_running()
                && cur_transport == "none"
            {
                let st_probe = st_hb.clone();
                let Ok((probe_now, car_ap_active, cur_wlan_ip)) = tokio::task::spawn_blocking(move || {
                    let probe = probe_tesla_wireless();
                    if probe.bluez_dbus_ready {
                        let want_pair = st_probe.bt.is_pairing_window_open();
                        let _ = st_probe.bt.sync_registrar_sync(want_pair, false);
                        if want_pair && !probe.bluez_discoverable {
                            let _ = set_bluez_discoverable_sync(true);
                        } else if !want_pair && probe.bluez_discoverable {
                            let _ = set_bluez_discoverable_sync(false);
                        }
                    }
                    let ap_active = st_probe.car_ap.status().active;
                    let (_, wlan_ip) = bt_tesla::detect_wlan_interface();
                    (probe, ap_active, wlan_ip)
                })
                .await
                else {
                    continue;
                };

                if should_run_car_softap(&p_snap, &probe_now) && !car_ap_active {
                    let due = last_car_ap_retry
                        .map(|t| t.elapsed() >= Duration::from_secs(8))
                        .unwrap_or(true);
                    if due {
                        last_car_ap_retry = Some(Instant::now());
                        let st_bg = st_hb.clone();
                        let ap_ssid = p_snap.car_softap_ssid.clone();
                        let ap_pass = p_snap.car_softap_passphrase.clone();
                        match tokio::task::spawn_blocking(move || {
                            let ap_st = st_bg.car_ap.ensure_started(&ap_ssid, &ap_pass)?;
                            st_bg.log(format!(
                                "[车载热点] 已自动恢复车机 {} 专属热点 {} (Ch {} · {})",
                                ap_st.band, ap_st.ssid, ap_st.channel, ap_st.ipv4
                            ));
                            st_bg.restart_wireless_only();
                            Ok::<(), String>(())
                        })
                        .await
                        {
                            Ok(Ok(())) => continue,
                            Ok(Err(e)) => {
                                st_hb.log(format!("[车载热点] 自动拉起失败（8 秒后重试）: {e}"));
                            }
                            Err(_) => {}
                        }
                    }
                }
                let native_bt_unhealthy = !probe_now.native_bluez_active
                    || !probe_now.bluez_dbus_ready
                    || !probe_now.bluez_adapter_powered;
                if p_snap.native_bluez_mode && probe_now.native_bluez_supported && native_bt_unhealthy {
                    let due = last_native_bt_retry
                        .map(|t| t.elapsed() >= Duration::from_secs(25))
                        .unwrap_or(true);
                    if due {
                        last_native_bt_retry = Some(Instant::now());
                        st_hb.log("[原车蓝牙] 检测到原车蓝牙离线或未上电，正在自动恢复零外设无线通道...");
                        let st_bg = st_hb.clone();
                        if let Ok(Ok(msg)) = tokio::task::spawn_blocking(move || {
                            if probe_now.bluez_dbus_ready && ensure_bluez_adapter_powered_sync() {
                                st_bg.restart_wireless_only();
                                return Ok::<String, String>("已重新点亮原车 BlueZ 蓝牙适配器".to_owned());
                            }
                            let msg = heal_native_bluez_after_s3()?;
                            st_bg.log(format!("[原车蓝牙] {msg}"));
                            st_bg.restart_wireless_only();
                            Ok::<String, String>(msg)
                        })
                        .await
                        {
                            let _ = msg;
                            continue;
                        }
                    }
                }
                if !probe_now.usb_bt_dongles.is_empty() && probe_now.hci_adapters.is_empty() && probe_now.vhci_available {
                    st_hb.log(format!(
                        "[无线蓝牙] 自动检测到免驱 USB 蓝牙接收器 ({})，正在通过 /dev/vhci 启动隔离 BlueZ...",
                        probe_now.usb_bt_dongles.join(",")
                    ));
                    let st_bg = st_hb.clone();
                    if let Ok(Ok(_)) = tokio::task::spawn_blocking(move || {
                        let msg = ensure_isolated_bluez(None)?;
                        st_bg.log(format!("[无线蓝牙] {msg}"));
                        st_bg.restart_wireless_only();
                        Ok::<String, String>(msg)
                    })
                    .await
                    {
                        continue;
                    }
                }
                let need_start_bt_wireless = probe_now.bluez_dbus_ready
                    && (car_ap_active || probe_now.wlan_ssid.is_some() || !st_hb.prefs.read().wifi_ssid.trim().is_empty())
                    && !st_hb.has_wireless_bt.load(Ordering::Acquire);
                if need_start_bt_wireless {
                    st_hb.log("[无线] 检测到 BlueZ 蓝牙与热点均已就绪，自动启动无线 CarPlay 引导...");
                    let st_bg = st_hb.clone();
                    let _ = tokio::task::spawn_blocking(move || st_bg.restart_wireless_only()).await;
                    continue;
                }
                if !car_ap_active {
                    let changed = {
                        let prev = st_hb.last_wlan_ip.lock();
                        *prev != cur_wlan_ip
                    };
                    if changed {
                        st_hb.log(format!(
                            "[无线] 检测到车机 Wi-Fi 地址变更为 {}，自动重绑无线 AirPlay 与 Bonjour（不影响有线 USB）...",
                            cur_wlan_ip.as_deref().unwrap_or("未连接")
                        ));
                        let st_bg = st_hb.clone();
                        let _ = tokio::task::spawn_blocking(move || st_bg.restart_wireless_only()).await;
                    }
                }
            }
        }
    });

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    tokio::select! {
        _ = serve_multi_netns(app, rx) => {}
        _ = tokio::signal::ctrl_c() => {}
        _ = async {
            match sigterm.as_mut() {
                Some(s) => { s.recv().await; }
                None => std::future::pending::<()>().await,
            }
        } => {}
    }
    // Guarantee bounded exit even if a USB/SoftAP teardown syscall stalls during SIGTERM
    let _ = std::thread::Builder::new()
        .name("carplay-shutdown-guard".into())
        .spawn(|| {
            std::thread::sleep(Duration::from_secs(3));
            std::process::exit(0);
        });
    let st_down = state.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let _shutdown_op = st_down.supervisor_op_lock.lock();
        // Restore HFP first (fast D-Bus call) before slow USB/SoftAP teardowns so SIGKILL cannot strand HFP.
        st_down.restore_hfp_after_carplay(true);
        st_down.mfi.stop_qr_portal();
        st_down.selftest.stop();
        st_down.lan_relay.stop();
        st_down.supervisors.lock().stop_all();
        st_down.bt.shutdown_registrar_sync();
        let _ = set_bluez_discoverable_sync(false);
        set_wireless_firewall(false);
        st_down.car_ap.stop();
        let _ = fs::remove_file(STATUSBAR_FILE);
    })
    .await;
}

fn is_allowed_local_origin(origin: &str) -> bool {
    let o = origin.trim();
    let Some(rest) = o.strip_prefix("http://").or_else(|| o.strip_prefix("https://")) else {
        return false;
    };
    if rest.is_empty() || rest.contains('/') || rest.contains('?') || rest.contains('#') || rest.contains('@') {
        return false;
    }
    let valid_port = |p: &str| {
        !p.is_empty()
            && p.len() <= 5
            && p.bytes().all(|b| b.is_ascii_digit())
            && p.parse::<u16>().is_ok_and(|n| n > 0)
    };
    if let Some(v6) = rest.strip_prefix('[') {
        if v6 == "::1]" {
            return true;
        }
        if let Some(port) = v6.strip_prefix("::1]:") {
            return valid_port(port);
        }
        return false;
    }
    let (host, port_opt) = match rest.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (rest, None),
    };
    if !(host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1") {
        return false;
    }
    port_opt.map(valid_port).unwrap_or(true)
}

fn attach_cors_headers(resp: &mut axum::response::Response, origin: Option<&str>) {
    use axum::http::header::{
        ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
        ACCESS_CONTROL_MAX_AGE, HeaderName, HeaderValue, VARY,
    };
    let h = resp.headers_mut();
    if let Some(orig) = origin {
        if let Ok(val) = HeaderValue::from_str(orig) {
            h.insert(ACCESS_CONTROL_ALLOW_ORIGIN, val);
            h.insert(VARY, HeaderValue::from_static("Origin"));
        }
    }
    h.insert(ACCESS_CONTROL_ALLOW_METHODS, HeaderValue::from_static("GET, POST, OPTIONS"));
    h.insert(
        ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Authorization, X-Requested-With"),
    );
    h.insert(
        HeaderName::from_static("access-control-allow-private-network"),
        HeaderValue::from_static("true"),
    );
    h.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("86400"));
}

async fn cors_middleware(req: Request, next: Next) -> axum::response::Response {
    let origin = req
        .headers()
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if let Some(ref orig) = origin {
        if !is_allowed_local_origin(orig) {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({
                    "ok": false,
                    "error": "cross-origin access to local CarPlay engine is forbidden"
                })),
            )
                .into_response();
        }
    }
    if req.method() == Method::OPTIONS {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        attach_cors_headers(&mut resp, origin.as_deref());
        return resp;
    }
    let mut resp = next.run(req).await;
    attach_cors_headers(&mut resp, origin.as_deref());
    resp
}
