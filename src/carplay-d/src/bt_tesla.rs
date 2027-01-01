//! Step 2: Pure-Rust Tesla INFOZ Bluetooth & Wireless CarPlay topology manager.
//!
//! Safety guarantee: NEVER stops, kills, or modifies Tesla's OEM `/usr/bin/btd`.
//! On TCU vehicles (`qca-tcu`), Tesla OEM Bluetooth runs over userspace `TCP:modem:2390`
//! and leaves Linux kernel `AF_BLUETOOTH` / `hci*` unused. When an external UART/CDC-ACM
//! H4 Bluetooth adapter (or native `hci0` on BlueZ cars) is present, this module safely
//! manages an isolated `bluetoothd` instance and implements `cars_platform::Bluetooth` in
//! 100% pure Rust (`zbus` D-Bus + raw kernel `AF_BLUETOOTH` `BTPROTO_RFCOMM`) with ZERO
//! `libdbus-1.so` C linkage.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::IpAddr;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cars_platform::{Bluetooth, PairedDevice, PairingObserver, RfcommLink};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zbus::interface;
use zbus::zvariant::{ObjectPath, OwnedFd as ZOwnedFd, OwnedObjectPath, OwnedValue, Value};

const AF_BLUETOOTH: libc::c_int = 31;
const BTPROTO_L2CAP: libc::c_int = 0;
const BTPROTO_HCI: libc::c_int = 1;
const BTPROTO_RFCOMM: libc::c_int = 3;
const HCI_DEV_NONE: u16 = 0xffff;
const HCI_CHANNEL_CONTROL: u16 = 3;
const MGMT_OP_SET_DEV_CLASS: u16 = 0x000e;
const HCIDEVUP: libc::Ioctl = 0x4004_48c9u32 as libc::Ioctl;
const HCIDEVDOWN: libc::Ioctl = 0x4004_48cau32 as libc::Ioctl;
const HCIGETDEVINFO: libc::Ioctl = 0x8004_48d3u32 as libc::Ioctl;
const HCI_FLAG_UP: u32 = 1 << 0;
pub const IAP2_UUID_STR: &str = "00000000-deca-fade-deca-deafdecacafe";
pub const IAP2_ACCESSORY_UUID_STR: &str = "00000000-deca-fade-deca-deafdecacaff";
pub const CARPLAY_VEHICLE_UUID_STR: &str = "d31fbf50-5d57-2797-a240-41cd484388ec";
pub const CARPLAY_IPHONE_UUID_STR: &str = "2d8d2466-e14d-451c-88bc-7301abea291a";
const PNP_INFO_UUID_STR: &str = "00001200-0000-1000-8000-00805f9b34fb";
const PROFILE_IAP2_PATH: &str = "/org/plaidbox/carplay/iap2_accessory";
const PROFILE_CARPLAY_PATH: &str = "/org/plaidbox/carplay/vehicle_service";
const AGENT_PATH: &str = "/org/plaidbox/carplay/agent";
const BT_TYPE_STAGE_PATH: &str = "/run/appstore/bt-type-bluez";
const BT_POWER_MCU_STAGE_PATH: &str = "/run/appstore/bt-power-mcu-bluez";
const BT_POWER_TCU_STAGE_PATH: &str = "/run/appstore/bt-power-tcu-bluez";
const BT_XPIN_LIST_PATH: &str = "/run/appstore/front-bt.xpin";
const BT_APPARMOR_PROFILE_PATH: &str = "/run/appstore/front-bt.complain.profile";
const XPIN_CONTROL_PATH: &str = "/sys/kernel/security/xpin/control";
const XPIN_ENFORCE_PATH: &str = "/sys/kernel/security/xpin/enforce";
/// `_IOW('X', 0x01, unsigned int)` = `(1 << 30) | (4 << 16) | ('X' << 8) | 1` = `0x40045801`.
pub(crate) const XPIN_IOC_ADD_EXCEPTIONS: u32 = 0x4004_5801;
pub(crate) const TCU_APPARMOR_HELPERS: [&str; 4] = [
    "/usr/bin/btattach",
    "/usr/bin/bt-power-tcu",
    "/usr/bin/bttcuctl",
    "/usr/bin/bt-reset",
];
const BT_FRONT_STORE_DIR: &str = "/var/lib/btd";
const BT_FRONT_STORE_ACTIVE: &str = "bt_devices.xml";
const BT_FRONT_STORE_BACKUP: &str = "bt_devices_bak.xml";
const BT_FRONT_STORE_PARKED: &str = ".plaidbox-synergy-bt_devices.xml";
pub const HFP_AG_UUID_STR: &str = "0000111f-0000-1000-8000-00805f9b34fb";
pub const HFP_HF_UUID_STR: &str = "0000111e-0000-1000-8000-00805f9b34fb";
const BT_S3_SUSPENDED_FLAG: &str = "/run/appstore/bt-s3-suspended";
const BT_WOKE_MARKER: &str = "/run/appstore/services/carplay.native/bt_woke";
const BT_POWER_FLOCK_PATH: &str = "/var/run/bt-power";
const CARPLAY_RUN_BIN: &str = "/run/appstore/bin/carplay-d";

static VHCI_RUNNING: AtomicBool = AtomicBool::new(false);
static NATIVE_BT_SWITCH_LOCK: Mutex<()> = Mutex::new(());
static NATIVE_BT_SWITCHING: AtomicBool = AtomicBool::new(false);
static NATIVE_FRONT_BLUEZ_CACHED: AtomicBool = AtomicBool::new(false);

pub fn is_native_bt_switching() -> bool {
    NATIVE_BT_SWITCHING.load(Ordering::Acquire)
}

struct SwitchingGuard;
impl SwitchingGuard {
    fn enter() -> Self {
        NATIVE_BT_SWITCHING.store(true, Ordering::Release);
        Self
    }
}
impl Drop for SwitchingGuard {
    fn drop(&mut self) {
        NATIVE_BT_SWITCHING.store(false, Ordering::Release);
    }
}

fn system_dbus_socket_path() -> Option<&'static str> {
    for p in ["/var/run/dbus/system_bus_socket", "/run/dbus/system_bus_socket"] {
        if Path::new(p).exists() {
            return Some(p);
        }
    }
    None
}

async fn open_system_dbus() -> Result<zbus::Connection, String> {
    if let Some(sock) = system_dbus_socket_path() {
        let addr = format!("unix:path={sock}");
        if let Ok(builder) = zbus::connection::Builder::address(addr.as_str()) {
            if let Ok(conn) = builder.build().await {
                return Ok(conn);
            }
        }
    }
    zbus::Connection::system()
        .await
        .map_err(|e| format!("D-Bus 连接失败: {e}"))
}

fn run_sv(args: &[&str]) -> bool {
    let bin = ["/sbin/sv", "/usr/bin/sv", "/bin/sv"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .unwrap_or("sv");
    run_cmd_quiet(bin, args)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BdAddr {
    b: [u8; 6],
}

#[repr(C)]
struct SockAddrRc {
    rc_family: libc::sa_family_t,
    rc_bdaddr: BdAddr,
    rc_channel: u8,
}

#[repr(C)]
struct SockAddrL2 {
    l2_family: libc::sa_family_t,
    l2_psm: u16,
    l2_bdaddr: BdAddr,
    l2_cid: u16,
    l2_bdaddr_type: u8,
}

#[repr(C)]
struct SockAddrHci {
    hci_family: libc::sa_family_t,
    hci_dev: u16,
    hci_channel: u16,
}

#[repr(C)]
struct HciDevInfoRaw {
    dev_id: u16,
    name: [u8; 8],
    bdaddr: [u8; 6],
    flags: u32,
    _rest: [u8; 128],
}

#[derive(Clone, Debug, Serialize)]
pub struct TeslaWirelessProbe {
    pub tesla_bt_type: String,
    pub oem_btd_running: bool,
    pub bluez_dbus_ready: bool,
    pub bluez_adapter_powered: bool,
    pub bluez_discoverable: bool,
    pub native_bluez_supported: bool,
    pub native_bluez_active: bool,
    pub native_bluez_overridden: bool,
    pub switching: bool,
    pub adapter_alias: Option<String>,
    pub adapter_class: Option<u32>,
    pub vhci_available: bool,
    pub hci_adapters: Vec<String>,
    pub usb_bt_dongles: Vec<String>,
    pub serial_bt_ttys: Vec<String>,
    pub wlan_iface: Option<String>,
    pub wlan_ip: Option<String>,
    pub wlan_ssid: Option<String>,
    pub wlan_has_saved_passphrase: bool,
    pub summary_zh: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct BtDeviceInfo {
    pub address: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
    pub iap2: bool,
    pub rssi: Option<i16>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct KnownPhoneRecord {
    pub address: String,
    pub name: String,
    #[serde(default)]
    pub iap2: bool,
    #[serde(default)]
    pub last_seen: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ManagedPhoneInfo {
    pub address: String,
    pub name: String,
    pub paired: bool,
    pub connected: bool,
    pub trusted: bool,
    pub iap2: bool,
    pub preferred: bool,
    pub streaming: bool,
    pub offline_saved: bool,
    pub rssi: Option<i16>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BtPairingPromptInfo {
    pub id: u64,
    pub address: String,
    pub name: String,
    pub passkey: Option<u32>,
    pub awaiting_confirm: bool,
    pub remaining_secs: u64,
}

pub fn normalize_bt_mac(s: &str) -> Result<String, String> {
    let trimmed = s.trim();
    let parts: Vec<&str> = trimmed.split(':').collect();
    if parts.len() != 6 {
        return Err("无效的蓝牙 MAC 地址格式".to_owned());
    }
    let mut octets = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        if p.len() != 2 || !p.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("无效的蓝牙 MAC 地址字节".to_owned());
        }
        octets[i] = u8::from_str_radix(p, 16).map_err(|_| "无效的蓝牙 MAC 十六进制字符".to_owned())?;
    }
    if octets == [0u8; 6] {
        return Err("蓝牙 MAC 地址不能为全零".to_owned());
    }
    Ok(format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        octets[0], octets[1], octets[2], octets[3], octets[4], octets[5]
    ))
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn mac_from_bluez_dev_path(path: &str) -> Option<String> {
    let tail = path.rsplit('/').next()?;
    let raw = tail.strip_prefix("dev_")?;
    let colon = raw.replace('_', ":");
    normalize_bt_mac(&colon).ok()
}

pub(crate) const fn mgmt_set_dev_class_cmd(hci_idx: u16) -> [u8; 8] {
    [
        (MGMT_OP_SET_DEV_CLASS & 0xff) as u8,
        (MGMT_OP_SET_DEV_CLASS >> 8) as u8,
        (hci_idx & 0xff) as u8,
        (hci_idx >> 8) as u8,
        0x02,
        0x00,
        0x04, // Major Device Class: Audio/Video (0x04)
        0x20, // Minor Device Class: Car Audio (8 << 2 = 0x20, low 2 format bits == 0)
    ]
}

/// Parses a Linux Bluetooth MGMT reply event for `MGMT_OP_SET_DEV_CLASS` (`0x000e`).
/// Returns `Some(true)` on `MGMT_EV_CMD_COMPLETE (0x0001)` with status `0`,
/// `Some(false)` on non-zero `CMD_COMPLETE` or `MGMT_EV_CMD_STATUS (0x0002)`,
/// and `None` for unrelated events.
pub(crate) fn parse_mgmt_set_dev_class_event(pkt: &[u8]) -> Option<bool> {
    if pkt.len() < 9 {
        return None;
    }
    let ev = u16::from_le_bytes([pkt[0], pkt[1]]);
    let op = u16::from_le_bytes([pkt[6], pkt[7]]);
    if op != MGMT_OP_SET_DEV_CLASS {
        return None;
    }
    match ev {
        0x0001 => Some(pkt[8] == 0),
        0x0002 => Some(false),
        _ => None,
    }
}

/// Sets the Bluetooth controller's Major/Minor Class of Device via Linux HCI Management API
/// (`MGMT_OP_SET_DEV_CLASS = 0x000e`) to **Audio/Video: Car Audio** (`major = 0x04`, `minor = 0x20`).
/// Kernel automatically combines registered SDP service class bits (`0x240420`), ensuring iOS
/// Settings -> General -> CarPlay -> Available Cars classifies this adapter as a vehicle head unit.
pub fn set_hci_car_audio_class(hci_idx: u16) -> bool {
    let fd = unsafe {
        libc::socket(
            AF_BLUETOOTH,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            BTPROTO_HCI,
        )
    };
    if fd < 0 {
        return false;
    }
    let _guard = unsafe { OwnedFd::from_raw_fd(fd) };
    let sa = SockAddrHci {
        hci_family: AF_BLUETOOTH as libc::sa_family_t,
        hci_dev: HCI_DEV_NONE,
        hci_channel: HCI_CHANNEL_CONTROL,
    };
    if unsafe {
        libc::bind(
            fd,
            (&sa as *const SockAddrHci).cast(),
            std::mem::size_of::<SockAddrHci>() as libc::socklen_t,
        )
    } != 0
    {
        return false;
    }
    let cmd = mgmt_set_dev_class_cmd(hci_idx);
    let wn = unsafe { libc::write(fd, cmd.as_ptr().cast(), cmd.len()) };
    if wn != cmd.len() as isize {
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        let rem_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .clamp(1, 250) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let pr = unsafe { libc::poll(&mut pfd, 1, rem_ms) };
        if pr <= 0 {
            break;
        }
        let mut resp = [0u8; 64];
        let n = unsafe { libc::read(fd, resp.as_mut_ptr().cast(), resp.len()) };
        if n <= 0 {
            break;
        }
        if let Some(ok) = parse_mgmt_set_dev_class_event(&resp[..(n as usize)]) {
            return ok;
        }
    }
    false
}

const KNOWN_PHONES_LAST_SEEN_PERSIST_INTERVAL_SECS: u64 = 3_600;

pub(crate) struct KnownPhonesStore {
    path: PathBuf,
    records: Mutex<Vec<KnownPhoneRecord>>,
    io_lock: Mutex<()>,
    save_seq: AtomicU64,
}

impl KnownPhonesStore {
    pub(crate) fn load(path: PathBuf) -> Self {
        let mut recs: Vec<KnownPhoneRecord> = fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        recs.retain_mut(|r| match normalize_bt_mac(&r.address) {
            Ok(norm) => {
                r.address = norm;
                if r.name.trim().is_empty() {
                    r.name = r.address.clone();
                }
                true
            }
            Err(_) => false,
        });
        if recs.is_empty() {
            recs = scan_bluez_disk_paired_phones();
        }
        Self {
            path,
            records: Mutex::new(recs),
            io_lock: Mutex::new(()),
            save_seq: AtomicU64::new(0),
        }
    }

    pub(crate) fn upsert(&self, address: &str, name: &str, iap2: bool) {
        let Ok(mac) = normalize_bt_mac(address) else {
            return;
        };
        let clean_name = name.trim();
        let now = unix_now_secs();
        let dirty = {
            let mut g = self.records.lock();
            let dirty = if let Some(existing) = g.iter_mut().find(|r| r.address.eq_ignore_ascii_case(&mac)) {
                let mut changed = false;
                if !clean_name.is_empty()
                    && !clean_name.eq_ignore_ascii_case(&mac)
                    && existing.name != clean_name
                {
                    existing.name = clean_name.to_owned();
                    changed = true;
                }
                if iap2 && !existing.iap2 {
                    existing.iap2 = true;
                    changed = true;
                }
                if existing.last_seen == 0
                    || now.saturating_sub(existing.last_seen) >= KNOWN_PHONES_LAST_SEEN_PERSIST_INTERVAL_SECS
                {
                    existing.last_seen = now;
                    changed = true;
                }
                changed
            } else {
                g.push(KnownPhoneRecord {
                    address: mac.clone(),
                    name: if clean_name.is_empty() {
                        mac
                    } else {
                        clean_name.to_owned()
                    },
                    iap2,
                    last_seen: now,
                });
                true
            };
            if dirty {
                g.sort_by(|a, b| b.last_seen.cmp(&a.last_seen));
                if g.len() > 32 {
                    g.truncate(32);
                }
            }
            dirty
        };
        if dirty {
            self.persist_current();
        }
    }

    pub(crate) fn remove(&self, address: &str) -> bool {
        let Ok(mac) = normalize_bt_mac(address) else {
            return false;
        };
        let removed = {
            let mut g = self.records.lock();
            let before = g.len();
            g.retain(|r| !r.address.eq_ignore_ascii_case(&mac));
            g.len() != before
        };
        if removed {
            self.persist_current();
        }
        removed
    }

    pub(crate) fn list(&self) -> Vec<KnownPhoneRecord> {
        self.records.lock().clone()
    }

    pub(crate) fn name_for(&self, address: &str) -> Option<String> {
        let mac = normalize_bt_mac(address).ok()?;
        self.records
            .lock()
            .iter()
            .find(|r| r.address.eq_ignore_ascii_case(&mac))
            .map(|r| r.name.clone())
    }

    pub(crate) fn contains(&self, address: &str) -> bool {
        let Ok(mac) = normalize_bt_mac(address) else {
            return false;
        };
        self.records
            .lock()
            .iter()
            .any(|r| r.address.eq_ignore_ascii_case(&mac))
    }

    fn persist_current(&self) {
        let _io = self.io_lock.lock();
        let snapshot = self.records.lock().clone();
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let Ok(json) = serde_json::to_string_pretty(&snapshot) else {
            return;
        };
        let seq = self.save_seq.fetch_add(1, Ordering::Relaxed);
        let tmp = self
            .path
            .with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
        if fs::write(&tmp, json).is_ok() {
            if fs::rename(&tmp, &self.path).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }
}

/// Best-effort read of previously paired phones from BlueZ's on-disk `/var/lib/bluetooth/*/*/info`
/// when `known_phones.json` does not exist yet (e.g. upgrading from v1.0.18).
fn scan_bluez_disk_paired_phones() -> Vec<KnownPhoneRecord> {
    let mut out = Vec::new();
    let Ok(adapters) = fs::read_dir("/var/lib/bluetooth") else {
        return out;
    };
    for ad in adapters.flatten() {
        let ad_path = ad.path();
        if !ad_path.is_dir() {
            continue;
        }
        let Ok(devs) = fs::read_dir(&ad_path) else {
            continue;
        };
        for dev in devs.flatten() {
            let Ok(mac) = normalize_bt_mac(&dev.file_name().to_string_lossy()) else {
                continue;
            };
            let info_path = dev.path().join("info");
            let Ok(raw) = fs::read_to_string(&info_path) else {
                continue;
            };
            // Must have a LinkKey (actually paired)
            if !raw.contains("[LinkKey]") {
                continue;
            }
            let mut name = String::new();
            let mut iap2 = false;
            let mut looks_phone = false;
            for line in raw.lines() {
                let l = line.trim();
                if let Some(v) = l.strip_prefix("Alias=") {
                    if !v.trim().is_empty() {
                        name = v.trim().to_owned();
                    }
                } else if let Some(v) = l.strip_prefix("Name=") {
                    if name.is_empty() && !v.trim().is_empty() {
                        name = v.trim().to_owned();
                    }
                } else if l.to_ascii_lowercase().contains("deca-fade-deca-deafdecacafe")
                    || l.to_ascii_lowercase().contains("2d8d2466-e14d-451c-88bc-7301abea291a")
                {
                    iap2 = true;
                } else if let Some(v) = l.strip_prefix("Class=") {
                    if let Ok(cls) = u32::from_str_radix(v.trim().trim_start_matches("0x"), 16) {
                        if ((cls >> 8) & 0x1f) == 0x02 {
                            looks_phone = true;
                        }
                    }
                } else if l.contains("Vendor=004C") || l.contains("Vendor=05AC") {
                    looks_phone = true;
                }
            }
            if iap2 || looks_phone || name.to_ascii_lowercase().contains("iphone") {
                if !out.iter().any(|r: &KnownPhoneRecord| r.address == mac) {
                    out.push(KnownPhoneRecord {
                        address: mac.clone(),
                        name: if name.is_empty() { mac } else { name },
                        iap2,
                        last_seen: 0,
                    });
                }
            }
        }
    }
    out
}

fn is_mountpoint(target: &str) -> bool {
    fs::read_to_string("/proc/mounts")
        .map(|m| m.lines().any(|l| l.split_whitespace().nth(1) == Some(target)))
        .unwrap_or(false)
}

fn is_bt_type_bind_mounted() -> bool {
    is_mountpoint("/usr/bin/bt-type")
}

pub fn has_native_bluez_bind_mounts() -> bool {
    is_mountpoint("/usr/bin/bt-type")
        || is_mountpoint("/usr/bin/bt-power-mcu")
        || is_mountpoint("/usr/bin/bt-power-tcu")
}

fn is_tcu_bt_platform() -> bool {
    Path::new("/sys/bus/platform/devices/TCU0001:00").exists()
}

pub(crate) fn list_front_hci_adapters_in(
    sys_bt_dir: &Path,
    bt_front_path: &Path,
    allow_virtual_tcu: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    let front_name = fs::read_to_string(bt_front_path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| s.starts_with("hci") && sys_bt_dir.join(s).exists());
    if let Some(ref f) = front_name {
        out.push(f.clone());
    }
    let Ok(rd) = fs::read_dir(sys_bt_dir) else {
        return out;
    };
    let mut rest = Vec::new();
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with("hci") || front_name.as_deref() == Some(name.as_str()) {
            continue;
        }
        let target = fs::read_link(e.path())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        if target.contains("/usb") || target.contains("/virtual/bluetooth/") {
            continue;
        }
        if target.contains("/virtual/") && !allow_virtual_tcu {
            continue;
        }
        rest.push(name);
    }
    rest.sort();
    out.extend(rest);
    out
}

fn list_uart_hci_adapters() -> Vec<String> {
    list_front_hci_adapters_in(
        Path::new("/sys/class/bluetooth"),
        Path::new("/var/run/btd/bt-front"),
        is_tcu_bt_platform() && !VHCI_RUNNING.load(Ordering::Acquire),
    )
}

fn write_file_nofollow_mode(path: &Path, content: &[u8], mode: u32) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            let _ = fs::remove_file(path);
        }
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("open {} failed: {e}", path.display()))?;
    f.write_all(content)
        .map_err(|e| format!("write {} failed: {e}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {} failed: {e}", path.display()))?;
    Ok(())
}

pub(crate) fn build_xpin_exceptions_list(paths: &[&str]) -> String {
    let mut out = String::from("## XPin Exceptions List\n");
    for p in paths {
        if !p.is_empty() {
            out.push_str(p);
            out.push('\n');
        }
    }
    out
}

pub(crate) fn build_apparmor_complain_profile(binary_path: &str) -> String {
    format!("profile {binary_path} flags=(complain) {{\n}}\n")
}

/// Registers staged RAM executables with Tesla 2026.26.300.12+ kernel XPin exceptions via
/// `ioctl(cfd, XPIN_IOC_ADD_EXCEPTIONS, &lfd)`. Returns `true` on success or on kernels without XPin.
fn register_xpin_exceptions(paths: &[&str]) -> bool {
    let existing: Vec<&str> = paths
        .iter()
        .copied()
        .filter(|p| Path::new(p).exists())
        .collect();
    if existing.is_empty() {
        return true;
    }
    let c_ctrl = match std::ffi::CString::new(XPIN_CONTROL_PATH) {
        Ok(c) => c,
        Err(_) => return false,
    };
    let cfd = unsafe { libc::open(c_ctrl.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if cfd < 0 {
        let err = io::Error::last_os_error();
        return err.raw_os_error() == Some(libc::ENOENT);
    }
    let _ctrl_guard = unsafe { OwnedFd::from_raw_fd(cfd) };

    let list_text = build_xpin_exceptions_list(&existing);
    if write_file_nofollow_mode(Path::new(BT_XPIN_LIST_PATH), list_text.as_bytes(), 0o600).is_err() {
        return false;
    }
    let c_list = match std::ffi::CString::new(BT_XPIN_LIST_PATH) {
        Ok(c) => c,
        Err(_) => return false,
    };
    let lfd = unsafe {
        libc::open(
            c_list.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if lfd < 0 {
        return false;
    }
    let _list_guard = unsafe { OwnedFd::from_raw_fd(lfd) };
    let mut fd_arg: libc::c_uint = lfd as libc::c_uint;
    let rc = unsafe {
        libc::ioctl(
            cfd,
            XPIN_IOC_ADD_EXCEPTIONS as libc::Ioctl,
            &mut fd_arg as *mut libc::c_uint,
        )
    };
    if rc == 0 {
        return true;
    }
    let errno = io::Error::last_os_error().raw_os_error();
    matches!(errno, Some(libc::EINPROGRESS) | Some(libc::EALREADY))
}

fn try_disable_xpin_enforce_fallback() -> bool {
    let c_path = match std::ffi::CString::new(XPIN_ENFORCE_PATH) {
        Ok(c) => c,
        Err(_) => return false,
    };
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return false;
    }
    let _guard = unsafe { OwnedFd::from_raw_fd(fd) };
    let n = unsafe { libc::write(fd, b"0\n".as_ptr().cast(), 2) };
    n == 2
}

/// Returns true ONLY when an AppArmor policy file actually defines a profile header for `helper`
/// (e.g. `profile /usr/bin/btattach ... {`, `profile btattach /usr/bin/btattach ... {`, or
/// `/usr/bin/btattach ... {`), strictly ignoring exec transition rules like `/usr/bin/btattach px,`.
pub(crate) fn apparmor_file_defines_profile_for(txt: &str, helper: &str) -> bool {
    for raw_line in txt.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() || line.ends_with(',') || !line.contains('{') {
            continue;
        }
        let header = line.split('{').next().unwrap_or("").trim();
        if header.is_empty() || header.contains("->") {
            continue;
        }
        let mut tokens = header.split_whitespace();
        let Some(first) = tokens.next() else {
            continue;
        };
        if first.trim_matches('"') == helper {
            return true;
        }
        if first == "profile" {
            if let Some(second) = tokens.next() {
                if second.trim_matches('"') == helper {
                    return true;
                }
                if let Some(third) = tokens.next()
                    && third.trim_matches('"') == helper
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Restores stock AppArmor profiles for the 4 TCU helper binaries on abort or rollback and
/// removes temporary `/run/appstore/front-bt.{complain.profile,xpin}` staging files.
fn restore_tcu_helpers_apparmor_profiles() {
    let _ = fs::remove_file(BT_APPARMOR_PROFILE_PATH);
    let _ = fs::remove_file(BT_XPIN_LIST_PATH);
    if !Path::new("/sys/kernel/security/apparmor").exists()
        || !Path::new("/sbin/apparmor_parser").exists()
    {
        return;
    }
    let aa_dir = Path::new("/etc/apparmor.d");
    for helper in TCU_APPARMOR_HELPERS {
        let mut reloaded = false;
        let flat = helper.trim_start_matches('/').replace('/', ".");
        let direct = aa_dir.join(&flat);
        if direct.is_file() {
            if let Some(p) = direct.to_str() {
                reloaded = run_cmd_quiet("/sbin/apparmor_parser", &["-r", "-T", "-K", p]);
            }
        }
        if !reloaded && let Ok(rd) = fs::read_dir(aa_dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                if let Ok(txt) = fs::read_to_string(&path)
                    && apparmor_file_defines_profile_for(&txt, helper)
                    && let Some(p) = path.to_str()
                {
                    if run_cmd_quiet("/sbin/apparmor_parser", &["-r", "-T", "-K", p]) {
                        reloaded = true;
                        break;
                    }
                }
            }
        }
        if !reloaded {
            // If no stock AppArmor file existed for this helper, remove the temporary complain profile
            let prof = build_apparmor_complain_profile(helper);
            if write_file_nofollow_mode(Path::new(BT_APPARMOR_PROFILE_PATH), prof.as_bytes(), 0o600).is_ok() {
                let _ = run_cmd_quiet("/sbin/apparmor_parser", &["-R", BT_APPARMOR_PROFILE_PATH]);
                let _ = fs::remove_file(BT_APPARMOR_PROFILE_PATH);
            }
        }
    }
}

/// Switches ONLY the 4 TCU helper binaries (`btattach`, `bt-power-tcu`, `bttcuctl`, `bt-reset`)
/// to AppArmor complain mode so `bluez-tcu` can read bind-mounted `/usr/bin/bt-type` and open
/// `/dev/ttyBtTcu`. NEVER touches `btd`, `bluetoothd`, `btd-helper`, or `obexd` (an empty
/// complain profile would strip their D-Bus permissions!).
fn ensure_tcu_helpers_apparmor_complain() -> bool {
    if !Path::new("/sys/kernel/security/apparmor").exists()
        || !Path::new("/sbin/apparmor_parser").exists()
    {
        return true;
    }
    for helper in TCU_APPARMOR_HELPERS {
        if !Path::new(helper).exists() {
            continue;
        }
        let prof = build_apparmor_complain_profile(helper);
        if write_file_nofollow_mode(Path::new(BT_APPARMOR_PROFILE_PATH), prof.as_bytes(), 0o600).is_err() {
            restore_tcu_helpers_apparmor_profiles();
            return false;
        }
        if !run_cmd_quiet(
            "/sbin/apparmor_parser",
            &["-r", "-T", "-K", BT_APPARMOR_PROFILE_PATH],
        ) {
            restore_tcu_helpers_apparmor_profiles();
            return false;
        }
    }
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrontBtStoreKind {
    Absent,
    Synergy,
    SynergyEmpty,
    Lgit,
    Unknown,
}

pub(crate) fn classify_bt_devices_xml(prefix: &[u8]) -> FrontBtStoreKind {
    let Ok(s) = std::str::from_utf8(prefix) else {
        return FrontBtStoreKind::Unknown;
    };
    let mut rest = s;
    while let Some(pos) = rest.find('<') {
        rest = &rest[pos + 1..];
        if rest.starts_with('?') {
            if let Some(end) = rest.find("?>") {
                rest = &rest[end + 2..];
                continue;
            }
            return FrontBtStoreKind::Unknown;
        }
        if rest.starts_with("!--") {
            if let Some(end) = rest.find("-->") {
                rest = &rest[end + 3..];
                continue;
            }
            return FrontBtStoreKind::Unknown;
        }
        if rest.starts_with('!') {
            return FrontBtStoreKind::Unknown;
        }
        let tag_len = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
            .unwrap_or(rest.len());
        let tag = &rest[..tag_len];
        return match tag {
            "bt_devices" => {
                // Distinguish a genuinely populated Synergy store from an empty `<bt_devices/>` or
                // `<bt_devices></bt_devices>` stub written by OEM `btd` on boot before carplay-d runs.
                // Fail safe: anything truncated or containing child elements/text is `Synergy`.
                let after_tag = &rest[tag_len..];
                let Some(gt_pos) = after_tag.find('>') else {
                    return FrontBtStoreKind::Synergy;
                };
                if after_tag[..gt_pos].trim_end().ends_with('/') {
                    return FrontBtStoreKind::SynergyEmpty;
                }
                let mut body = &after_tag[gt_pos + 1..];
                loop {
                    body = body.trim_start();
                    if body.starts_with("<!--") {
                        if let Some(end) = body.find("-->") {
                            body = &body[end + 3..];
                            continue;
                        }
                        return FrontBtStoreKind::Synergy;
                    }
                    if body.starts_with("<?") {
                        if let Some(end) = body.find("?>") {
                            body = &body[end + 2..];
                            continue;
                        }
                        return FrontBtStoreKind::Synergy;
                    }
                    if let Some(after_close) = body.strip_prefix("</bt_devices") {
                        let next = after_close.trim_start();
                        if next.starts_with('>') {
                            return FrontBtStoreKind::SynergyEmpty;
                        }
                    }
                    return FrontBtStoreKind::Synergy;
                }
            }
            "X_CYPRESS_COM_BluetoothAdapter" => FrontBtStoreKind::Lgit,
            _ => FrontBtStoreKind::Unknown,
        };
    }
    FrontBtStoreKind::Unknown
}

fn renameat2_noreplace(dirfd: libc::c_int, from: &str, to: &str) -> bool {
    const RENAME_NOREPLACE: libc::c_uint = 1;
    let Ok(c_from) = std::ffi::CString::new(from) else {
        return false;
    };
    let Ok(c_to) = std::ffi::CString::new(to) else {
        return false;
    };
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            dirfd,
            c_from.as_ptr(),
            dirfd,
            c_to.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    rc == 0
}

fn inspect_store_file(dir_path: &Path, name: &str) -> FrontBtStoreKind {
    let p = dir_path.join(name);
    let Ok(meta) = fs::symlink_metadata(&p) else {
        return FrontBtStoreKind::Absent;
    };
    if !meta.file_type().is_file() {
        return FrontBtStoreKind::Unknown;
    }
    let Ok(mut f) = fs::File::open(&p) else {
        return FrontBtStoreKind::Unknown;
    };
    let mut buf = [0u8; 4096];
    let n = std::io::Read::read(&mut f, &mut buf).unwrap_or(0);
    let kind = classify_bt_devices_xml(&buf[..n]);
    // Conservative guard: never classify a >4KB file as an empty stub even if truncated.
    if kind == FrontBtStoreKind::SynergyEmpty && meta.len() > buf.len() as u64 {
        FrontBtStoreKind::Synergy
    } else {
        kind
    }
}

/// Atomically parks OEM Synergy `/var/lib/btd/bt_devices.xml` to `.plaidbox-synergy-bt_devices.xml`
/// via `renameat2(RENAME_NOREPLACE)` before starting `btd` in `bluez-*` mode, preventing Tesla's
/// LGIT migration from wiping the owner's Synergy Bluetooth pairings. Keeps the Synergy file
/// safely parked throughout `bluez-*` mode (including across S3 wakes) until rollback/OEM boot.
pub(crate) fn park_synergy_bt_store_in(dir: &Path) -> bool {
    const BT_FRONT_STORE_EMPTY_STASH: &str = ".plaidbox-empty-synergy-bt_devices.xml";
    if !dir.is_dir() {
        return true;
    }
    let Ok(c_dir) = std::ffi::CString::new(dir.to_string_lossy().as_bytes()) else {
        return false;
    };
    let dirfd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if dirfd < 0 {
        return false;
    }
    let _guard = unsafe { OwnedFd::from_raw_fd(dirfd) };
    if unsafe { libc::flock(dirfd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return false;
    }
    if dir.join(BT_FRONT_STORE_BACKUP).exists() {
        return false;
    }
    if dir.join(BT_FRONT_STORE_PARKED).exists() {
        // Already parked: safe if active file is absent or BlueZ/LGIT; if OEM `btd` wrote an empty
        // `<bt_devices/>` stub during boot before carplay-d started, safely stash that empty stub
        // aside without touching the parked pairings; still refuse if a populated Synergy store exists.
        return match inspect_store_file(dir, BT_FRONT_STORE_ACTIVE) {
            FrontBtStoreKind::Absent | FrontBtStoreKind::Lgit => true,
            FrontBtStoreKind::SynergyEmpty => {
                let stash_path = dir.join(BT_FRONT_STORE_EMPTY_STASH);
                let _ = fs::remove_file(&stash_path);
                let ok = renameat2_noreplace(dirfd, BT_FRONT_STORE_ACTIVE, BT_FRONT_STORE_EMPTY_STASH);
                if ok {
                    unsafe { libc::fsync(dirfd) };
                }
                ok
            }
            FrontBtStoreKind::Synergy | FrontBtStoreKind::Unknown => false,
        };
    }
    match inspect_store_file(dir, BT_FRONT_STORE_ACTIVE) {
        FrontBtStoreKind::Absent => true,
        FrontBtStoreKind::Synergy | FrontBtStoreKind::SynergyEmpty => {
            let ok = renameat2_noreplace(dirfd, BT_FRONT_STORE_ACTIVE, BT_FRONT_STORE_PARKED);
            if ok {
                unsafe { libc::fsync(dirfd) };
            }
            ok
        }
        FrontBtStoreKind::Lgit | FrontBtStoreKind::Unknown => true,
    }
}

pub(crate) fn restore_synergy_bt_store_in(dir: &Path) -> bool {
    const BT_FRONT_STORE_LGIT_STASH: &str = ".plaidbox-lgit-bt_devices.xml";
    const BT_FRONT_STORE_EMPTY_STASH: &str = ".plaidbox-empty-synergy-bt_devices.xml";
    if !dir.is_dir() {
        return true;
    }
    let Ok(c_dir) = std::ffi::CString::new(dir.to_string_lossy().as_bytes()) else {
        return false;
    };
    let dirfd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if dirfd < 0 {
        return false;
    }
    let _guard = unsafe { OwnedFd::from_raw_fd(dirfd) };
    if unsafe { libc::flock(dirfd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return false;
    }
    if !dir.join(BT_FRONT_STORE_PARKED).exists() {
        return true;
    }
    if dir.join(BT_FRONT_STORE_ACTIVE).exists() {
        // Safely stash an LGIT store or an empty OEM `<bt_devices/>` boot stub aside so the parked
        // OEM Synergy pairings can be restored; never overwrite a populated Synergy/unknown store!
        match inspect_store_file(dir, BT_FRONT_STORE_ACTIVE) {
            FrontBtStoreKind::Lgit => {
                let stash_path = dir.join(BT_FRONT_STORE_LGIT_STASH);
                let _ = fs::remove_file(&stash_path);
                if !renameat2_noreplace(dirfd, BT_FRONT_STORE_ACTIVE, BT_FRONT_STORE_LGIT_STASH) {
                    return false;
                }
            }
            FrontBtStoreKind::SynergyEmpty => {
                let stash_path = dir.join(BT_FRONT_STORE_EMPTY_STASH);
                let _ = fs::remove_file(&stash_path);
                if !renameat2_noreplace(dirfd, BT_FRONT_STORE_ACTIVE, BT_FRONT_STORE_EMPTY_STASH) {
                    return false;
                }
            }
            FrontBtStoreKind::Absent => {}
            FrontBtStoreKind::Synergy | FrontBtStoreKind::Unknown => return false,
        }
    }
    let ok = renameat2_noreplace(dirfd, BT_FRONT_STORE_PARKED, BT_FRONT_STORE_ACTIVE);
    if ok {
        unsafe { libc::fsync(dirfd) };
    }
    ok
}

/// Restores a parked Synergy `/var/lib/btd/.plaidbox-synergy-bt_devices.xml` on startup when the
/// vehicle has booted back into OEM Synergy (`!is_native_front_bluez()`), e.g. after an ungraceful reboot.
pub fn recover_parked_synergy_store_if_oem() {
    if !is_native_front_bluez() && !has_native_bluez_bind_mounts() {
        let dir = Path::new(BT_FRONT_STORE_DIR);
        if dir.join(BT_FRONT_STORE_PARKED).exists() {
            let _ = run_sv(&["stop", "btd"]);
            let _ = restore_synergy_bt_store_in(dir);
            let _ = run_sv(&["start", "btd"]);
        }
    }
}

fn determine_native_bluez_target(current_bt_type: &str) -> Option<&'static str> {
    if current_bt_type == "qca-tcu" || current_bt_type == "bluez-tcu" {
        return Some("bluez-tcu");
    }
    if current_bt_type == "qca" || current_bt_type == "bluez-qca" {
        return Some("bluez-qca");
    }
    if is_tcu_bt_platform() {
        return Some("bluez-tcu");
    }
    if Path::new("/sys/bus/platform/devices/BTQC6595:00").exists() {
        return Some("bluez-qca");
    }
    None
}

fn front_bt_target_files_present(target: &str) -> bool {
    let common = [
        "/usr/bin/bt-type",
        "/usr/bin/btattach",
        "/etc/sv/btd/run",
        "/etc/sv/btattach/run",
    ];
    if !common.iter().all(|p| Path::new(p).exists()) {
        return false;
    }
    match target {
        "bluez-tcu" => [
            "/sys/bus/platform/devices/TCU0001:00",
            "/usr/bin/bt-power-tcu",
            "/etc/sv/bt-tunnel/run",
            "/etc/sandbox.d/vars/btd.bluez.tcu.vars",
            "/etc/sandbox.d/vars/btattach.tcu.vars",
        ]
        .iter()
        .all(|p| Path::new(p).exists()),
        "bluez-qca" => [
            "/sys/bus/platform/devices/BTQC6595:00",
            "/usr/bin/bt-power-mcu",
        ]
        .iter()
        .all(|p| Path::new(p).exists()),
        _ => false,
    }
}

fn read_live_bt_type() -> String {
    Command::new("/usr/bin/bt-type")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

fn clear_bluez_service_allow_list_if_needed_sync() {
    let Some(sock) = system_dbus_socket_path() else {
        return;
    };
    let Some(adapter_path) = first_bluez_adapter_path_sync() else {
        return;
    };
    let Ok(out) = Command::new("/usr/bin/dbus-send")
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={sock}"))
        .args([
            "--system",
            "--reply-timeout=2000",
            "--dest=org.bluez",
            "--type=method_call",
            "--print-reply",
            &adapter_path,
            "org.freedesktop.DBus.Properties.Get",
            "string:org.bluez.AdminPolicyStatus1",
            "string:ServiceAllowList",
        ])
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let txt = String::from_utf8_lossy(&out.stdout);
    // Only clear if an allow-list with at least one UUID entry is restricting CarPlay/iAP2
    if txt.contains("string \"") {
        let _ = Command::new("/usr/bin/dbus-send")
            .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={sock}"))
            .args([
                "--system",
                "--reply-timeout=2000",
                "--dest=org.bluez",
                "--type=method_call",
                "--print-reply",
                &adapter_path,
                "org.bluez.AdminPolicySet1.SetServiceAllowList",
                "array:string:",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Temporarily disconnects Bluetooth HFP audio profiles (`0000111f-...` / `0000111e-...`) on
/// connected paired iPhones via typed `zbus` ObjectManager + `org.bluez.Device1.DisconnectProfile`
/// while CarPlay is streaming over car audio (`!tesla_bt_audio_bypass`) so iOS routes Siri / Amap /
/// WeChat microphone capture to CarPlay (`plug:speechrec`) rather than an idle Bluetooth HFP link.
/// Returns the exact `(device_object_path, uuid)` pairs disconnected so restore reconnects them cleanly.
pub fn release_connected_hfp_profiles_sync(rt: &tokio::runtime::Handle) -> Vec<(String, String)> {
    let fut = async {
        let Ok(conn) = open_system_dbus().await else {
            return Vec::new();
        };
        let Ok(om) = zbus::fdo::ObjectManagerProxy::builder(&conn)
            .destination("org.bluez")
            .and_then(|b| b.path("/"))
            .map(|b| b.build())
        else {
            return Vec::new();
        };
        let Ok(om) = om.await else {
            return Vec::new();
        };
        let Ok(Ok(objects)) =
            tokio::time::timeout(Duration::from_millis(2_000), om.get_managed_objects()).await
        else {
            return Vec::new();
        };

        let mut targets: Vec<(String, Vec<&'static str>)> = Vec::new();
        for (obj_path, ifaces) in objects {
            let Some(dev_props) = ifaces.get("org.bluez.Device1") else {
                continue;
            };
            let connected = dev_props
                .get("Connected")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false);
            let paired = dev_props
                .get("Paired")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false);
            if !connected || !paired {
                continue;
            }
            let uuids: Vec<String> = dev_props
                .get("UUIDs")
                .and_then(|v| Vec::<String>::try_from(v.clone()).ok())
                .unwrap_or_default();
            let mut matched = Vec::new();
            for candidate in [HFP_AG_UUID_STR, HFP_HF_UUID_STR] {
                if uuids.iter().any(|u| u.eq_ignore_ascii_case(candidate)) {
                    matched.push(candidate);
                }
            }
            if !matched.is_empty() {
                targets.push((obj_path.as_str().to_owned(), matched));
            }
        }

        let mut released = Vec::new();
        for (dev_path, uuids) in targets {
            for uuid in uuids {
                let res = tokio::time::timeout(
                    Duration::from_millis(1_500),
                    conn.call_method(
                        Some("org.bluez"),
                        dev_path.as_str(),
                        Some("org.bluez.Device1"),
                        "DisconnectProfile",
                        &(uuid,),
                    ),
                )
                .await;
                if matches!(res, Ok(Ok(_))) {
                    released.push((dev_path.clone(), uuid.to_owned()));
                }
            }
        }
        released
    };

    if tokio::runtime::Handle::try_current().is_ok() {
        let rt_c = rt.clone();
        std::thread::spawn(move || rt_c.block_on(fut))
            .join()
            .unwrap_or_default()
    } else {
        rt.block_on(fut)
    }
}

pub fn restore_hfp_profiles_sync(rt: &tokio::runtime::Handle, entries: &[(String, String)]) {
    if entries.is_empty() {
        return;
    }
    let items: Vec<(String, String)> = entries.to_vec();
    let fut = async move {
        let Ok(conn) = open_system_dbus().await else {
            return;
        };
        for (dev_path, uuid) in items {
            let _ = tokio::time::timeout(
                Duration::from_millis(1_500),
                conn.call_method(
                    Some("org.bluez"),
                    dev_path.as_str(),
                    Some("org.bluez.Device1"),
                    "ConnectProfile",
                    &(uuid.as_str(),),
                ),
            )
            .await;
        }
    };

    if tokio::runtime::Handle::try_current().is_ok() {
        let rt_c = rt.clone();
        let _ = std::thread::spawn(move || rt_c.block_on(fut)).join();
    } else {
        rt.block_on(fut);
    }
}

fn is_proc_running(comm: &str) -> bool {
    fs::read_dir("/proc")
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            fs::read_to_string(e.path().join("comm"))
                .map(|c| c.trim() == comm)
                .unwrap_or(false)
        })
}

fn hci_index(name: &str) -> Option<libc::c_int> {
    name.strip_prefix("hci").and_then(|s| s.parse::<libc::c_int>().ok())
}

fn is_hci_dev_up(idx: libc::c_int) -> Option<bool> {
    let hs = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI) };
    if hs < 0 {
        return None;
    }
    let mut info = HciDevInfoRaw {
        dev_id: idx as u16,
        name: [0; 8],
        bdaddr: [0; 6],
        flags: 0,
        _rest: [0; 128],
    };
    let rc = unsafe { libc::ioctl(hs, HCIGETDEVINFO, &mut info as *mut HciDevInfoRaw) };
    unsafe { libc::close(hs) };
    if rc < 0 {
        None
    } else {
        Some((info.flags & HCI_FLAG_UP) != 0)
    }
}

fn hci_dev_set_up(idx: libc::c_int, up: bool) {
    let hs = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI) };
    if hs >= 0 {
        let req = if up { HCIDEVUP } else { HCIDEVDOWN };
        let _ = unsafe { libc::ioctl(hs, req, idx as libc::c_ulong) };
        unsafe { libc::close(hs) };
    }
}

fn clock_monotonic_secs() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } == 0 && ts.tv_sec >= 0 {
        ts.tv_sec as u64
    } else {
        0
    }
}

fn all_uart_hcis_down(adapters: &[String]) -> bool {
    adapters
        .iter()
        .all(|name| hci_index(name).and_then(is_hci_dev_up) == Some(false))
}

fn ensure_bt_reg_on_high() {
    let gpio_bin = ["/usr/bin/gpio", "/bin/gpio", "/sbin/gpio"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .unwrap_or("gpio");
    let _ = run_cmd_quiet(gpio_bin, &["BMP-BT-REG-ON", "1"]);
}

/// Executes `/usr/bin/bt-power <action>`, retrying when `bt-power` returns exit code 75
/// (`flock -n 200` collision with `40-bluetooth` or `qtcar-bluetooth`).
fn run_bt_power_with_retry(action: &str, max_wait: Duration) -> bool {
    if !Path::new("/usr/bin/bt-power").exists() {
        return false;
    }
    let deadline = Instant::now() + max_wait;
    loop {
        let status = Command::new("/usr/bin/bt-power")
            .arg(action)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match status {
            Ok(st) if st.success() => return true,
            Ok(st) if st.code() == Some(75) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(350));
            }
            _ => return false,
        }
    }
}

/// Waits briefly until `/var/run/bt-power` is not locked by an in-flight `40-bluetooth` call.
pub fn wait_bt_power_unlocked(max_wait: Duration) {
    if !Path::new(BT_POWER_FLOCK_PATH).exists() {
        return;
    }
    let deadline = Instant::now() + max_wait;
    while Instant::now() < deadline {
        let Ok(file) = fs::OpenOptions::new().read(true).open(BT_POWER_FLOCK_PATH) else {
            return;
        };
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Returns `true` while `bt-power sleep` has marked the vehicle as entering S3 suspend.
/// Uses `CLOCK_MONOTONIC` seconds stored inside the flag file (which PAUSES during S3 sleep!),
/// so an overnight S3 sleep does NOT prematurely expire the flag at wake, while a 20s awake
/// safety cap guarantees a crashed `bt-power wake` can never wedge wireless indefinitely.
pub fn is_s3_suspend_in_progress() -> bool {
    let Ok(raw) = fs::read_to_string(BT_S3_SUSPENDED_FLAG) else {
        return false;
    };
    if let Some(mono_written) = raw
        .trim()
        .strip_prefix("mono=")
        .and_then(|s| s.parse::<u64>().ok())
    {
        let now_mono = clock_monotonic_secs();
        if now_mono.saturating_sub(mono_written) >= 20 {
            let _ = fs::remove_file(BT_S3_SUSPENDED_FLAG);
            return false;
        }
        return true;
    }
    // Legacy/unexpected format fallback: expire after 20s wall clock
    let age = fs::metadata(BT_S3_SUSPENDED_FLAG)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .unwrap_or_default();
    if age >= Duration::from_secs(20) {
        let _ = fs::remove_file(BT_S3_SUSPENDED_FLAG);
        return false;
    }
    true
}

/// Safely brings down and detaches UART `hci*` adapters WHILE `BMP-BT-REG-ON=1` (powered ON)
/// before cutting chip power, avoiding Linux 5.4 `hci_uart` `qca_setup` / `hci_unregister_dev`
/// uninterruptible D-state deadlocks.
fn safe_detach_hci_while_powered() -> Result<(), String> {
    let _ = run_sv(&["stop", "qtcar-bluetooth"]);
    let _ = run_sv(&["force-stop", "btd", "obexd", "dbus-session-btd", "btd-helper", "bluetoothd"]);

    let uart_hcis = list_uart_hci_adapters();
    if uart_hcis.is_empty() {
        let _ = run_sv(&["force-stop", "btattach"]);
        return Ok(());
    }

    ensure_bt_reg_on_high();
    let hs = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI) };
    if hs >= 0 {
        for name in &uart_hcis {
            if let Some(idx) = hci_index(name) {
                let _ = unsafe { libc::ioctl(hs, HCIDEVDOWN, idx as libc::c_ulong) };
            }
        }
        unsafe { libc::close(hs) };
    }
    std::thread::sleep(Duration::from_millis(250));
    let _ = run_sv(&["force-stop", "btattach"]);

    for step in 0..24 {
        let remaining = list_uart_hci_adapters();
        if remaining.is_empty() {
            return Ok(());
        }
        // On ACPI serdev QCA6595 controllers where `hci0` stays registered while DOWN,
        // accept clean shutdown once `btattach` has exited and every UART hci* is confirmed DOWN.
        if step >= 3 && !is_proc_running("btattach") && all_uart_hcis_down(&remaining) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    Err("检测到车机内核蓝牙驱动 (hci0) 处于上次切栈残留挂起状态：请长按方向盘两个滚轮约 10 秒重启一次车机屏幕，重启后即可一键正常开启零外设无线 CarPlay".to_owned())
}

pub(crate) fn patch_bt_power_script(orig: &str, is_tcu: bool) -> Option<String> {
    let off_needle = if is_tcu {
        "bttcuctl \"$STOP_REQ\""
    } else if orig.contains("gpio BMP-BT-REG-ON 0;") {
        "gpio BMP-BT-REG-ON 0;"
    } else {
        "gpio BMP-BT-REG-ON 0"
    };

    // Match `off_needle` only on a non-comment, standalone command line (not inside `#` comments or `&&`/`||` chains)
    let mut matched_off_line = false;
    let mut out = String::with_capacity(orig.len() + 768);
    let pre_off_guard = format!(
        concat!(
            "    if [ -f /run/appstore/bt-type-bluez ] || [ -d /sys/class/bluetooth/hci0 ]; then\n",
            "        if [ -x {bin} ]; then\n",
            "            {bin} --bt-pre-off \"${{_PB_BT_ACT:-off}}\" >/dev/null 2>&1 || true;\n",
            "        else\n",
            "            /sbin/sv force-stop qtcar-bluetooth btd obexd dbus-session-btd btd-helper bluetoothd btattach >/dev/null 2>&1 || true;\n",
            "            rm -f /var/run/btd/bt-front 2>/dev/null || true;\n",
            "        fi;\n",
            "    fi;\n"
        ),
        bin = CARPLAY_RUN_BIN
    );

    for line in orig.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if !matched_off_line
            && !trimmed.starts_with('#')
            && trimmed.starts_with(off_needle)
            && !trimmed.contains("&&")
            && !trimmed.contains("||")
        {
            out.push_str(&pre_off_guard);
            matched_off_line = true;
        }
        out.push_str(line);
    }
    if !matched_off_line {
        return None;
    }

    // Capture `$1` near top of script so power_off() knows whether it was triggered by `sleep` vs `off`/`cycle`.
    if !out.contains("_PB_BT_ACT=") {
        if let Some(pos) = out.find(". /usr/local/bin/bt-common") {
            let line_end = out[pos..].find('\n').map(|o| pos + o + 1).unwrap_or(out.len());
            out.insert_str(line_end, "_PB_BT_ACT=\"${1:-off}\"\n");
        } else if let Some(first_nl) = out.find('\n') {
            out.insert_str(first_nl + 1, "_PB_BT_ACT=\"${1:-off}\"\n");
        }
    }

    // Patch `power_wake()` so S3 resume powers on QCA/TCU (only if `power_wake` does not already call `power_on`)
    // and lets QCA6595 finish TLV firmware download + `bluetoothd` + `Adapter1.Powered=true` before `btd`/`qtcar-bluetooth`.
    if let Some(wake_pos) = out.find("power_wake") {
        let tail = &out[wake_pos..];
        let body_end = tail.find('\n').and_then(|nl| tail[nl..].find('}').map(|c| nl + c)).unwrap_or(tail.len());
        let wake_body = &tail[..body_end];
        if let Some(rel_sv) = wake_body.find("sv up qtcar-bluetooth") {
            let already_calls_power_on = wake_body[..rel_sv].contains("power_on");
            let abs_sv = wake_pos + rel_sv;
            let power_on_step = if already_calls_power_on {
                ""
            } else {
                "        rm -f /var/run/btd/bt-front 2>/dev/null || true;\n        power_on;\n"
            };
            let wake_replacement = format!(
                concat!(
                    "if [ -f /run/appstore/bt-type-bluez ] && [ -x {bin} ]; then\n",
                    "{power_on_step}",
                    "        {bin} --bt-post-wake >/dev/null 2>&1 || sv up qtcar-bluetooth;\n",
                    "    else\n",
                    "        sv up qtcar-bluetooth;\n",
                    "    fi"
                ),
                bin = CARPLAY_RUN_BIN,
                power_on_step = power_on_step
            );
            out.replace_range(abs_sv..abs_sv + "sv up qtcar-bluetooth".len(), &wake_replacement);
        }
    }

    Some(out)
}

/// Prepares a patched `bt-power-{mcu,tcu}` script on tmpfs (`0755`, `O_NOFOLLOW`) WITHOUT mounting
/// yet so it can be registered atomically alongside `bt-type-bluez` in `XPIN_IOC_ADD_EXCEPTIONS`.
fn prepare_bt_power_stage(target: &str, stage_path: &str, is_tcu: bool) -> bool {
    if !Path::new(target).exists() {
        return false;
    }
    if is_mountpoint(target) {
        let already_v117 = fs::read_to_string(target)
            .map(|s| s.contains("--bt-pre-off") && s.contains("--bt-post-wake"))
            .unwrap_or(false);
        if already_v117 {
            return Path::new(stage_path).exists();
        }
        let _ = run_cmd_quiet("/bin/umount", &["-l", target]);
        std::thread::sleep(Duration::from_millis(80));
    }
    let Ok(orig) = fs::read_to_string(target) else {
        return false;
    };
    let Some(patched) = patch_bt_power_script(&orig, is_tcu) else {
        return false;
    };
    let _ = fs::create_dir_all("/run/appstore");
    write_file_nofollow_mode(Path::new(stage_path), patched.as_bytes(), 0o755).is_ok()
}

fn bind_staged_bt_power(target: &str, stage_path: &str) {
    if !Path::new(target).exists() || !Path::new(stage_path).exists() || is_mountpoint(target) {
        return;
    }
    // Verify shell syntax of staged script before bind-mounting over stock bt-power-*
    let sh_bin = if Path::new("/bin/bash").exists() { "/bin/bash" } else { "/bin/sh" };
    if !run_cmd_quiet(sh_bin, &["-n", stage_path]) {
        return;
    }
    let _ = run_cmd_quiet("/bin/mount", &["--bind", stage_path, target])
        || run_cmd_quiet("mount", &["--bind", stage_path, target]);
}

fn stage_and_bind_one_bt_power(target: &str, stage_path: &str, is_tcu: bool) {
    if !Path::new(target).exists() {
        return;
    }
    if is_mountpoint(target) {
        let already_v117 = fs::read_to_string(target)
            .map(|s| s.contains("--bt-pre-off") && s.contains("--bt-post-wake"))
            .unwrap_or(false);
        if already_v117 {
            return;
        }
    }
    if prepare_bt_power_stage(target, stage_path, is_tcu) {
        let xpin_ok = register_xpin_exceptions(&[BT_TYPE_STAGE_PATH, stage_path])
            || try_disable_xpin_enforce_fallback();
        if xpin_ok {
            bind_staged_bt_power(target, stage_path);
        }
    }
}

fn stage_and_bind_bt_power_scripts() {
    stage_and_bind_one_bt_power("/usr/bin/bt-power-mcu", BT_POWER_MCU_STAGE_PATH, false);
    stage_and_bind_one_bt_power("/usr/bin/bt-power-tcu", BT_POWER_TCU_STAGE_PATH, true);
}

/// Checks whether the vehicle firmware's `/etc/sv/btd/run` (and `/usr/local/bin/bt-common`)
/// understands `bluez-*` subtype tokens (`bluez-qca`, `bluez-tcu`, `bluez-bcm`).
/// On 2025.x firmwares where `/etc/sv/btd/run` only handles exact `bluez)`, overriding `bt-type`
/// to `bluez-qca` would fall into `*) -> btd stack-lgit` and break car Bluetooth.
fn firmware_supports_bluez_subtypes() -> bool {
    if Path::new("/etc/sv/btd/run").exists() {
        return fs::read_to_string("/etc/sv/btd/run")
            .map(|txt| txt.contains("bluez-") || txt.contains("bluez*"))
            .unwrap_or(false);
    }
    fs::read_to_string("/usr/local/bin/bt-common")
        .map(|txt| txt.contains("bluez-") || txt.contains("bluez*"))
        .unwrap_or(false)
}

fn is_native_bluez_supported(tesla_bt_type: &str) -> bool {
    if tesla_bt_type.starts_with("bluez-") {
        return true;
    }
    if tesla_bt_type == "bluez" {
        return !list_uart_hci_adapters().is_empty();
    }
    if tesla_bt_type == "qca"
        || tesla_bt_type == "qca-tcu"
        || Path::new("/sys/bus/platform/devices/BTQC6595:00").exists()
    {
        return firmware_supports_bluez_subtypes();
    }
    false
}

pub fn is_native_front_bluez() -> bool {
    let val = Command::new("/usr/bin/bt-type")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            let s = String::from_utf8_lossy(&o.stdout);
            let t = s.trim();
            t == "bluez" || t.starts_with("bluez-")
        })
        .unwrap_or(false);
    NATIVE_FRONT_BLUEZ_CACHED.store(val, Ordering::Release);
    val
}

fn front_adapter() -> Option<String> {
    let name = fs::read_to_string("/var/run/btd/bt-front").ok()?;
    let number: u32 = name.trim().strip_prefix("hci")?.parse().ok()?;
    Some(format!("/org/bluez/hci{number}"))
}

fn read_bluez_adapter_alias_sync() -> Option<String> {
    let sock = system_dbus_socket_path()?;
    let adapter_path = front_adapter().unwrap_or_else(|| "/org/bluez/hci0".to_owned());
    let out = Command::new("/usr/bin/dbus-send")
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={sock}"))
        .args([
            "--system",
            "--reply-timeout=2000",
            "--dest=org.bluez",
            "--type=method_call",
            "--print-reply",
            &adapter_path,
            "org.freedesktop.DBus.Properties.Get",
            "string:org.bluez.Adapter1",
            "string:Alias",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let txt = String::from_utf8_lossy(&out.stdout);
    for line in txt.lines() {
        if let Some(idx) = line.find("string \"") {
            let rest = &line[idx + 8..];
            if let Some(end) = rest.rfind('"') {
                let alias = rest[..end].trim();
                if !alias.is_empty() {
                    return Some(alias.to_owned());
                }
            }
        }
    }
    None
}

fn first_bluez_adapter_path_sync() -> Option<String> {
    let sock = system_dbus_socket_path()?;
    let out = Command::new("/usr/bin/dbus-send")
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={sock}"))
        .args([
            "--system",
            "--reply-timeout=2000",
            "--dest=org.bluez",
            "--type=method_call",
            "--print-reply",
            "/",
            "org.freedesktop.DBus.ObjectManager.GetManagedObjects",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let txt = String::from_utf8_lossy(&out.stdout);
    if !txt.contains("org.bluez.Adapter1") {
        return None;
    }
    if let Some(front) = front_adapter() {
        if txt.contains(&format!("\"{front}\"")) {
            return Some(front);
        }
    }
    for line in txt.lines() {
        if let Some(idx) = line.find("object path \"/org/bluez/hci") {
            let rest = &line[idx + 13..];
            if let Some(end) = rest.find('"') {
                let candidate = &rest[..end];
                if !candidate.contains("/dev_") {
                    return Some(candidate.to_owned());
                }
            }
        }
    }
    front_adapter().or_else(|| Some("/org/bluez/hci0".to_owned()))
}

fn has_bluez_adapter_sync() -> bool {
    first_bluez_adapter_path_sync().is_some()
}

/// Checks whether a BlueZ `org.bluez.Adapter1` is exported on system D-Bus and reads
/// `(has_adapter, powered, discoverable, class_of_device)`.
pub fn check_bluez_adapter_state_sync() -> (bool, bool, bool, Option<u32>) {
    let Some(sock) = system_dbus_socket_path() else {
        return (false, false, false, None);
    };
    let Some(adapter_path) = first_bluez_adapter_path_sync() else {
        return (false, false, false, None);
    };
    let Ok(out) = Command::new("/usr/bin/dbus-send")
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={sock}"))
        .args([
            "--system",
            "--reply-timeout=2000",
            "--dest=org.bluez",
            "--type=method_call",
            "--print-reply",
            &adapter_path,
            "org.freedesktop.DBus.Properties.GetAll",
            "string:org.bluez.Adapter1",
        ])
        .output()
    else {
        return (true, false, false, None);
    };
    if !out.status.success() {
        return (true, false, false, None);
    }
    let txt = String::from_utf8_lossy(&out.stdout);
    let mut powered = false;
    let mut discoverable = false;
    let mut class_val = None;
    let lines: Vec<&str> = txt.lines().collect();
    for i in 0..lines.len() {
        let cur = lines[i].trim();
        let next = lines.get(i + 1).map(|s| s.trim()).unwrap_or("");
        if cur == "string \"Powered\"" {
            powered = next.contains("boolean true");
        } else if cur == "string \"Discoverable\"" {
            discoverable = next.contains("boolean true");
        } else if cur == "string \"Class\"" {
            if let Some(num_s) = next.split_whitespace().last() {
                if let Ok(v) = num_s.parse::<u32>() {
                    class_val = Some(v);
                }
            }
        }
    }
    (true, powered, discoverable, class_val)
}

/// Checks whether a BlueZ `org.bluez.Adapter1` is exported on system D-Bus and whether `Powered == true`.
pub fn check_bluez_adapter_powered_sync() -> (bool, bool) {
    let (has_adapter, powered, _, _) = check_bluez_adapter_state_sync();
    (has_adapter, powered)
}

fn dbus_set_adapter_prop(sock: &str, adapter_path: &str, prop: &str, typed_val: &str) {
    let _ = Command::new("/usr/bin/dbus-send")
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={sock}"))
        .args([
            "--system",
            "--reply-timeout=2000",
            "--dest=org.bluez",
            "--type=method_call",
            "--print-reply",
            adapter_path,
            "org.freedesktop.DBus.Properties.Set",
            "string:org.bluez.Adapter1",
            &format!("string:{prop}"),
            typed_val,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Ensures the active BlueZ adapter is powered ON, set to Car Audio class (`0x..0420`),
/// and toggles bounded `Discoverable` (`DiscoverableTimeout = 180s`) so iOS
/// `Settings -> General -> CarPlay -> Available Cars` can discover and pair while the
/// CarPlay Waiting Card or explicit discovery window is active.
pub fn set_bluez_discoverable_sync(discoverable: bool) -> bool {
    let Some(sock) = system_dbus_socket_path() else {
        return false;
    };
    let Some(adapter_path) = first_bluez_adapter_path_sync() else {
        return false;
    };
    if let Some(hci_name) = adapter_path.rsplit('/').next() {
        if let Some(idx) = hci_index(hci_name) {
            hci_dev_set_up(idx, true);
        }
    }
    dbus_set_adapter_prop(sock, &adapter_path, "Powered", "variant:boolean:true");
    if let Some(idx) = adapter_path.rsplit('/').next().and_then(hci_index) {
        if idx >= 0 && idx <= u16::MAX as libc::c_int {
            let _ = set_hci_car_audio_class(idx as u16);
        }
    }
    dbus_set_adapter_prop(sock, &adapter_path, "PairableTimeout", "variant:uint32:0");
    dbus_set_adapter_prop(sock, &adapter_path, "Pairable", "variant:boolean:true");
    dbus_set_adapter_prop(sock, &adapter_path, "DiscoverableTimeout", "variant:uint32:180");
    dbus_set_adapter_prop(
        sock,
        &adapter_path,
        "Discoverable",
        if discoverable {
            "variant:boolean:true"
        } else {
            "variant:boolean:false"
        },
    );
    // For isolated USB Bluetooth dongles (not sharing Tesla's native btd adapter), give a clear
    // CarPlay name instead of generic "BlueZ 5.77" / "Linux". Never rename Tesla's native adapter.
    if !is_native_front_bluez() {
        let alias = read_bluez_adapter_alias_sync().unwrap_or_default();
        let low = alias.to_ascii_lowercase();
        if alias.is_empty() || low.starts_with("bluez") || low.starts_with("linux") || low == "infoz" {
            dbus_set_adapter_prop(sock, &adapter_path, "Alias", "variant:string:PlaidBox CarPlay");
        }
    }
    let (_, powered, now_disc, _) = check_bluez_adapter_state_sync();
    powered && (!discoverable || now_disc)
}

/// Ensures the active BlueZ adapter is powered ON (`HCIDEVUP` + D-Bus `Powered=true` + `Pairable=true`).
pub fn ensure_bluez_adapter_powered_sync() -> bool {
    let (has_adapter, powered, _, _) = check_bluez_adapter_state_sync();
    if !has_adapter {
        return false;
    }
    if powered {
        if let Some(adapter_path) = first_bluez_adapter_path_sync() {
            if let Some(idx) = adapter_path.rsplit('/').next().and_then(hci_index) {
                if idx >= 0 && idx <= u16::MAX as libc::c_int {
                    let _ = set_hci_car_audio_class(idx as u16);
                }
            }
        }
        return true;
    }
    let Some(sock) = system_dbus_socket_path() else {
        return false;
    };
    let Some(adapter_path) = first_bluez_adapter_path_sync() else {
        return false;
    };
    if let Some(hci_name) = adapter_path.rsplit('/').next() {
        if let Some(idx) = hci_index(hci_name) {
            hci_dev_set_up(idx, true);
        }
    }
    dbus_set_adapter_prop(sock, &adapter_path, "Powered", "variant:boolean:true");
    dbus_set_adapter_prop(sock, &adapter_path, "PairableTimeout", "variant:uint32:0");
    dbus_set_adapter_prop(sock, &adapter_path, "Pairable", "variant:boolean:true");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
        let (_, now_powered) = check_bluez_adapter_powered_sync();
        if now_powered {
            if let Some(idx) = adapter_path.rsplit('/').next().and_then(hci_index) {
                if idx >= 0 && idx <= u16::MAX as libc::c_int {
                    let _ = set_hci_car_audio_class(idx as u16);
                }
            }
            return true;
        }
    }
    false
}

/// Starts all companion BlueZ runit services that `cli_bt_pre_off` / `safe_detach_hci_while_powered`
/// stopped so PBAP contacts sync (`obexd`), `btd-helper`, and `dbus-session-btd` never stay down.
fn restore_bluez_companion_services() {
    for svc in ["btd-helper", "dbus-session-btd", "obexd"] {
        if Path::new(&format!("/etc/sv/{svc}")).exists() {
            let _ = run_sv(&["up", svc]);
        }
    }
}

fn run_cmd_quiet(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn probe_tesla_wireless() -> TeslaWirelessProbe {
    let tesla_bt_type = Command::new("/usr/bin/bt-type")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());

    let oem_btd_running = fs::read_dir("/proc")
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            fs::read_to_string(e.path().join("comm"))
                .map(|c| c.trim() == "btd")
                .unwrap_or(false)
        });

    let mut hci_adapters = Vec::new();
    if let Ok(rd) = fs::read_dir("/sys/class/bluetooth") {
        for e in rd.flatten() {
            if let Some(name) = e.file_name().to_str() {
                if name.starts_with("hci") {
                    hci_adapters.push(name.to_owned());
                }
            }
        }
    }
    hci_adapters.sort();

    let mut serial_bt_ttys = Vec::new();
    if let Ok(rd) = fs::read_dir("/dev") {
        for e in rd.flatten() {
            if let Some(name) = e.file_name().to_str() {
                if name.starts_with("ttyACM") || name.starts_with("ttyUSB") {
                    serial_bt_ttys.push(format!("/dev/{name}"));
                }
            }
        }
    }
    serial_bt_ttys.sort();

    let (wlan_iface, wlan_ip) = detect_wlan_interface();
    let wlan_ssid = wlan_iface.as_deref().and_then(detect_wlan_ssid);
    let wlan_has_saved_passphrase = wlan_ssid
        .as_deref()
        .and_then(read_connman_wifi_credentials)
        .is_some_and(|(pw, _)| !pw.is_empty());
    let bluez_dbus_ready = check_bluez_dbus_sync();
    let (_, bluez_adapter_powered, bluez_discoverable, adapter_class) = if bluez_dbus_ready {
        check_bluez_adapter_state_sync()
    } else {
        (false, false, false, None)
    };
    let native_bluez_supported = is_native_bluez_supported(&tesla_bt_type);
    let is_front_bluez = tesla_bt_type == "bluez" || tesla_bt_type.starts_with("bluez-");
    NATIVE_FRONT_BLUEZ_CACHED.store(is_front_bluez, Ordering::Release);
    let native_bluez_active = is_front_bluez && !hci_adapters.is_empty();
    let native_bluez_overridden = has_native_bluez_bind_mounts();
    let switching = is_native_bt_switching();
    let adapter_alias = if bluez_dbus_ready {
        read_bluez_adapter_alias_sync()
    } else {
        None
    };
    let vhci_available = Path::new("/dev/vhci").exists();
    let usb_bt_dongles = detect_usb_bt_dongles();

    let summary_zh = if switching {
        "正在切换原车蓝牙栈并初始化控制器，请稍候（约 6~10 秒）...".to_owned()
    } else if native_bluez_active && bluez_dbus_ready {
        let alias_desc = adapter_alias
            .as_deref()
            .map(|a| format!("，车机蓝牙名「{a}」"))
            .unwrap_or_default();
        format!(
            "原车蓝牙零外设无线模式已就绪 ({} / {}{alias_desc})：在特斯拉蓝牙界面连接 iPhone 并让车机连上手机热点即可自动无线 CarPlay",
            tesla_bt_type,
            hci_adapters.join(",")
        )
    } else if bluez_dbus_ready && !hci_adapters.is_empty() {
        format!(
            "无线蓝牙引导已就绪：内核 {} + BlueZ 在线（完全隔离，不干扰原车 {} 电话钥匙与音响）",
            hci_adapters.join(","),
            tesla_bt_type
        )
    } else if !hci_adapters.is_empty() {
        format!(
            "检测到内核蓝牙 ({})，点击「启动隔离蓝牙引导」即可激活无线 CarPlay（不干扰原车 {} 蓝牙）",
            hci_adapters.join(","),
            tesla_bt_type
        )
    } else if !usb_bt_dongles.is_empty() && vhci_available {
        format!(
            "检测到免驱 USB 蓝牙接收器 ({})，内置 /dev/vhci 桥接可用，点击「启动隔离蓝牙引导」即可开启无线 CarPlay",
            usb_bt_dongles.join(",")
        )
    } else if native_bluez_supported {
        format!(
            "当前原车蓝牙为 {}，支持【一键开启原车蓝牙零外设无线模式】（切换特斯拉内置 BlueZ，无需买 USB 蓝牙棒，内存无损挂载可随时一键恢复）；也可插 USB 蓝牙棒或用数据线直连",
            tesla_bt_type
        )
    } else if !serial_bt_ttys.is_empty() {
        format!(
            "检测到串口外设 ({})，可尝试挂载 H4 蓝牙引导；或使用局域网桥接模式",
            serial_bt_ttys.join(",")
        )
    } else {
        format!(
            "原车蓝牙 ({}) 专供电话钥匙与原车通话；苹果无线 CarPlay 需蓝牙 RFCOMM 握手（手套箱插免驱 USB 蓝牙接收器即可由内置 /dev/vhci 自动激活无线，或使用局域网桥接）",
            tesla_bt_type
        )
    };

    TeslaWirelessProbe {
        tesla_bt_type,
        oem_btd_running,
        bluez_dbus_ready,
        bluez_adapter_powered,
        bluez_discoverable,
        native_bluez_supported,
        native_bluez_active,
        native_bluez_overridden,
        switching,
        adapter_alias,
        adapter_class,
        vhci_available,
        hci_adapters,
        usb_bt_dongles,
        serial_bt_ttys,
        wlan_iface,
        wlan_ip,
        wlan_ssid,
        wlan_has_saved_passphrase,
        summary_zh,
    }
}

fn rollback_native_bluez_inner() -> Result<(), String> {
    let is_tcu = is_tcu_bt_platform();
    let detach_res = if is_tcu {
        // On TCU (`qca-tcu`/`bluez-tcu`), NEVER `bt-power cycle` or stop `qtcar-bluetooth`
        // before unmounting; unmounting `/usr/bin/bt-type` and restarting `btd` cleanly restores
        // OEM Synergy without wiping the warm QCA7605 RAM patch.
        let _ = run_sv(&["stop", "btd"]);
        Ok(())
    } else {
        safe_detach_hci_while_powered()
    };

    for target in ["/usr/bin/bt-power-mcu", "/usr/bin/bt-power-tcu", "/usr/bin/bt-type"] {
        for _ in 0..5 {
            if !is_mountpoint(target) {
                break;
            }
            let _ = run_cmd_quiet("/bin/umount", &["-l", target]);
            std::thread::sleep(Duration::from_millis(120));
        }
    }
    let _ = fs::remove_file("/var/run/btd/bt-front");
    let _ = fs::remove_file(BT_TYPE_STAGE_PATH);
    let _ = fs::remove_file(BT_POWER_MCU_STAGE_PATH);
    let _ = fs::remove_file(BT_POWER_TCU_STAGE_PATH);
    let _ = fs::remove_file(BT_S3_SUSPENDED_FLAG);
    restore_tcu_helpers_apparmor_profiles();
    let _ = restore_synergy_bt_store_in(Path::new(BT_FRONT_STORE_DIR));

    if is_tcu {
        let _ = run_sv(&["restart", "btd"]);
        let _ = run_sv(&["restart", "qtcar-bluetooth"]);
    } else if detach_res.is_ok() {
        let _ = run_bt_power_with_retry("cycle", Duration::from_secs(12));
        let _ = run_sv(&["start", "qtcar-bluetooth"]);
    }
    detach_res
}

fn bring_up_native_bluez_locked(force_cycle: bool) -> Result<String, String> {
    let pre = probe_tesla_wireless();
    if !pre.native_bluez_supported {
        if pre.tesla_bt_type.eq_ignore_ascii_case("bcm") {
            return Err(
                "Intel 车型原车博通 (bcm) 蓝牙不支持免外设接管：请直接使用手套箱有线连接，或插入免驱 CSR8510 USB 蓝牙适配器开启无线 CarPlay".to_owned()
            );
        }
        return Err(format!(
            "当前车机蓝牙类型 ({}) 不支持内置 BlueZ 零外设切换，请使用手套箱数据线直连或外接免驱 CSR8510 USB 蓝牙适配器",
            pre.tesla_bt_type
        ));
    }
    if !force_cycle
        && pre.native_bluez_active
        && pre.bluez_dbus_ready
        && has_bluez_adapter_sync()
        && ensure_bluez_adapter_powered_sync()
    {
        clear_bluez_service_allow_list_if_needed_sync();
        stage_and_bind_bt_power_scripts();
        let alias = pre
            .adapter_alias
            .map(|a| format!("（蓝牙名「{a}」）"))
            .unwrap_or_default();
        return Ok(format!(
            "原车蓝牙零外设无线模式已就绪 ({}){alias}",
            pre.tesla_bt_type
        ));
    }

    // Never bind-mount `bluez-qca`/`bluez-bcm` over `/usr/bin/bt-type` on firmwares whose
    // `/etc/sv/btd/run` only understands exact `bluez)` (2025.x stock BlueZ cars) — doing so
    // would send `btd` into `*) -> btd stack-lgit`!
    let stock_already_bluez = pre.tesla_bt_type == "bluez" && !is_bt_type_bind_mounted();
    let need_bt_type_override = !stock_already_bluez && firmware_supports_bluez_subtypes();
    if !stock_already_bluez && !need_bt_type_override {
        return Err(format!(
            "当前固件 ({}) 不支持内置 BlueZ 覆写，跳过切栈以保护原车蓝牙",
            pre.tesla_bt_type
        ));
    }

    let target = if stock_already_bluez {
        "bluez"
    } else {
        match determine_native_bluez_target(&pre.tesla_bt_type) {
            Some(t) => t,
            None => {
                return Err(format!(
                    "无法识别原车蓝牙目标栈 ({})，跳过切栈以保护原车蓝牙",
                    pre.tesla_bt_type
                ));
            }
        }
    };
    let is_tcu_target = target == "bluez-tcu";

    if need_bt_type_override && !front_bt_target_files_present(target) {
        return Err(format!(
            "当前固件缺少 {target} 所需系统组件，跳过切栈以保护原车蓝牙"
        ));
    }

    if need_bt_type_override {
        let _ = fs::create_dir_all("/run/appstore");
        // Zero-dependency bt-type override script: never invokes external binaries inside sandboxed btd/btattach
        let script = format!("#!/bin/sh\necho {target}\n");
        write_file_nofollow_mode(Path::new(BT_TYPE_STAGE_PATH), script.as_bytes(), 0o755)
            .map_err(|e| format!("写入内存蓝牙切换脚本失败: {e}"))?;

        // Stage bt-power-{mcu,tcu} scripts BEFORE calling `register_xpin_exceptions` so all staged
        // executables are registered together in a single XPin exceptions list before any bind mount.
        let _ = prepare_bt_power_stage("/usr/bin/bt-power-mcu", BT_POWER_MCU_STAGE_PATH, false);
        let _ = prepare_bt_power_stage("/usr/bin/bt-power-tcu", BT_POWER_TCU_STAGE_PATH, true);

        let _ = register_xpin_exceptions(&[
            BT_TYPE_STAGE_PATH,
            BT_POWER_MCU_STAGE_PATH,
            BT_POWER_TCU_STAGE_PATH,
        ]);

        if !is_bt_type_bind_mounted() {
            let mounted = run_cmd_quiet("/bin/mount", &["--bind", BT_TYPE_STAGE_PATH, "/usr/bin/bt-type"])
                || run_cmd_quiet("mount", &["--bind", BT_TYPE_STAGE_PATH, "/usr/bin/bt-type"]);
            if !mounted {
                let _ = fs::remove_file(BT_TYPE_STAGE_PATH);
                let _ = fs::remove_file(BT_POWER_MCU_STAGE_PATH);
                let _ = fs::remove_file(BT_POWER_TCU_STAGE_PATH);
                let _ = fs::remove_file(BT_XPIN_LIST_PATH);
                return Err("内存挂载 /usr/bin/bt-type 失败（原厂蓝牙未受影响）".to_owned());
            }
        }

        // Verify `/usr/bin/bt-type` actually executes and returns `target` under kernel XPin!
        let mut live_type = read_live_bt_type();
        if live_type != target {
            let _ = try_disable_xpin_enforce_fallback();
            live_type = read_live_bt_type();
        }
        if live_type != target {
            for _ in 0..5 {
                if !is_mountpoint("/usr/bin/bt-type") {
                    break;
                }
                let _ = run_cmd_quiet("/bin/umount", &["-l", "/usr/bin/bt-type"]);
                std::thread::sleep(Duration::from_millis(80));
            }
            let _ = fs::remove_file(BT_TYPE_STAGE_PATH);
            let _ = fs::remove_file(BT_POWER_MCU_STAGE_PATH);
            let _ = fs::remove_file(BT_POWER_TCU_STAGE_PATH);
            let _ = fs::remove_file(BT_XPIN_LIST_PATH);
            return Err(format!(
                "挂载 /usr/bin/bt-type 后 XPin 拦截生效（实际输出「{live_type}」，期望「{target}」），已安全撤销未触碰原车蓝牙"
            ));
        }

        // On `bluez-tcu` ONLY, set the 4 TCU helper profiles to complain mode AFTER confirming XPin
        // & bind-mount succeeded. NEVER replace btd, bluetoothd, btd-helper, or obexd AppArmor profiles!
        if is_tcu_target && !ensure_tcu_helpers_apparmor_complain() {
            let _ = rollback_native_bluez_inner();
            return Err("TCU 蓝牙辅助程序 AppArmor complain 策略加载失败，已回滚恢复原厂蓝牙".to_owned());
        }
    }

    if is_tcu_target {
        // Branch A: `bluez-tcu` (Model 3 Highland / Juniper / Y L with TCU0001:00)
        // 1. NEVER call `bt-power cycle` (wipes warm QCA7605 RAM patch 0x4d41 while TCU btattach uses plain H4!)
        // 2. Keep `qtcar-bluetooth` running so it follows `btd` owner change smoothly
        // 3. Stop `btd` -> park Synergy `bt_devices.xml` (stays parked while in bluez-tcu!) -> bind `bt-power-tcu` -> start `btd`!
        let _ = run_sv(&["stop", "btd"]);
        let _ = fs::remove_file("/var/run/btd/bt-front");
        let _ = fs::remove_file(BT_S3_SUSPENDED_FLAG);
        if !park_synergy_bt_store_in(Path::new(BT_FRONT_STORE_DIR)) {
            let _ = rollback_native_bluez_inner();
            return Err("保护原车 Synergy 蓝牙配对库 (/var/lib/btd/bt_devices.xml) 失败，已回滚恢复原厂蓝牙".to_owned());
        }
        if need_bt_type_override {
            bind_staged_bt_power("/usr/bin/bt-power-tcu", BT_POWER_TCU_STAGE_PATH);
        }

        let _ = run_sv(&["start", "btd"]);

        let mut found_hci: Option<String> = None;
        let mut adapter_ready = false;
        for step in 0..60 {
            let list = list_front_hci_adapters_in(
                Path::new("/sys/class/bluetooth"),
                Path::new("/var/run/btd/bt-front"),
                true,
            );
            if let Some(first) = list.into_iter().next() {
                found_hci = Some(first);
            }
            if found_hci.is_some() && check_bluez_dbus_sync() && has_bluez_adapter_sync() {
                adapter_ready = true;
                break;
            }
            if step == 16 && found_hci.is_some() && !check_bluez_dbus_sync() {
                let _ = run_sv(&["start", "bluetoothd"]);
            }
            std::thread::sleep(Duration::from_millis(250));
        }

        if !adapter_ready {
            let _ = rollback_native_bluez_inner();
            return Err(format!(
                "TCU 原车蓝牙 ({target}) 15 秒内未完成 BlueZ 接管（hci={:?}，已自动回滚恢复原厂蓝牙）",
                found_hci
            ));
        }

        let _ = ensure_bluez_adapter_powered_sync();
        clear_bluez_service_allow_list_if_needed_sync();
        restore_bluez_companion_services();
        let _ = run_sv(&["start", "qtcar-bluetooth"]);

        let post = probe_tesla_wireless();
        let hci_name = found_hci.unwrap_or_else(|| "hci0".to_owned());
        let alias_note = post
            .adapter_alias
            .as_deref()
            .map(|a| format!("，车机蓝牙名「{a}」"))
            .unwrap_or_default();
        return Ok(format!(
            "已开启 TCU 原车蓝牙零外设无线模式 ({} / {hci_name}{alias_note})，请在特斯拉原厂蓝牙菜单或 iPhone CarPlay 车载配对连接",
            post.tesla_bt_type
        ));
    }

    // Branch B: Direct-UART `bluez-qca` (`BTQC6595:00`) or stock `bluez`
    // Safely detach any existing UART hci0 while powered ON before power-cycling QCA6595.
    if let Err(e) = safe_detach_hci_while_powered() {
        let _ = rollback_native_bluez_inner();
        return Err(e);
    }

    let _ = fs::remove_file("/var/run/btd/bt-front");
    let _ = fs::remove_file(BT_S3_SUSPENDED_FLAG);
    if !park_synergy_bt_store_in(Path::new(BT_FRONT_STORE_DIR)) {
        let _ = rollback_native_bluez_inner();
        return Err("保护原车 Synergy 蓝牙配对库 (/var/lib/btd/bt_devices.xml) 失败，已回滚恢复原厂蓝牙".to_owned());
    }
    if need_bt_type_override {
        bind_staged_bt_power("/usr/bin/bt-power-mcu", BT_POWER_MCU_STAGE_PATH);
        bind_staged_bt_power("/usr/bin/bt-power-tcu", BT_POWER_TCU_STAGE_PATH);
    }

    let _ = run_bt_power_with_retry("cycle", Duration::from_secs(12));

    let mut found_hci: Option<String> = None;
    for step in 0..60 {
        if step == 10 && found_hci.is_none() {
            // Ensure btd/btattach gets nudged on firmwares where bt-power cycle alone does not start btd
            let _ = run_sv(&["up", "btd"]);
        }
        let list = list_uart_hci_adapters();
        if let Some(first) = list.into_iter().next() {
            found_hci = Some(first.clone());
            let front_ok = fs::read_to_string("/var/run/btd/bt-front")
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if front_ok {
                break;
            }
            if step >= 12 {
                let _ = fs::create_dir_all("/var/run/btd");
                let _ = fs::write("/var/run/btd/bt-front", format!("{first}\n"));
                let _ = run_cmd_quiet("/bin/chown", &["bt:bt", "/var/run/btd/bt-front"]);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    let Some(hci_name) = found_hci else {
        let _ = rollback_native_bluez_inner();
        return Err("原车蓝牙芯片未能在 15 秒内切换至 HCI/BlueZ（已自动回滚恢复原厂蓝牙）".to_owned());
    };

    // Wait for kernel `qca_setup` (gnbtfw20.tlv + gnnv20.bin UART firmware download, ~1.3s)
    // to finish undisturbed before starting `bluetoothd` and `qtcar-bluetooth`.
    std::thread::sleep(Duration::from_millis(2200));

    let _ = run_sv(&["start", "bluetoothd"]);

    let mut adapter_ready = false;
    for _ in 0..48 {
        std::thread::sleep(Duration::from_millis(250));
        if check_bluez_dbus_sync() && has_bluez_adapter_sync() {
            adapter_ready = true;
            break;
        }
    }

    if !adapter_ready {
        let _ = rollback_native_bluez_inner();
        return Err("BlueZ D-Bus 适配器启动超时（已自动回滚恢复原厂蓝牙）".to_owned());
    }

    let _ = ensure_bluez_adapter_powered_sync();
    clear_bluez_service_allow_list_if_needed_sync();
    restore_bluez_companion_services();
    let _ = run_sv(&["up", "btd"]);
    let _ = run_sv(&["start", "qtcar-bluetooth"]);

    let post = probe_tesla_wireless();
    let alias_note = post
        .adapter_alias
        .as_deref()
        .map(|a| format!("，车机蓝牙名「{a}」"))
        .unwrap_or_default();
    Ok(format!(
        "已开启原车蓝牙零外设无线模式 ({} / {hci_name}{alias_note})，请在特斯拉原厂蓝牙菜单配对并连接 iPhone",
        post.tesla_bt_type
    ))
}

/// Switches Tesla's front Bluetooth backend between OEM Synergy (`qca` / `qca-tcu`)
/// and Tesla's built-in BlueZ stack (`bluez-qca` / `bluez-tcu`) via a RAM-only
/// `mount --bind` over `/usr/bin/bt-type`. Zero rootfs disk writes; 100% reversible
/// at runtime or automatically on reboot.
pub fn set_native_bluez_mode(enable: bool) -> Result<String, String> {
    let _guard = NATIVE_BT_SWITCH_LOCK.lock();
    let _switching = SwitchingGuard::enter();

    if !enable {
        rollback_native_bluez_inner()?;
        std::thread::sleep(Duration::from_secs(2));
        if has_native_bluez_bind_mounts() {
            return Err("卸载原车蓝牙内存挂载失败，重启车机即可完全还原".to_owned());
        }
        return Ok("已恢复特斯拉原厂蓝牙栈（电话钥匙与原车配对库已还原）".to_owned());
    }

    bring_up_native_bluez_locked(false)
}

/// Post-S3 Bluetooth self-heal: verifies BlueZ D-Bus + Adapter1 Powered + OEM `btd`/`qtcar-bluetooth`.
/// Waits for any in-flight `40-bluetooth resume` (`bt-power wake`) to finish first, and if the adapter
/// is still missing or unpowered (even if stale sysfs `hci0` exists), runs a clean recovery cycle.
pub fn heal_native_bluez_after_s3() -> Result<String, String> {
    let _guard = NATIVE_BT_SWITCH_LOCK.lock();
    let _switching = SwitchingGuard::enter();
    wait_bt_power_unlocked(Duration::from_secs(20));

    let probe = probe_tesla_wireless();
    if !probe.native_bluez_supported {
        return Ok("当前车机未启用内置 BlueZ 覆写，跳过 S3 蓝牙自愈".to_owned());
    }
    if firmware_supports_bluez_subtypes() && is_bt_type_bind_mounted() {
        stage_and_bind_bt_power_scripts();
    }
    if probe.native_bluez_active
        && probe.bluez_dbus_ready
        && ensure_bluez_adapter_powered_sync()
    {
        restore_bluez_companion_services();
        let _ = run_sv(&["up", "btd"]);
        let _ = run_sv(&["start", "qtcar-bluetooth"]);
        return Ok(format!(
            "S3 休眠唤醒后原车蓝牙 ({}) 状态正常并已确认上电",
            probe.tesla_bt_type
        ));
    }

    bring_up_native_bluez_locked(true)
}

/// Synchronous CLI hook called by patched `/usr/bin/bt-power-mcu` & `/usr/bin/bt-power-tcu`
/// right before cutting chip power (`BMP-BT-REG-ON 0` or `bttcuctl STOP_REQ`).
/// Runs while `/usr/bin/bt-power` holds `flock 200`, so MUST NEVER invoke `/usr/bin/bt-power`.
pub fn cli_bt_pre_off(reason: &str) -> i32 {
    if reason == "sleep" {
        let _ = fs::create_dir_all("/run/appstore");
        let mono = clock_monotonic_secs();
        let _ = fs::write(BT_S3_SUSPENDED_FLAG, format!("mono={mono}\n"));
    }
    let _ = run_sv(&[
        "force-stop",
        "qtcar-bluetooth",
        "btd",
        "obexd",
        "dbus-session-btd",
        "btd-helper",
        "bluetoothd",
    ]);

    let uart_hcis = list_uart_hci_adapters();
    if !uart_hcis.is_empty() {
        let hs = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI) };
        if hs >= 0 {
            for name in &uart_hcis {
                if let Some(idx) = hci_index(name) {
                    let _ = unsafe { libc::ioctl(hs, HCIDEVDOWN, idx as libc::c_ulong) };
                }
            }
            unsafe { libc::close(hs) };
        }
        std::thread::sleep(Duration::from_millis(180));
    }
    let _ = run_sv(&["force-stop", "btattach"]);

    for step in 0..12 {
        let remaining = list_uart_hci_adapters();
        if remaining.is_empty() {
            break;
        }
        if step >= 2 && !is_proc_running("btattach") && all_uart_hcis_down(&remaining) {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = fs::remove_file("/var/run/btd/bt-front");
    0
}

/// Synchronous CLI hook called by patched `power_wake()` right after native `power_on` completes.
/// Bounded to <= 14s total wall time so `/var/run/bt-power` `flock 200` can never hang.
pub fn cli_bt_post_wake() -> i32 {
    let hard_deadline = Instant::now() + Duration::from_secs(14);
    let _ = park_synergy_bt_store_in(Path::new(BT_FRONT_STORE_DIR));

    if is_tcu_bt_platform() {
        // On TCU (`bluez-tcu`), `btd` is what spawns `btattach` on `/dev/ttyBtTcu` -> PTY `hci*`.
        // Start `btd` FIRST while Synergy XML is parked, then wait for PTY `hci*` + BlueZ D-Bus!
        let _ = run_sv(&["up", "btd"]);
        let mut step = 0u32;
        while Instant::now() < hard_deadline {
            let list = list_front_hci_adapters_in(
                Path::new("/sys/class/bluetooth"),
                Path::new("/var/run/btd/bt-front"),
                true,
            );
            if !list.is_empty() && check_bluez_dbus_sync() && has_bluez_adapter_sync() {
                let _ = ensure_bluez_adapter_powered_sync();
                clear_bluez_service_allow_list_if_needed_sync();
                break;
            }
            if step == 12 && !list.is_empty() && !check_bluez_dbus_sync() {
                let _ = run_sv(&["start", "bluetoothd"]);
            }
            step += 1;
            std::thread::sleep(Duration::from_millis(250));
        }
        restore_bluez_companion_services();
        let _ = run_sv(&["up", "qtcar-bluetooth"]);
    } else {
        let mut found_hci: Option<String> = None;
        let hci_deadline = Instant::now() + Duration::from_secs(7);
        let mut step = 0u32;
        while Instant::now() < hci_deadline && Instant::now() < hard_deadline {
            let list = list_uart_hci_adapters();
            if let Some(first) = list.into_iter().next() {
                found_hci = Some(first.clone());
                let front_ok = fs::read_to_string("/var/run/btd/bt-front")
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if front_ok {
                    break;
                }
                if step >= 8 {
                    let _ = fs::create_dir_all("/var/run/btd");
                    let _ = fs::write("/var/run/btd/bt-front", format!("{first}\n"));
                    let _ = run_cmd_quiet("/bin/chown", &["bt:bt", "/var/run/btd/bt-front"]);
                    break;
                }
            }
            step += 1;
            std::thread::sleep(Duration::from_millis(250));
        }

        if found_hci.is_some() && Instant::now() < hard_deadline {
            std::thread::sleep(Duration::from_millis(2200));
            let _ = run_sv(&["start", "bluetoothd"]);
            while Instant::now() < hard_deadline {
                std::thread::sleep(Duration::from_millis(250));
                if check_bluez_dbus_sync() && has_bluez_adapter_sync() {
                    break;
                }
            }
            if Instant::now() < hard_deadline {
                let _ = ensure_bluez_adapter_powered_sync();
                clear_bluez_service_allow_list_if_needed_sync();
            }
        }

        restore_bluez_companion_services();
        let _ = run_sv(&["up", "btd"]);
        let _ = run_sv(&["up", "qtcar-bluetooth"]);
    }

    let _ = fs::remove_file(BT_S3_SUSPENDED_FLAG);
    let _ = fs::create_dir_all("/run/appstore/services/carplay.native");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = fs::write(BT_WOKE_MARKER, format!("{now}\n"));
    0
}

/// Synchronous CLI hook for `helper.sh on-uninstall|disable` to cleanly restore stock OEM Bluetooth.
pub fn cli_bt_rollback() -> i32 {
    if is_bt_type_bind_mounted()
        || is_mountpoint("/usr/bin/bt-power-mcu")
        || is_mountpoint("/usr/bin/bt-power-tcu")
    {
        let _ = rollback_native_bluez_inner();
    } else {
        let _ = fs::remove_file(BT_S3_SUSPENDED_FLAG);
        restore_tcu_helpers_apparmor_profiles();
        let dir = Path::new(BT_FRONT_STORE_DIR);
        if dir.join(BT_FRONT_STORE_PARKED).exists() {
            let _ = run_sv(&["stop", "btd"]);
            let _ = restore_synergy_bt_store_in(dir);
            let _ = run_sv(&["start", "btd"]);
        }
    }
    0
}

fn read_usb_sys_attr(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name))
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

fn detect_usb_bt_dongles() -> Vec<String> {
    let Ok(rd) = fs::read_dir("/sys/bus/usb/devices") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        if !fname.as_bytes().first().is_some_and(|b| b.is_ascii_digit()) || fname.contains(':') {
            continue;
        }
        let p = entry.path();
        let vid = read_usb_sys_attr(&p, "idVendor");
        let pid = read_usb_sys_attr(&p, "idProduct");
        if vid.is_empty() || pid.is_empty() {
            continue;
        }
        if vid == "05ac" || (vid == "064b" && pid == "0007") || vid == "2c7c" || vid == "1d6b" {
            continue;
        }
        let dev_cls = read_usb_sys_attr(&p, "bDeviceClass");
        let mut is_bt = dev_cls == "e0";
        if !is_bt {
            if let Ok(sub) = fs::read_dir(&p) {
                for se in sub.flatten() {
                    let sname = se.file_name().to_string_lossy().to_string();
                    if sname.starts_with(&fname) && sname.contains(':') {
                        let sp = se.path();
                        if read_usb_sys_attr(&sp, "bInterfaceClass") == "e0"
                            && read_usb_sys_attr(&sp, "bInterfaceSubClass") == "01"
                            && read_usb_sys_attr(&sp, "bInterfaceProtocol") == "01"
                        {
                            is_bt = true;
                            break;
                        }
                    }
                }
            }
        }
        if is_bt {
            let busnum = read_usb_sys_attr(&p, "busnum");
            let devnum = read_usb_sys_attr(&p, "devnum");
            let key = if !busnum.is_empty() && !devnum.is_empty() {
                format!("{busnum}:{devnum}")
            } else {
                fname
            };
            out.push(format!("{vid}:{pid} ({key})"));
        }
    }
    out.sort();
    out
}

/// Userspace USB Bluetooth HCI (`0xE0/0x01/0x01`, e.g. CSR8510 `0a12:0001`) -> Linux `/dev/vhci` bridge.
/// Works on Tesla INFOZ OEM kernels where `hci_vhci.ko` is built-in without `btusb.ko`.
pub fn ensure_usb_vhci_bridge() -> Result<String, String> {
    if !Path::new("/dev/vhci").exists() {
        return Err("内核未提供 /dev/vhci".to_owned());
    }
    if VHCI_RUNNING.load(Ordering::Acquire) {
        return Ok("USB-BT /dev/vhci 桥接运行中".to_owned());
    }
    let host = cars_platform::usb_host().map_err(|e| format!("无法初始化 USB 主机: {e}"))?;
    let devs = host.devices().map_err(|e| format!("枚举 USB 设备失败: {e}"))?;

    let mut chosen = None;
    for d in devs {
        if d.vendor_id == 0x05ac
            || (d.vendor_id == 0x064b && d.product_id == 0x0007)
            || d.vendor_id == 0x2c7c
            || d.vendor_id == 0x1d6b
            || d.device_class == 0x09
        {
            continue;
        }
        let Ok(h) = host.open(&d) else { continue };
        let mut matched_if = None;
        if let Ok(cfgs) = h.configurations() {
            for c in cfgs {
                for iface in c.interfaces {
                    let is_hci = (iface.class == 0xe0 && iface.subclass == 0x01 && iface.protocol == 0x01)
                        || (d.device_class == 0xe0 && iface.number == 0 && iface.alternate_setting == 0);
                    if !is_hci {
                        continue;
                    }
                    let mut ep_evt = None;
                    let mut ep_acl_in = None;
                    let mut ep_acl_out = None;
                    for ep in iface.endpoints {
                        let xfer = ep.attributes & 0x03;
                        let is_in = (ep.address & 0x80) != 0;
                        if xfer == 0x03 && is_in && ep_evt.is_none() {
                            ep_evt = Some(ep.address);
                        } else if xfer == 0x02 && is_in && ep_acl_in.is_none() {
                            ep_acl_in = Some(ep.address);
                        } else if xfer == 0x02 && !is_in && ep_acl_out.is_none() {
                            ep_acl_out = Some(ep.address);
                        }
                    }
                    if let (Some(e), Some(bi), Some(bo)) = (ep_evt, ep_acl_in, ep_acl_out) {
                        matched_if = Some((iface.number, e, bi, bo));
                        break;
                    }
                }
                if matched_if.is_some() {
                    break;
                }
            }
        }
        if let Some((if_num, ep_evt, ep_acl_in, ep_acl_out)) = matched_if {
            chosen = Some((d, h, if_num, ep_evt, ep_acl_in, ep_acl_out));
            break;
        }
        h.close();
    }

    let Some((dinfo, dev, if_num, ep_evt, ep_acl_in, ep_acl_out)) = chosen else {
        return Err("未检测到标准 USB 蓝牙 HCI 接收器 (Class 0xE0/0x01/0x01)".to_owned());
    };

    let iface = dev
        .claim_interface(if_num)
        .map_err(|e| format!("占用 USB 蓝牙接口 #{if_num} 失败: {e}"))?;

    let vhci_path = b"/dev/vhci\0";
    let fd = unsafe { libc::open(vhci_path.as_ptr().cast(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        iface.release();
        dev.close();
        return Err(format!("打开 /dev/vhci 失败: {}", io::Error::last_os_error()));
    }

    // Create HCI_PRIMARY virtual controller immediately
    let create_cmd = [0xffu8, 0x00u8];
    let wn = unsafe { libc::write(fd, create_cmd.as_ptr().cast(), create_cmd.len()) };
    if wn != 2 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(fd) };
        iface.release();
        dev.close();
        return Err(format!("初始化 /dev/vhci 控制器失败: {err}"));
    }

    let shared_fd = Arc::new(unsafe { OwnedFd::from_raw_fd(fd) });
    let stop = Arc::new(AtomicBool::new(false));
    let vhci_idx = Arc::new(std::sync::atomic::AtomicI32::new(-1));
    VHCI_RUNNING.store(true, Ordering::Release);

    let stop_tx = stop.clone();
    let fd_tx = shared_fd.clone();
    let dev_tx = dev.clone();
    let iface_tx = iface.clone();
    let vhci_idx_tx = vhci_idx.clone();
    let _ = std::thread::Builder::new().name("vhci-tx".to_owned()).spawn(move || {
        let mut buf = [0u8; 2048];
        while !stop_tx.load(Ordering::Acquire) {
            let mut pfd = libc::pollfd {
                fd: fd_tx.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let pr = unsafe { libc::poll(&mut pfd, 1, 500) };
            if pr == 0 {
                continue;
            }
            if pr < 0 {
                if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                break;
            }
            if (pfd.revents & libc::POLLIN) == 0 {
                continue;
            }
            let n = unsafe { libc::read(fd_tx.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            let pkt = &buf[..(n as usize)];
            match pkt[0] {
                0xff => {
                    if pkt.len() >= 4 {
                        let raw_idx = u16::from_le_bytes([pkt[2], pkt[3]]);
                        vhci_idx_tx.store(i32::from(raw_idx), Ordering::Release);
                        let idx = raw_idx as libc::c_ulong;
                        // Run HCIDEVUP on a separate thread so vhci-tx can immediately keep
                        // polling /dev/vhci and forward HCI init commands (avoids self-deadlock).
                        let _ = std::thread::Builder::new()
                            .name(format!("vhci-up-{idx}"))
                            .spawn(move || {
                                std::thread::sleep(Duration::from_millis(50));
                                let hs = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC, BTPROTO_HCI) };
                                if hs >= 0 {
                                    let _ = unsafe { libc::ioctl(hs, HCIDEVUP, idx) };
                                    unsafe { libc::close(hs) };
                                }
                            });
                    }
                }
                0x01 if pkt.len() > 1 => {
                    if dev_tx
                        .control_out(0x20, 0x00, 0, u16::from(if_num), &pkt[1..], 2000)
                        .is_err()
                    {
                        break;
                    }
                }
                0x02 if pkt.len() > 1 => {
                    if iface_tx.bulk_out(ep_acl_out, &pkt[1..], 2000).is_err() {
                        break;
                    }
                }
                _ => {}
            }
        }
        stop_tx.store(true, Ordering::Release);
        iface_tx.release();
        dev_tx.close();
        VHCI_RUNNING.store(false, Ordering::Release);
    });

    let stop_evt = stop.clone();
    let fd_evt = shared_fd.clone();
    let iface_evt = iface.clone();
    let _ = std::thread::Builder::new().name("vhci-evt".to_owned()).spawn(move || {
        while !stop_evt.load(Ordering::Acquire) {
            match iface_evt.interrupt_in(ep_evt, 260, 500) {
                Ok(Some(data)) if !data.is_empty() => {
                    let mut out = Vec::with_capacity(1 + data.len());
                    out.push(0x04);
                    out.extend_from_slice(&data);
                    let w = unsafe { libc::write(fd_evt.as_raw_fd(), out.as_ptr().cast(), out.len()) };
                    if w < 0 {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        stop_evt.store(true, Ordering::Release);
    });

    let stop_acl = stop;
    let fd_acl = shared_fd;
    let iface_acl = iface;
    let _ = std::thread::Builder::new().name("vhci-acl".to_owned()).spawn(move || {
        while !stop_acl.load(Ordering::Acquire) {
            match iface_acl.bulk_in(ep_acl_in, 1028, 500) {
                Ok(Some(data)) if !data.is_empty() => {
                    let mut out = Vec::with_capacity(1 + data.len());
                    out.push(0x02);
                    out.extend_from_slice(&data);
                    let w = unsafe { libc::write(fd_acl.as_raw_fd(), out.as_ptr().cast(), out.len()) };
                    if w < 0 {
                        break;
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        stop_acl.store(true, Ordering::Release);
    });

    for _ in 0..15 {
        let idx = vhci_idx.load(Ordering::Acquire);
        if idx >= 0 && is_hci_dev_up(idx) == Some(true) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(format!(
        "已通过 /dev/vhci 挂载 USB 蓝牙 {:04x}:{:04x}",
        dinfo.vendor_id, dinfo.product_id
    ))
}

/// Detects ONLY a real Wi-Fi station interface (`wlan*` / `wl*`) with a non-link-local IPv4.
/// Deliberately NEVER falls back to Tesla's internal Gateway `eth0` or LTE `eth0.2` NICs!
pub fn detect_wlan_interface() -> (Option<String>, Option<String>) {
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return (None, None);
    };
    for iface in ifaces {
        if iface.is_loopback() {
            continue;
        }
        let IpAddr::V4(v4) = iface.ip() else { continue };
        if v4.is_link_local() {
            continue;
        }
        if iface.name.starts_with("wlan") || iface.name.starts_with("wl") {
            return (Some(iface.name), Some(v4.to_string()));
        }
    }
    (None, None)
}

fn detect_wlan_ssid(iface: &str) -> Option<String> {
    let out = Command::new("/usr/sbin/iw")
        .args(["dev", iface, "link"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let txt = String::from_utf8_lossy(&out.stdout);
    for line in txt.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("SSID:") {
            let ssid = rest.trim();
            if !ssid.is_empty() {
                return Some(ssid.to_owned());
            }
        }
    }
    None
}

/// Reads the saved Wi-Fi passphrase and security mode for `ssid` from Tesla ConnMan
/// (`/var/lib/connman/wifi_*/settings`). Never logs or exposes the passphrase.
pub fn read_connman_wifi_credentials(ssid: &str) -> Option<(String, cars_iap2::Iap2WirelessSecurity)> {
    let ssid_trimmed = ssid.trim();
    if ssid_trimmed.is_empty() {
        return None;
    }
    let ssid_hex = hex::encode(ssid_trimmed.as_bytes());
    let rd = fs::read_dir("/var/lib/connman").ok()?;
    let mut entries: Vec<std::path::PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("wifi_"))
        })
        .collect();
    entries.sort();
    let mut fallback_open: Option<(String, cars_iap2::Iap2WirelessSecurity)> = None;
    for entry_path in entries {
        let dir_name = entry_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let settings_path = entry_path.join("settings");
        let Ok(raw) = fs::read_to_string(&settings_path) else {
            continue;
        };
        let mut section_name = dir_name.clone();
        let mut matched = false;
        let mut passphrase: Option<String> = None;
        let mut security_str: Option<String> = None;

        let finalize = |sec_name: &str,
                        is_match: bool,
                        pw: &Option<String>,
                        sec: &Option<String>|
         -> Option<(String, cars_iap2::Iap2WirelessSecurity)> {
            if !is_match {
                return None;
            }
            let sec_lc = sec
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let dir_lc = sec_name.to_ascii_lowercase();
            if let Some(p) = pw.as_deref().filter(|s| !s.is_empty()) {
                let kind = if sec_lc.contains("sae")
                    || sec_lc.contains("wpa3")
                    || dir_lc.ends_with("_managed_sae")
                {
                    cars_iap2::Iap2WirelessSecurity::Wpa3Transition
                } else {
                    cars_iap2::Iap2WirelessSecurity::WpaWpa2
                };
                return Some((p.to_owned(), kind));
            }
            if sec_lc == "none" || dir_lc.ends_with("_managed_none") {
                return Some((String::new(), cars_iap2::Iap2WirelessSecurity::None));
            }
            None
        };

        for line in raw.lines() {
            let line_no_cr = line.trim_end_matches(['\r', '\n']);
            let trimmed_start = line_no_cr.trim_start();
            if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
                continue;
            }
            if trimmed_start.starts_with('[') && trimmed_start.trim_end().ends_with(']') {
                if let Some(found) = finalize(&section_name, matched, &passphrase, &security_str) {
                    if !found.0.is_empty() {
                        return Some(found);
                    }
                    fallback_open = Some(found);
                }
                let hdr = trimmed_start.trim_end();
                section_name = hdr[1..hdr.len() - 1].to_owned();
                matched = false;
                passphrase = None;
                security_str = None;
                continue;
            }
            if let Some((k, v)) = line_no_cr.split_once('=') {
                let key = k.trim();
                match key {
                    "Name" if v.trim() == ssid_trimmed => matched = true,
                    "SSID" if v.trim().eq_ignore_ascii_case(&ssid_hex) => matched = true,
                    "Passphrase" => passphrase = Some(v.to_owned()),
                    "Security" => security_str = Some(v.trim().to_owned()),
                    _ => {}
                }
            }
        }
        if let Some(found) = finalize(&section_name, matched, &passphrase, &security_str) {
            if !found.0.is_empty() {
                return Some(found);
            }
            fallback_open = Some(found);
        }
    }
    fallback_open
}

fn check_bluez_dbus_sync() -> bool {
    let Some(sock) = system_dbus_socket_path() else {
        return false;
    };
    Command::new("/usr/bin/dbus-send")
        .env("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={sock}"))
        .args([
            "--system",
            "--reply-timeout=2000",
            "--dest=org.bluez",
            "--type=method_call",
            "--print-reply",
            "/",
            "org.freedesktop.DBus.Peer.Ping",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Safely attaches an optional UART H4 Bluetooth dongle (if specified) and launches
/// an isolated `bluetoothd` ONLY when a kernel `hci*` adapter exists and `org.bluez`
/// is not already running. NEVER stops `/usr/bin/btd`.
pub fn ensure_isolated_bluez(uart_tty: Option<&str>) -> Result<String, String> {
    if let Some(tty) = uart_tty {
        if !tty.is_empty() && Path::new(tty).exists() {
            let has_hci = fs::read_dir("/sys/class/bluetooth")
                .ok()
                .map(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().starts_with("hci")))
                .unwrap_or(false);
            if !has_hci && Path::new("/usr/bin/btattach").exists() {
                let _ = Command::new("/usr/bin/btattach")
                    .args(["-B", tty, "-P", "h4"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                std::thread::sleep(Duration::from_millis(800));
            }
        }
    }

    let pre_probe = probe_tesla_wireless();
    if pre_probe.hci_adapters.is_empty() && !pre_probe.usb_bt_dongles.is_empty() {
        let _ = ensure_usb_vhci_bridge();
    }

    let probe = probe_tesla_wireless();
    if probe.hci_adapters.is_empty() {
        return Err("未检测到可用内核蓝牙适配器 (hci*)；当前车辆原车蓝牙由特斯拉 btd 独占，请在手套箱插 ¥15 CSR8510 免驱 USB 蓝牙接收器（内置 /dev/vhci 自动驱动）或串口蓝牙棒".to_owned());
    }

    if !probe.bluez_dbus_ready {
        // On Tesla 2026.26+, /etc/dbus-1/system.d/bluetooth.conf only grants <allow own="org.bluez"/>
        // to user `bsa`, which `/etc/sv/bluetoothd/run` launches via minijail0 (-u bsa -g bsa -c 0x3400).
        if Path::new("/etc/sv/bluetoothd/run").exists() {
            let _ = run_sv(&["start", "bluetoothd"]);
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(200));
                if check_bluez_dbus_sync() {
                    break;
                }
            }
        }
    }

    if !check_bluez_dbus_sync() {
        let bt_bin = if Path::new("/usr/libexec/bluetooth/bluetoothd").exists() {
            "/usr/libexec/bluetooth/bluetoothd"
        } else {
            "/usr/sbin/bluetoothd"
        };
        if !Path::new(bt_bin).exists() {
            return Err("系统未找到 bluetoothd 可执行文件".to_owned());
        }
        let _ = fs::create_dir_all("/var/run/bluetoothd");
        let _ = fs::create_dir_all("/var/lib/bluetooth");
        if Path::new("/bin/minijail0").exists() {
            // Match Tesla's sandbox privilege/capability set so bsa can own org.bluez
            // AND bind L2CAP/HCI sockets (CAP_NET_BIND_SERVICE|NET_ADMIN|NET_RAW = 0x3400).
            Command::new("/bin/minijail0")
                .args([
                    "-T", "static", "-n", "--ambient", "-c", "0x3400",
                    "-u", "bsa", "-g", "bsa", "-G", "--",
                    bt_bin, "-n", "-E",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("启动隔离 BlueZ (minijail0) 失败: {e}"))?;
        } else if let Some(chpst) = ["/sbin/chpst", "/usr/bin/chpst"].into_iter().find(|p| Path::new(p).exists()) {
            let _ = Command::new(chpst)
                .args(["-u", "bsa:bsa", bt_bin, "-n", "-E"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        } else {
            Command::new(bt_bin)
                .args(["-n", "-E"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("启动隔离 BlueZ 失败: {e}"))?;
        }

        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(150));
            if check_bluez_dbus_sync() {
                break;
            }
        }
    }

    if check_bluez_dbus_sync() {
        let _ = ensure_bluez_adapter_powered_sync();
        Ok(format!("隔离 BlueZ 已就绪 ({})", probe.hci_adapters.join(",")))
    } else {
        Err("BlueZ 启动超时，请检查 D-Bus 策略或串口蓝牙状态".to_owned())
    }
}

struct InboundIap2Link {
    address: String,
    link: Box<dyn RfcommLink>,
    accepted_at: Instant,
}

struct PendingPairingState {
    id: u64,
    address: String,
    name: String,
    passkey: Option<u32>,
    awaiting_confirm: bool,
    expires_at: Instant,
    responder: Option<tokio::sync::oneshot::Sender<bool>>,
}

struct BluezRegistrarHandle {
    conn: zbus::Connection,
    bluez_owner: String,
    agent_registered: bool,
}

const DISCONNECT_HOLD_WINDOW: Duration = Duration::from_secs(45);
const FRESH_PAIR_INBOUND_GRACE: Duration = Duration::from_millis(1_200);
const DIAL_ATTEMPT_COOLDOWN: Duration = Duration::from_secs(6);
const PAIRING_CONFIRM_TIMEOUT: Duration = Duration::from_secs(25);
const UI_WAITING_LEASE_WINDOW: Duration = Duration::from_secs(12);
const INBOUND_IAP2_TTL: Duration = Duration::from_secs(15);

fn clear_fd_nonblock(raw_fd: libc::c_int) {
    let flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFL) };
    if flags >= 0 && (flags & libc::O_NONBLOCK) != 0 {
        let _ = unsafe { libc::fcntl(raw_fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) };
    }
}

fn is_isolated_carplay_uuid_allowed(uuid: &str) -> bool {
    uuid.eq_ignore_ascii_case(IAP2_UUID_STR)
        || uuid.eq_ignore_ascii_case(IAP2_ACCESSORY_UUID_STR)
        || uuid.eq_ignore_ascii_case(CARPLAY_VEHICLE_UUID_STR)
        || uuid.eq_ignore_ascii_case(CARPLAY_IPHONE_UUID_STR)
        || uuid.eq_ignore_ascii_case(PNP_INFO_UUID_STR)
}

pub(crate) struct BtSharedRuntime {
    known_phones: Arc<KnownPhonesStore>,
    inbound_iap2: Mutex<Option<InboundIap2Link>>,
    wait_mu: Mutex<u64>,
    wait_cv: Condvar,
    fresh_paired_at: Mutex<HashMap<String, Instant>>,
    manual_connect_target: Mutex<Option<(String, Instant)>>,
    manual_disconnect_hold: Mutex<HashMap<String, Instant>>,
    last_dial_attempt: Mutex<HashMap<String, Instant>>,
    ui_waiting_until: Mutex<Option<Instant>>,
    manual_discover_until: Mutex<Option<Instant>>,
    next_pairing_id: AtomicU64,
    pending_pairing: Mutex<Option<PendingPairingState>>,
}

impl BtSharedRuntime {
    pub(crate) fn new(known_phones_path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            known_phones: Arc::new(KnownPhonesStore::load(known_phones_path)),
            inbound_iap2: Mutex::new(None),
            wait_mu: Mutex::new(0),
            wait_cv: Condvar::new(),
            fresh_paired_at: Mutex::new(HashMap::new()),
            manual_connect_target: Mutex::new(None),
            manual_disconnect_hold: Mutex::new(HashMap::new()),
            last_dial_attempt: Mutex::new(HashMap::new()),
            ui_waiting_until: Mutex::new(None),
            manual_discover_until: Mutex::new(None),
            next_pairing_id: AtomicU64::new(1),
            pending_pairing: Mutex::new(None),
        })
    }

    pub(crate) fn notify_waiters(&self) {
        let mut seq = self.wait_mu.lock();
        *seq = seq.wrapping_add(1);
        self.wait_cv.notify_all();
    }

    pub(crate) fn touch_ui_waiting_lease(&self) {
        *self.ui_waiting_until.lock() = Some(Instant::now() + UI_WAITING_LEASE_WINDOW);
    }

    pub(crate) fn clear_pairing_windows(&self) {
        *self.ui_waiting_until.lock() = None;
        *self.manual_discover_until.lock() = None;
        self.cancel_pending_pairing();
    }

    pub(crate) fn is_manual_discover_active(&self) -> bool {
        let mut g = self.manual_discover_until.lock();
        match *g {
            Some(until) if Instant::now() < until => true,
            Some(_) => {
                *g = None;
                false
            }
            None => false,
        }
    }

    pub(crate) fn is_ui_waiting_active(&self) -> bool {
        let mut g = self.ui_waiting_until.lock();
        match *g {
            Some(until) if Instant::now() < until => true,
            Some(_) => {
                *g = None;
                false
            }
            None => false,
        }
    }

    pub(crate) fn is_pairing_window_open(&self) -> bool {
        self.is_ui_waiting_active() || self.is_manual_discover_active()
    }

    pub(crate) fn cancel_pending_pairing(&self) {
        if let Some(mut old) = self.pending_pairing.lock().take() {
            if let Some(tx) = old.responder.take() {
                let _ = tx.send(false);
            }
        }
    }

    pub(crate) fn mark_disconnect_hold_at(&self, mac: &str, now: Instant) {
        if let Ok(norm) = normalize_bt_mac(mac) {
            self.manual_disconnect_hold.lock().insert(norm, now);
        }
    }

    pub(crate) fn is_disconnect_held_at(&self, mac: &str, now: Instant) -> bool {
        let Ok(norm) = normalize_bt_mac(mac) else {
            return false;
        };
        let mut g = self.manual_disconnect_hold.lock();
        match g.get(&norm).copied() {
            Some(at) if now.saturating_duration_since(at) < DISCONNECT_HOLD_WINDOW => true,
            Some(_) => {
                g.remove(&norm);
                false
            }
            None => false,
        }
    }

    pub(crate) fn mark_fresh_paired_at(&self, mac: &str, now: Instant) {
        if let Ok(norm) = normalize_bt_mac(mac) {
            self.fresh_paired_at.lock().insert(norm, now);
        }
    }

    pub(crate) fn is_fresh_pair_grace_active_at(&self, mac: &str, now: Instant) -> bool {
        let Ok(norm) = normalize_bt_mac(mac) else {
            return false;
        };
        let mut g = self.fresh_paired_at.lock();
        match g.get(&norm).copied() {
            Some(at) if now.saturating_duration_since(at) < FRESH_PAIR_INBOUND_GRACE => true,
            Some(_) => {
                g.remove(&norm);
                false
            }
            None => false,
        }
    }

    fn is_device_known_or_recently_confirmed(&self, device_path: &str) -> bool {
        let Some(mac) = mac_from_bluez_dev_path(device_path) else {
            return false;
        };
        if self.known_phones.contains(&mac) {
            return true;
        }
        self.fresh_paired_at
            .lock()
            .get(&mac)
            .is_some_and(|at| at.elapsed() < Duration::from_secs(30))
    }

    fn drop_inbound_for_device(&self, device_path: &str) {
        if let Some(mac) = mac_from_bluez_dev_path(device_path) {
            let mut slot = self.inbound_iap2.lock();
            if slot.as_ref().is_some_and(|l| l.address.eq_ignore_ascii_case(&mac)) {
                if let Some(old) = slot.take() {
                    old.link.close();
                }
            }
        }
    }

    async fn accept_inbound_rfcomm(
        &self,
        conn: &zbus::Connection,
        device_path: &str,
        fd: ZOwnedFd,
        replace_existing: bool,
    ) -> zbus::fdo::Result<()> {
        // Defense-in-depth alongside RequireAuthentication=true: reject any peer that is
        // not actively Paired (or is Blocked) in BlueZ before touching iAP2 or Wi-Fi config.
        let dev = zbus::Proxy::new(conn, "org.bluez", device_path, "org.bluez.Device1")
            .await
            .map_err(|_| zbus::fdo::Error::AccessDenied("cannot verify Bluetooth peer".to_owned()))?;
        let paired = dev.get_property::<bool>("Paired").await.unwrap_or(false);
        let mut blocked = dev.get_property::<bool>("Blocked").await.unwrap_or(false);
        if paired && blocked {
            let recently_paired = mac_from_bluez_dev_path(device_path)
                .and_then(|m| normalize_bt_mac(&m).ok())
                .is_some_and(|norm| {
                    self.fresh_paired_at
                        .lock()
                        .get(&norm)
                        .is_some_and(|at| at.elapsed() < Duration::from_secs(30))
                });
            if recently_paired {
                let _ = dev.set_property("Blocked", false).await;
                let _ = dev.set_property("Trusted", true).await;
                blocked = dev.get_property::<bool>("Blocked").await.unwrap_or(false);
                tracing::info!("[bt_tesla] Self-healed freshly paired peer Blocked flag -> {blocked}");
            }
        }
        if !paired || blocked {
            tracing::warn!("[bt_tesla] Rejecting unpaired or blocked inbound RFCOMM peer");
            return Err(zbus::fdo::Error::AccessDenied(
                "unpaired or blocked Bluetooth peer rejected".to_owned(),
            ));
        }

        let owned = fd
            .as_fd()
            .try_clone_to_owned()
            .map_err(|e| zbus::fdo::Error::Failed(format!("clone rfcomm fd failed: {e}")))?;
        clear_fd_nonblock(owned.as_raw_fd());
        let mac = mac_from_bluez_dev_path(device_path).unwrap_or_else(|| device_path.to_owned());
        let alias = dev
            .get_property::<String>("Alias")
            .await
            .ok()
            .filter(|s| !s.trim().is_empty());
        if let Ok(norm) = normalize_bt_mac(&mac) {
            let name = alias
                .or_else(|| self.known_phones.name_for(&norm))
                .unwrap_or_else(|| norm.clone());
            self.known_phones.upsert(&norm, &name, true);
            self.manual_disconnect_hold.lock().remove(&norm);
            self.fresh_paired_at.lock().remove(&norm);
            self.last_dial_attempt.lock().remove(&norm);
        }
        let link: Box<dyn RfcommLink> = Box::new(FdRfcommLink {
            fd: Mutex::new(Some(Arc::new(owned))),
            closed: AtomicBool::new(false),
        });
        let mut slot = self.inbound_iap2.lock();
        if !replace_existing && slot.is_some() {
            link.close();
            return Ok(());
        }
        if let Some(old) = slot.replace(InboundIap2Link {
            address: mac,
            link,
            accepted_at: Instant::now(),
        }) {
            old.link.close();
        }
        drop(slot);
        self.notify_waiters();
        Ok(())
    }

    async fn await_driver_pairing_confirmation(
        &self,
        device_path: &str,
        passkey: Option<u32>,
        conn: &zbus::Connection,
    ) -> zbus::fdo::Result<()> {
        if !self.is_pairing_window_open() {
            tracing::warn!("[bt_tesla] Rejecting unsolicited pairing request outside active pairing window");
            return Err(zbus::fdo::Error::AccessDenied(
                "CarPlay pairing window is closed".to_owned(),
            ));
        }
        let mac = mac_from_bluez_dev_path(device_path).unwrap_or_else(|| device_path.to_owned());
        let alias = if let Ok(dev) = zbus::Proxy::new(conn, "org.bluez", device_path, "org.bluez.Device1").await {
            dev.get_property::<String>("Alias")
                .await
                .ok()
                .filter(|s| !s.trim().is_empty())
        } else {
            None
        };
        let name = alias
            .or_else(|| self.known_phones.name_for(&mac))
            .unwrap_or_else(|| mac.clone());

        let id = self.next_pairing_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
        let now = Instant::now();
        {
            let mut slot = self.pending_pairing.lock();
            if let Some(mut prev) = slot.take() {
                if let Some(prev_tx) = prev.responder.take() {
                    let _ = prev_tx.send(false);
                }
            }
            *slot = Some(PendingPairingState {
                id,
                address: mac.clone(),
                name: name.clone(),
                passkey,
                awaiting_confirm: true,
                expires_at: now + PAIRING_CONFIRM_TIMEOUT,
                responder: Some(tx),
            });
        }
        self.notify_waiters();

        let accepted = matches!(
            tokio::time::timeout(PAIRING_CONFIRM_TIMEOUT, rx).await,
            Ok(Ok(true))
        );

        {
            let mut slot = self.pending_pairing.lock();
            if slot.as_ref().is_some_and(|p| p.id == id) {
                *slot = None;
            }
        }

        if !accepted {
            return Err(zbus::fdo::Error::AccessDenied(
                "pairing rejected or timed out".to_owned(),
            ));
        }

        let confirm_now = Instant::now();
        if let Ok(norm) = normalize_bt_mac(&mac) {
            self.fresh_paired_at.lock().insert(norm.clone(), confirm_now);
            self.manual_disconnect_hold.lock().remove(&norm);
            self.last_dial_attempt.lock().remove(&norm);
            self.known_phones.upsert(&norm, &name, false);
        }
        if let Ok(dev) = zbus::Proxy::new(conn, "org.bluez", device_path, "org.bluez.Device1").await {
            let _ = dev.set_property("Blocked", false).await;
            let _ = dev.set_property("Trusted", true).await;
        }
        let conn_delayed = conn.clone();
        let dev_path_delayed = device_path.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(450)).await;
            if let Ok(dev) = zbus::Proxy::new(
                &conn_delayed,
                "org.bluez",
                dev_path_delayed.as_str(),
                "org.bluez.Device1",
            )
            .await
            {
                if dev.get_property::<bool>("Blocked").await.unwrap_or(false) {
                    let _ = dev.set_property("Blocked", false).await;
                }
                let _ = dev.set_property("Trusted", true).await;
            }
        });
        self.notify_waiters();
        Ok(())
    }
}

struct Iap2AccessoryProfile {
    shared: Arc<BtSharedRuntime>,
    conn: zbus::Connection,
}

#[interface(name = "org.bluez.Profile1")]
impl Iap2AccessoryProfile {
    fn release(&self) {
        if let Some(old) = self.shared.inbound_iap2.lock().take() {
            old.link.close();
        }
    }

    async fn new_connection(
        &self,
        device: ObjectPath<'_>,
        fd: ZOwnedFd,
        _fd_properties: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<()> {
        tracing::info!("[bt_tesla] Profile1(iAP2 Accessory) NewConnection received");
        self.shared
            .accept_inbound_rfcomm(&self.conn, device.as_str(), fd, true)
            .await
    }

    fn request_disconnection(&self, device: ObjectPath<'_>) -> zbus::fdo::Result<()> {
        self.shared.drop_inbound_for_device(device.as_str());
        Ok(())
    }
}

struct CarPlayVehicleProfile {
    shared: Arc<BtSharedRuntime>,
    conn: zbus::Connection,
}

#[interface(name = "org.bluez.Profile1")]
impl CarPlayVehicleProfile {
    fn release(&self) {}

    async fn new_connection(
        &self,
        device: ObjectPath<'_>,
        fd: ZOwnedFd,
        _fd_properties: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<()> {
        tracing::info!("[bt_tesla] Profile1(CarPlay Vehicle) NewConnection received");
        self.shared
            .accept_inbound_rfcomm(&self.conn, device.as_str(), fd, false)
            .await
    }

    fn request_disconnection(&self, device: ObjectPath<'_>) -> zbus::fdo::Result<()> {
        self.shared.drop_inbound_for_device(device.as_str());
        Ok(())
    }
}

struct CarPlayPairingAgent {
    shared: Arc<BtSharedRuntime>,
    conn: zbus::Connection,
}

#[interface(name = "org.bluez.Agent1")]
impl CarPlayPairingAgent {
    fn release(&self) {
        self.shared.cancel_pending_pairing();
    }

    fn request_pin_code(&self, _device: ObjectPath<'_>) -> zbus::fdo::Result<String> {
        Err(zbus::fdo::Error::AccessDenied(
            "legacy PIN pairing disabled".to_owned(),
        ))
    }

    fn display_pin_code(&self, _device: ObjectPath<'_>, _pincode: &str) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::AccessDenied(
            "legacy PIN pairing disabled".to_owned(),
        ))
    }

    fn request_passkey(&self, _device: ObjectPath<'_>) -> zbus::fdo::Result<u32> {
        Err(zbus::fdo::Error::AccessDenied(
            "passkey entry disabled".to_owned(),
        ))
    }

    fn display_passkey(&self, device: ObjectPath<'_>, passkey: u32, _entered: u16) -> zbus::fdo::Result<()> {
        if !self.shared.is_pairing_window_open() {
            return Err(zbus::fdo::Error::AccessDenied(
                "CarPlay pairing window is closed".to_owned(),
            ));
        }
        let mac = mac_from_bluez_dev_path(device.as_str()).unwrap_or_else(|| device.as_str().to_owned());
        let name = self
            .shared
            .known_phones
            .name_for(&mac)
            .unwrap_or_else(|| mac.clone());
        let id = self.shared.next_pairing_id.fetch_add(1, Ordering::Relaxed);
        *self.shared.pending_pairing.lock() = Some(PendingPairingState {
            id,
            address: mac,
            name,
            passkey: Some(passkey),
            awaiting_confirm: false,
            expires_at: Instant::now() + PAIRING_CONFIRM_TIMEOUT,
            responder: None,
        });
        Ok(())
    }

    async fn request_confirmation(&self, device: ObjectPath<'_>, passkey: u32) -> zbus::fdo::Result<()> {
        tracing::info!("[bt_tesla] Agent1 RequestConfirmation awaiting touchscreen confirmation");
        self.shared
            .await_driver_pairing_confirmation(device.as_str(), Some(passkey), &self.conn)
            .await
    }

    async fn request_authorization(&self, device: ObjectPath<'_>) -> zbus::fdo::Result<()> {
        tracing::info!("[bt_tesla] Agent1 RequestAuthorization awaiting touchscreen confirmation");
        self.shared
            .await_driver_pairing_confirmation(device.as_str(), None, &self.conn)
            .await
    }

    fn authorize_service(&self, device: ObjectPath<'_>, uuid: &str) -> zbus::fdo::Result<()> {
        if is_isolated_carplay_uuid_allowed(uuid) {
            self.shared.notify_waiters();
            return Ok(());
        }
        if NATIVE_FRONT_BLUEZ_CACHED.load(Ordering::Acquire)
            && self.shared.is_device_known_or_recently_confirmed(device.as_str())
        {
            self.shared.notify_waiters();
            return Ok(());
        }
        tracing::warn!("[bt_tesla] Rejecting unauthorized Bluetooth service {uuid}");
        Err(zbus::fdo::Error::AccessDenied(
            "service not authorized".to_owned(),
        ))
    }

    fn cancel(&self) {
        self.shared.cancel_pending_pairing();
    }
}

async fn get_bluez_bus_owner(conn: &zbus::Connection) -> Option<String> {
    let dbus = zbus::Proxy::new(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await
    .ok()?;
    dbus.call::<_, _, String>("GetNameOwner", &("org.bluez",)).await.ok()
}

async fn register_profile_with_fallback(
    pm: &zbus::Proxy<'_>,
    path: &str,
    uuid: &str,
    name: &str,
    preferred_channel: u16,
    auto_connect: bool,
) -> Result<(), String> {
    let obj_path = ObjectPath::try_from(path).map_err(|e| format!("invalid profile path {path}: {e}"))?;
    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
    opts.insert("Name", Value::from(name));
    opts.insert("Role", Value::from("server"));
    opts.insert("Channel", Value::from(preferred_channel));
    opts.insert("RequireAuthentication", Value::from(true));
    opts.insert("RequireAuthorization", Value::from(false));
    opts.insert("AutoConnect", Value::from(auto_connect));

    match pm
        .call::<_, _, ()>("RegisterProfile", &(obj_path.clone(), uuid, opts))
        .await
    {
        Ok(()) => Ok(()),
        Err(first_err) => {
            let msg = first_err.to_string();
            if msg.contains("AlreadyExists") {
                return Ok(());
            }
            let mut fallback: HashMap<&str, Value<'_>> = HashMap::new();
            fallback.insert("Name", Value::from(name));
            fallback.insert("Role", Value::from("server"));
            fallback.insert("RequireAuthentication", Value::from(true));
            fallback.insert("RequireAuthorization", Value::from(false));
            fallback.insert("AutoConnect", Value::from(auto_connect));
            pm.call::<_, _, ()>("RegisterProfile", &(obj_path, uuid, fallback))
                .await
                .or_else(|e2| {
                    if e2.to_string().contains("AlreadyExists") {
                        Ok(())
                    } else {
                        Err(format!("RegisterProfile({name}) 失败: {first_err}; fallback: {e2}"))
                    }
                })
        }
    }
}

/// Pure-Rust `zbus` + raw Linux `AF_BLUETOOTH` implementation of `cars_platform::Bluetooth`,
/// plus BlueZ `ProfileManager1` CarPlay/iAP2 SDP advertiser & interactive `AgentManager1` SSP pairing.
pub struct TeslaBluezBluetooth {
    rt: tokio::runtime::Handle,
    shared: Arc<BtSharedRuntime>,
    registrar_op_lock: Mutex<()>,
    registrar: Mutex<Option<BluezRegistrarHandle>>,
}

impl TeslaBluezBluetooth {
    pub fn new(rt: tokio::runtime::Handle, known_phones_path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            rt,
            shared: BtSharedRuntime::new(known_phones_path),
            registrar_op_lock: Mutex::new(()),
            registrar: Mutex::new(None),
        })
    }

    pub fn notify_waiters(&self) {
        self.shared.notify_waiters();
    }

    pub fn touch_ui_waiting_lease(&self) {
        self.shared.touch_ui_waiting_lease();
    }

    pub fn clear_pairing_windows(&self) {
        self.shared.clear_pairing_windows();
    }

    pub fn is_pairing_window_open(&self) -> bool {
        self.shared.is_pairing_window_open()
    }

    pub fn active_manual_target(&self) -> Option<String> {
        let mut g = self.shared.manual_connect_target.lock();
        if let Some((ref mac, at)) = *g {
            if at.elapsed() <= Duration::from_secs(30) {
                return Some(mac.clone());
            }
            *g = None;
        }
        None
    }

    pub fn take_inbound_iap2_link(&self) -> Option<(String, Box<dyn RfcommLink>)> {
        let item = self.shared.inbound_iap2.lock().take()?;
        if item.accepted_at.elapsed() > INBOUND_IAP2_TTL {
            item.link.close();
            return None;
        }
        Some((item.address, item.link))
    }

    pub fn wait_for_activity(&self, timeout: Duration, should_abort: &dyn Fn() -> bool) {
        let deadline = Instant::now() + timeout;
        let mut seq = self.shared.wait_mu.lock();
        let start_seq = *seq;
        while *seq == start_seq {
            if should_abort() || self.shared.inbound_iap2.lock().is_some() {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let step = (deadline - now).min(Duration::from_millis(250));
            let _ = self.shared.wait_cv.wait_for(&mut seq, step);
        }
    }

    pub fn is_fresh_pair_grace_active(&self, mac: &str) -> bool {
        self.shared.is_fresh_pair_grace_active_at(mac, Instant::now())
    }

    pub fn is_disconnect_held(&self, mac: &str) -> bool {
        self.shared.is_disconnect_held_at(mac, Instant::now())
    }

    pub fn should_skip_dial_cooldown(&self, mac: &str) -> bool {
        let Ok(norm) = normalize_bt_mac(mac) else {
            return false;
        };
        let is_manual = {
            let g = self.shared.manual_connect_target.lock();
            g.as_ref()
                .is_some_and(|(m, at)| at.elapsed() <= Duration::from_secs(30) && m.eq_ignore_ascii_case(&norm))
        };
        if is_manual {
            return false;
        }
        let g = self.shared.last_dial_attempt.lock();
        g.get(&norm)
            .is_some_and(|at| at.elapsed() < DIAL_ATTEMPT_COOLDOWN)
    }

    pub fn mark_dial_attempt(&self, mac: &str) {
        if let Ok(norm) = normalize_bt_mac(mac) {
            self.shared.last_dial_attempt.lock().insert(norm, Instant::now());
        }
    }

    pub fn clear_dial_cooldown(&self, mac: &str) {
        if let Ok(norm) = normalize_bt_mac(mac) {
            self.shared.last_dial_attempt.lock().remove(&norm);
        }
    }

    pub fn record_connected_phone(&self, mac: &str, name: Option<&str>) {
        if let Ok(norm) = normalize_bt_mac(mac) {
            let fallback = self
                .shared
                .known_phones
                .name_for(&norm)
                .unwrap_or_else(|| norm.clone());
            let final_name = name.filter(|s| !s.trim().is_empty()).unwrap_or(&fallback);
            self.shared.known_phones.upsert(&norm, final_name, true);
        }
    }

    pub fn current_pairing_prompt(&self) -> Option<BtPairingPromptInfo> {
        let mut g = self.shared.pending_pairing.lock();
        let now = Instant::now();
        match g.as_ref() {
            Some(p) if p.expires_at > now => Some(BtPairingPromptInfo {
                id: p.id,
                address: p.address.clone(),
                name: p.name.clone(),
                passkey: p.passkey,
                awaiting_confirm: p.awaiting_confirm,
                remaining_secs: p.expires_at.saturating_duration_since(now).as_secs().max(1),
            }),
            Some(_) => {
                if let Some(mut expired) = g.take() {
                    if let Some(tx) = expired.responder.take() {
                        let _ = tx.send(false);
                    }
                }
                None
            }
            None => None,
        }
    }

    pub fn confirm_pending_pairing(&self, expected_id: Option<u64>, accept: bool) -> Result<String, String> {
        let mut g = self.shared.pending_pairing.lock();
        if let Some(eid) = expected_id {
            match g.as_ref() {
                Some(p) if p.id == eid => {}
                Some(_) => {
                    return Err("蓝牙配对请求已变更或已过期，请重新核对配对码".to_owned());
                }
                None => {
                    return Err("当前没有待确认的蓝牙配对请求".to_owned());
                }
            }
        }
        let Some(mut pending) = g.take() else {
            return Err("当前没有待确认的蓝牙配对请求".to_owned());
        };
        let label = pending.name.clone();
        if let Some(tx) = pending.responder.take() {
            let _ = tx.send(accept);
        }
        Ok(if accept {
            format!("已确认与「{label}」配对")
        } else {
            format!("已拒绝「{label}」的配对请求")
        })
    }

    pub fn is_manual_discover_active(&self) -> bool {
        self.shared.is_manual_discover_active()
    }

    pub fn start_discoverable_window_sync(&self, duration: Duration) -> Result<(), String> {
        *self.shared.manual_discover_until.lock() = Some(Instant::now() + duration);
        self.sync_registrar_sync(true, true)?;
        if !set_bluez_discoverable_sync(true) {
            return Err("无法开启蓝牙可发现模式，请确认无线蓝牙已启动".to_owned());
        }
        self.notify_waiters();
        Ok(())
    }

    /// Synchronizes CarPlay/iAP2 `Profile1` (`RequireAuthentication=true`) and interactive
    /// `Agent1` (`DisplayYesNo`) on `org.bluez`, reusing the live `zbus::Connection` instead
    /// of re-opening a D-Bus socket on every 2s tick, and dynamically registering/unregistering
    /// `Agent1` so Tesla's OEM `/BluetoothAgent` owns default agent whenever the pairing window is closed.
    pub fn sync_registrar_sync(&self, want_agent: bool, reassert_default_agent: bool) -> Result<(), String> {
        let _op = self.registrar_op_lock.lock();
        let existing = {
            let g = self.registrar.lock();
            g.as_ref()
                .map(|h| (h.conn.clone(), h.bluez_owner.clone(), h.agent_registered))
        };
        let shared = self.shared.clone();
        let result = self.rt.block_on(async move {
            if let Some((conn_live, old_owner, mut agent_reg)) = existing {
                if let Some(cur_owner) = get_bluez_bus_owner(&conn_live).await {
                    if cur_owner == old_owner {
                        if want_agent && !agent_reg {
                            if let Ok(am) =
                                zbus::Proxy::new(&conn_live, "org.bluez", "/org/bluez", "org.bluez.AgentManager1").await
                            {
                                if let Ok(agent_path) = ObjectPath::try_from(AGENT_PATH) {
                                    let reg = am
                                        .call::<_, _, ()>("RegisterAgent", &(agent_path.clone(), "DisplayYesNo"))
                                        .await;
                                    if reg.is_ok()
                                        || reg
                                            .as_ref()
                                            .is_err_and(|e| e.to_string().contains("AlreadyExists"))
                                    {
                                        let _ = am
                                            .call::<_, _, ()>("RequestDefaultAgent", &(agent_path,))
                                            .await;
                                        agent_reg = true;
                                    }
                                }
                            }
                        } else if want_agent && agent_reg && reassert_default_agent {
                            if let Ok(am) =
                                zbus::Proxy::new(&conn_live, "org.bluez", "/org/bluez", "org.bluez.AgentManager1").await
                            {
                                if let Ok(agent_path) = ObjectPath::try_from(AGENT_PATH) {
                                    let _ = am
                                        .call::<_, _, ()>("RequestDefaultAgent", &(agent_path,))
                                        .await;
                                }
                            }
                        } else if !want_agent && agent_reg {
                            shared.cancel_pending_pairing();
                            if let Ok(am) =
                                zbus::Proxy::new(&conn_live, "org.bluez", "/org/bluez", "org.bluez.AgentManager1").await
                            {
                                if let Ok(agent_path) = ObjectPath::try_from(AGENT_PATH) {
                                    let _ = am.call::<_, _, ()>("UnregisterAgent", &(agent_path,)).await;
                                }
                            }
                            agent_reg = false;
                        }
                        return Ok(EitherRegistrar::UpdateAgent(agent_reg));
                    }
                }
            }

            // Fresh connection needed (initial start, dropped D-Bus socket, or restarted bluetoothd)
            let conn = open_system_dbus().await?;
            let Some(current_owner) = get_bluez_bus_owner(&conn).await else {
                return Err("org.bluez D-Bus 服务未在线".to_owned());
            };
            conn.object_server()
                .at(
                    PROFILE_IAP2_PATH,
                    Iap2AccessoryProfile {
                        shared: shared.clone(),
                        conn: conn.clone(),
                    },
                )
                .await
                .map_err(|e| format!("发布 iAP2 Profile1 失败: {e}"))?;
            conn.object_server()
                .at(
                    PROFILE_CARPLAY_PATH,
                    CarPlayVehicleProfile {
                        shared: shared.clone(),
                        conn: conn.clone(),
                    },
                )
                .await
                .map_err(|e| format!("发布 CarPlay Profile1 失败: {e}"))?;
            conn.object_server()
                .at(
                    AGENT_PATH,
                    CarPlayPairingAgent {
                        shared,
                        conn: conn.clone(),
                    },
                )
                .await
                .map_err(|e| format!("发布 Agent1 失败: {e}"))?;

            let pm = zbus::Proxy::new(&conn, "org.bluez", "/org/bluez", "org.bluez.ProfileManager1")
                .await
                .map_err(|e| format!("连接 ProfileManager1 失败: {e}"))?;
            register_profile_with_fallback(
                &pm,
                PROFILE_IAP2_PATH,
                IAP2_ACCESSORY_UUID_STR,
                "iAP2 Accessory",
                15,
                true,
            )
            .await?;
            register_profile_with_fallback(
                &pm,
                PROFILE_CARPLAY_PATH,
                CARPLAY_VEHICLE_UUID_STR,
                "Wireless CarPlay",
                16,
                false,
            )
            .await?;

            let mut agent_registered = false;
            if want_agent {
                if let Ok(am) = zbus::Proxy::new(&conn, "org.bluez", "/org/bluez", "org.bluez.AgentManager1").await {
                    if let Ok(agent_path) = ObjectPath::try_from(AGENT_PATH) {
                        let reg = am
                            .call::<_, _, ()>("RegisterAgent", &(agent_path.clone(), "DisplayYesNo"))
                            .await;
                        if reg.is_ok()
                            || reg
                                .as_ref()
                                .is_err_and(|e| e.to_string().contains("AlreadyExists"))
                        {
                            let _ = am
                                .call::<_, _, ()>("RequestDefaultAgent", &(agent_path,))
                                .await;
                            agent_registered = true;
                        }
                    }
                }
            }

            Ok(EitherRegistrar::NewHandle(BluezRegistrarHandle {
                conn,
                bluez_owner: current_owner,
                agent_registered,
            }))
        })?;

        match result {
            EitherRegistrar::UpdateAgent(agent_reg) => {
                if let Some(h) = self.registrar.lock().as_mut() {
                    h.agent_registered = agent_reg;
                }
            }
            EitherRegistrar::NewHandle(handle) => {
                let old = self.registrar.lock().replace(handle);
                drop(old);
            }
        }
        Ok(())
    }

    pub fn shutdown_registrar_sync(&self) {
        let _op = self.registrar_op_lock.lock();
        self.shared.clear_pairing_windows();
        if let Some(old_link) = self.shared.inbound_iap2.lock().take() {
            old_link.link.close();
        }
        let Some(handle) = self.registrar.lock().take() else {
            return;
        };
        let _ = self.rt.block_on(async move {
            if let Ok(pm) = zbus::Proxy::new(&handle.conn, "org.bluez", "/org/bluez", "org.bluez.ProfileManager1").await
            {
                if let Ok(p) = ObjectPath::try_from(PROFILE_IAP2_PATH) {
                    let _ = pm.call::<_, _, ()>("UnregisterProfile", &(p,)).await;
                }
                if let Ok(p) = ObjectPath::try_from(PROFILE_CARPLAY_PATH) {
                    let _ = pm.call::<_, _, ()>("UnregisterProfile", &(p,)).await;
                }
            }
            if handle.agent_registered {
                if let Ok(am) = zbus::Proxy::new(&handle.conn, "org.bluez", "/org/bluez", "org.bluez.AgentManager1").await
                {
                    if let Ok(p) = ObjectPath::try_from(AGENT_PATH) {
                        let _ = am.call::<_, _, ()>("UnregisterAgent", &(p,)).await;
                    }
                }
            }
            drop(handle);
        });
    }

    pub async fn list_devices(&self) -> Result<Vec<BtDeviceInfo>, String> {
        let conn = open_system_dbus().await?;
        let proxy = zbus::Proxy::new(
            &conn,
            "org.bluez",
            "/",
            "org.freedesktop.DBus.ObjectManager",
        )
        .await
        .map_err(|e| format!("BlueZ ObjectManager 不可用: {e}"))?;

        let objs: HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>> = proxy
            .call("GetManagedObjects", &())
            .await
            .map_err(|e| format!("查询 BlueZ 设备失败: {e}"))?;

        let front_prefix = if tokio::task::spawn_blocking(is_native_front_bluez)
            .await
            .unwrap_or(false)
        {
            tokio::task::spawn_blocking(front_adapter)
                .await
                .ok()
                .flatten()
                .map(|a| format!("{a}/"))
        } else {
            None
        };

        let mut out = Vec::new();
        for (path, ifaces) in objs {
            if let Some(ref pref) = front_prefix {
                if !path.as_str().starts_with(pref) {
                    continue;
                }
            }
            if let Some(props) = ifaces.get("org.bluez.Device1") {
                let address = prop_str(props, "Address").unwrap_or_default();
                if address.is_empty() {
                    continue;
                }
                let name = prop_str(props, "Alias")
                    .or_else(|| prop_str(props, "Name"))
                    .unwrap_or_else(|| address.clone());
                let paired = prop_bool(props, "Paired").unwrap_or(false);
                let connected = prop_bool(props, "Connected").unwrap_or(false);
                let iap2 = !prop_bool(props, "Blocked").unwrap_or(false) && has_iap2_uuid(props);
                let rssi = props.get("RSSI").and_then(|v| i16::try_from(v).ok());
                out.push(BtDeviceInfo {
                    address,
                    name,
                    paired,
                    connected,
                    iap2,
                    rssi,
                });
            }
        }
        out.sort_by(|a, b| {
            b.connected
                .cmp(&a.connected)
                .then(b.iap2.cmp(&a.iap2))
                .then(b.paired.cmp(&a.paired))
                .then(a.name.cmp(&b.name))
        });
        Ok(out)
    }

    pub async fn list_managed_phones(
        &self,
        preferred_mac: &str,
        streaming_mac: Option<&str>,
        bluez_ready: bool,
    ) -> Vec<ManagedPhoneInfo> {
        let mut by_mac: HashMap<String, ManagedPhoneInfo> = HashMap::new();
        let pref_norm = normalize_bt_mac(preferred_mac).ok();
        let stream_norm = streaming_mac.and_then(|m| normalize_bt_mac(m).ok());

        if bluez_ready {
            if let Ok(conn) = open_system_dbus().await {
                if let Ok(proxy) = zbus::Proxy::new(
                    &conn,
                    "org.bluez",
                    "/",
                    "org.freedesktop.DBus.ObjectManager",
                )
                .await
                {
                    if let Ok(objs) = proxy
                        .call::<_, _, HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>>(
                            "GetManagedObjects",
                            &(),
                        )
                        .await
                    {
                        let front_prefix = if tokio::task::spawn_blocking(is_native_front_bluez)
                            .await
                            .unwrap_or(false)
                        {
                            tokio::task::spawn_blocking(front_adapter)
                                .await
                                .ok()
                                .flatten()
                                .map(|a| format!("{a}/"))
                        } else {
                            None
                        };
                        for (path, ifaces) in objs {
                            if let Some(ref pref) = front_prefix {
                                if !path.as_str().starts_with(pref) {
                                    continue;
                                }
                            }
                            let Some(props) = ifaces.get("org.bluez.Device1") else {
                                continue;
                            };
                            if !prop_bool(props, "Paired").unwrap_or(false)
                                || prop_bool(props, "Blocked").unwrap_or(false)
                            {
                                continue;
                            }
                            let Some(raw_addr) = prop_str(props, "Address") else {
                                continue;
                            };
                            let Ok(mac) = normalize_bt_mac(&raw_addr) else {
                                continue;
                            };
                            let name = prop_str(props, "Alias")
                                .or_else(|| prop_str(props, "Name"))
                                .unwrap_or_else(|| mac.clone());
                            let connected = prop_bool(props, "Connected").unwrap_or(false);
                            let trusted = prop_bool(props, "Trusted").unwrap_or(false);
                            let iap2 = has_iap2_uuid(props) || is_apple_modalias(props);
                            let rssi = props.get("RSSI").and_then(|v| i16::try_from(v).ok());
                            self.shared.known_phones.upsert(&mac, &name, iap2);
                            by_mac.insert(
                                mac.clone(),
                                ManagedPhoneInfo {
                                    preferred: pref_norm.as_deref() == Some(mac.as_str()),
                                    streaming: stream_norm.as_deref() == Some(mac.as_str()),
                                    address: mac,
                                    name,
                                    paired: true,
                                    connected,
                                    trusted,
                                    iap2,
                                    offline_saved: false,
                                    rssi,
                                },
                            );
                        }
                    }
                }
            }
        }

        for saved in self.shared.known_phones.list() {
            let mac = saved.address;
            by_mac.entry(mac.clone()).or_insert_with(|| ManagedPhoneInfo {
                preferred: pref_norm.as_deref() == Some(mac.as_str()),
                streaming: stream_norm.as_deref() == Some(mac.as_str()),
                address: mac,
                name: saved.name,
                paired: true,
                connected: false,
                trusted: false,
                iap2: saved.iap2,
                offline_saved: true,
                rssi: None,
            });
        }

        let mut list: Vec<ManagedPhoneInfo> = by_mac.into_values().collect();
        list.sort_by(|a, b| {
            b.streaming
                .cmp(&a.streaming)
                .then(b.connected.cmp(&a.connected))
                .then(b.preferred.cmp(&a.preferred))
                .then(b.iap2.cmp(&a.iap2))
                .then(a.offline_saved.cmp(&b.offline_saved))
                .then(a.name.cmp(&b.name))
        });
        list
    }

    pub async fn connect_phone(&self, raw_address: &str) -> Result<String, String> {
        let mac = normalize_bt_mac(raw_address)?;
        self.shared.manual_disconnect_hold.lock().remove(&mac);
        self.shared.last_dial_attempt.lock().remove(&mac);
        *self.shared.manual_connect_target.lock() = Some((mac.clone(), Instant::now()));

        let conn = open_system_dbus().await?;
        let adapter_path = first_adapter_path(&conn).await?;
        let dev_path = format!("{adapter_path}/dev_{}", mac.replace(':', "_"));
        let dev = zbus::Proxy::new(&conn, "org.bluez", dev_path.as_str(), "org.bluez.Device1")
            .await
            .map_err(|e| format!("蓝牙列表中未找到 {mac}: {e}"))?;
        let alias = dev
            .get_property::<String>("Alias")
            .await
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| mac.clone());
        let _ = dev.set_property("Blocked", false).await;
        let _ = dev.set_property("Trusted", true).await;
        let connected = dev.get_property::<bool>("Connected").await.unwrap_or(false);
        if !connected {
            dev.call::<_, _, ()>("Connect", &())
                .await
                .map_err(|e| format!("连接手机 {alias} 失败（请确认手机蓝牙已开且在车内）: {e}"))?;
        }
        self.shared.known_phones.upsert(&mac, &alias, true);
        self.notify_waiters();
        Ok(mac)
    }

    pub async fn disconnect_phone(&self, raw_address: &str) -> Result<String, String> {
        let mac = normalize_bt_mac(raw_address)?;
        self.shared.mark_disconnect_hold_at(&mac, Instant::now());
        {
            let mut tgt = self.shared.manual_connect_target.lock();
            if tgt.as_ref().is_some_and(|(m, _)| m.eq_ignore_ascii_case(&mac)) {
                *tgt = None;
            }
        }
        {
            let mut slot = self.shared.inbound_iap2.lock();
            if slot.as_ref().is_some_and(|l| l.address.eq_ignore_ascii_case(&mac)) {
                if let Some(old) = slot.take() {
                    old.link.close();
                }
            }
        }
        if let Ok(conn) = open_system_dbus().await {
            if let Ok(adapter_path) = first_adapter_path(&conn).await {
                let dev_path = format!("{adapter_path}/dev_{}", mac.replace(':', "_"));
                if let Ok(dev) = zbus::Proxy::new(&conn, "org.bluez", dev_path.as_str(), "org.bluez.Device1").await {
                    let _ = dev.call::<_, _, ()>("Disconnect", &()).await;
                }
            }
        }
        Ok(mac)
    }

    pub async fn forget_phone(&self, raw_address: &str) -> Result<String, String> {
        let mac = normalize_bt_mac(raw_address)?;
        self.shared.known_phones.remove(&mac);
        self.shared.manual_disconnect_hold.lock().remove(&mac);
        self.shared.fresh_paired_at.lock().remove(&mac);
        self.shared.last_dial_attempt.lock().remove(&mac);
        {
            let mut tgt = self.shared.manual_connect_target.lock();
            if tgt.as_ref().is_some_and(|(m, _)| m.eq_ignore_ascii_case(&mac)) {
                *tgt = None;
            }
        }
        {
            let mut slot = self.shared.inbound_iap2.lock();
            if slot.as_ref().is_some_and(|l| l.address.eq_ignore_ascii_case(&mac)) {
                if let Some(old) = slot.take() {
                    old.link.close();
                }
            }
        }
        if let Ok(conn) = open_system_dbus().await {
            if let Ok(adapter_path) = first_adapter_path(&conn).await {
                let dev_path = format!("{adapter_path}/dev_{}", mac.replace(':', "_"));
                if let Ok(dev) = zbus::Proxy::new(&conn, "org.bluez", dev_path.as_str(), "org.bluez.Device1").await {
                    let _ = dev.call::<_, _, ()>("Disconnect", &()).await;
                }
                if let Ok(adapter) =
                    zbus::Proxy::new(&conn, "org.bluez", adapter_path.as_str(), "org.bluez.Adapter1").await
                {
                    if let Ok(obj_path) = ObjectPath::try_from(dev_path.as_str()) {
                        let _ = adapter.call::<_, _, ()>("RemoveDevice", &(obj_path,)).await;
                    }
                }
            }
        }
        // Also purge on-disk BlueZ device directory (safe: `mac` is strictly validated XX:XX:XX:XX:XX:XX)
        let mac_disk = mac.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(adapters) = fs::read_dir("/var/lib/bluetooth") {
                for ad in adapters.flatten() {
                    let candidate = ad.path().join(&mac_disk);
                    if candidate.is_dir() && !candidate.is_symlink() {
                        let _ = fs::remove_dir_all(&candidate);
                    }
                }
            }
        })
        .await;
        Ok(mac)
    }

    pub async fn trigger_scan(&self, duration_secs: u64) -> Result<(), String> {
        let conn = open_system_dbus().await?;
        let adapter_path = first_adapter_path(&conn).await?;
        let adapter = zbus::Proxy::new(&conn, "org.bluez", adapter_path.as_str(), "org.bluez.Adapter1")
            .await
            .map_err(|e| format!("打开 BlueZ Adapter1 失败: {e}"))?;
        let _ = adapter.set_property("Powered", true).await;
        let _ = adapter.set_property("Discoverable", true).await;
        let _ = adapter.set_property("Pairable", true).await;
        let _: () = adapter
            .call("StartDiscovery", &())
            .await
            .map_err(|e| format!("开始蓝牙扫描失败: {e}"))?;

        let conn2 = conn.clone();
        let ap2 = adapter_path.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(duration_secs.clamp(4, 25))).await;
            if let Ok(ad) = zbus::Proxy::new(&conn2, "org.bluez", ap2.as_str(), "org.bluez.Adapter1").await {
                let _: Result<(), _> = ad.call("StopDiscovery", &()).await;
            }
        });
        Ok(())
    }

    pub async fn pair_device(&self, address: &str) -> Result<(), String> {
        let mac = normalize_bt_mac(address)?;
        let conn = open_system_dbus().await?;
        let adapter_path = first_adapter_path(&conn).await?;
        let dev_path = format!("{}/dev_{}", adapter_path, mac.replace(':', "_"));
        let dev = zbus::Proxy::new(&conn, "org.bluez", dev_path.as_str(), "org.bluez.Device1")
            .await
            .map_err(|e| format!("找不到设备 {mac}: {e}"))?;
        let _ = dev.set_property("Blocked", false).await;
        let _ = dev.set_property("Trusted", true).await;
        let already_paired = dev.get_property::<bool>("Paired").await.unwrap_or(false);
        if !already_paired {
            let _: () = dev
                .call("Pair", &())
                .await
                .map_err(|e| format!("蓝牙配对失败: {e}"))?;
        }
        let _ = dev.set_property("Blocked", false).await;
        let _ = dev.set_property("Trusted", true).await;
        self.shared.manual_disconnect_hold.lock().remove(&mac);
        self.shared.last_dial_attempt.lock().remove(&mac);
        *self.shared.manual_connect_target.lock() = Some((mac.clone(), Instant::now()));
        let already_connected = dev.get_property::<bool>("Connected").await.unwrap_or(false);
        if !already_connected {
            let _ = dev.call::<_, _, ()>("Connect", &()).await;
        }
        let alias = dev
            .get_property::<String>("Alias")
            .await
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| mac.clone());
        self.shared.known_phones.upsert(&mac, &alias, true);
        self.notify_waiters();
        Ok(())
    }
}

async fn first_adapter_path(conn: &zbus::Connection) -> Result<String, String> {
    let proxy = zbus::Proxy::new(conn, "org.bluez", "/", "org.freedesktop.DBus.ObjectManager")
        .await
        .map_err(|e| format!("BlueZ ObjectManager 不可用: {e}"))?;
    let objs: HashMap<zbus::zvariant::OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>> = proxy
        .call("GetManagedObjects", &())
        .await
        .map_err(|e| format!("读取 BlueZ 适配器失败: {e}"))?;
    if let Some(front) = front_adapter() {
        for (path, ifaces) in &objs {
            if path.as_str() == front && ifaces.contains_key("org.bluez.Adapter1") {
                return Ok(front);
            }
        }
    }
    for (path, ifaces) in objs {
        if ifaces.contains_key("org.bluez.Adapter1") {
            return Ok(path.to_string());
        }
    }
    Err("BlueZ 中未发现可用蓝牙适配器".to_owned())
}

fn has_iap2_uuid(map: &HashMap<String, OwnedValue>) -> bool {
    map.get("UUIDs")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| Vec::<String>::try_from(v).ok())
        .unwrap_or_default()
        .iter()
        .any(|u| u.eq_ignore_ascii_case(IAP2_UUID_STR))
}

fn is_apple_modalias(map: &HashMap<String, OwnedValue>) -> bool {
    prop_str(map, "Modalias")
        .map(|m| {
            let u = m.to_ascii_uppercase();
            u.contains("V004C") || u.contains("V05AC")
        })
        .unwrap_or(false)
}

fn prop_str(map: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    map.get(key).and_then(|v| String::try_from(v.clone()).ok())
}

fn prop_bool(map: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    map.get(key).and_then(|v| bool::try_from(v).ok())
}

fn prop_u32(map: &HashMap<String, OwnedValue>, key: &str) -> Option<u32> {
    map.get(key).and_then(|v| u32::try_from(v).ok())
}

impl Bluetooth for TeslaBluezBluetooth {
    fn radio_address(&self) -> io::Result<String> {
        let res = self.rt.block_on(async {
            let conn = open_system_dbus().await.map_err(io_err)?;
            let ap = first_adapter_path(&conn).await.map_err(io_err)?;
            let adapter = zbus::Proxy::new(&conn, "org.bluez", ap.as_str(), "org.bluez.Adapter1")
                .await
                .map_err(io_err)?;
            adapter.get_property::<String>("Address").await.map_err(io_err)
        });
        res
    }

    fn paired_devices(&self) -> io::Result<Vec<PairedDevice>> {
        self.rt.block_on(async {
            let conn = open_system_dbus().await.map_err(io_err)?;
            let proxy = zbus::Proxy::new(&conn, "org.bluez", "/", "org.freedesktop.DBus.ObjectManager")
                .await
                .map_err(io_err)?;
            let objs: HashMap<zbus::zvariant::OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>> = proxy
                .call("GetManagedObjects", &())
                .await
                .map_err(io_err)?;
            let native_front = is_native_front_bluez();
            let front_prefix = if native_front {
                front_adapter().map(|a| format!("{a}/"))
            } else {
                None
            };
            let manual_target = {
                let mut g = self.shared.manual_connect_target.lock();
                if let Some((ref mac, at)) = *g {
                    if at.elapsed() <= Duration::from_secs(30) {
                        Some(mac.clone())
                    } else {
                        *g = None;
                        None
                    }
                } else {
                    None
                }
            };
            let mut devices = Vec::new();
            for (path, ifaces) in objs {
                if let Some(ref pref) = front_prefix {
                    if !path.as_str().starts_with(pref) {
                        continue;
                    }
                }
                if let Some(props) = ifaces.get("org.bluez.Device1") {
                    if !prop_bool(props, "Paired").unwrap_or(false)
                        || prop_bool(props, "Blocked").unwrap_or(false)
                    {
                        continue;
                    }
                    let Some(address) = prop_str(props, "Address") else { continue };
                    let name = prop_str(props, "Alias")
                        .or_else(|| prop_str(props, "Name"))
                        .unwrap_or_else(|| address.clone());
                    let iap2 = has_iap2_uuid(props) || is_apple_modalias(props);
                    self.shared.known_phones.upsert(&address, &name, iap2);
                    if self.is_disconnect_held(&address) {
                        continue;
                    }
                    let connected = prop_bool(props, "Connected").unwrap_or(false);
                    let is_manual = manual_target
                        .as_deref()
                        .is_some_and(|m| m.eq_ignore_ascii_case(&address));
                    // When sharing Tesla's front Bluetooth adapter with QtCarBluetooth,
                    // wait until the iPhone has an active ACL link (or explicit manual trigger)
                    // instead of spamming 5-second baseband paging loops.
                    if native_front && !connected && !is_manual {
                        continue;
                    }
                    let mut class_of_device = prop_u32(props, "Class").unwrap_or(0);
                    if class_of_device == 0 && iap2 {
                        class_of_device = 0x5a020c; // MAJOR_CLASS_PHONE
                    }
                    devices.push(PairedDevice {
                        name,
                        address,
                        class_of_device,
                        connected,
                    });
                }
            }
            Ok(devices)
        })
    }

    fn connect_rfcomm(
        &self,
        address: &str,
        service: Uuid,
        _on_pairing: PairingObserver,
    ) -> io::Result<Box<dyn RfcommLink>> {
        let bdaddr = parse_bdaddr(address)?;
        let channel = sdp_lookup_rfcomm_channel(bdaddr, service).unwrap_or(1);
        let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, BTPROTO_RFCOMM) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let addr = SockAddrRc {
            rc_family: AF_BLUETOOTH as libc::sa_family_t,
            rc_bdaddr: bdaddr,
            rc_channel: channel,
        };
        let rc = unsafe {
            libc::connect(
                fd,
                (&addr as *const SockAddrRc).cast(),
                std::mem::size_of::<SockAddrRc>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }
        Ok(Box::new(FdRfcommLink {
            fd: Mutex::new(Some(Arc::new(unsafe { OwnedFd::from_raw_fd(fd) }))),
            closed: AtomicBool::new(false),
        }))
    }
}

enum EitherRegistrar {
    UpdateAgent(bool),
    NewHandle(BluezRegistrarHandle),
}

struct FdRfcommLink {
    fd: Mutex<Option<Arc<OwnedFd>>>,
    closed: AtomicBool,
}

impl RfcommLink for FdRfcommLink {
    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(0);
        }
        let fd_arc = {
            let g = self.fd.lock();
            match g.as_ref() {
                Some(f) => f.clone(),
                None => return Ok(0),
            }
        };
        let n = unsafe { libc::read(fd_arc.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    fn write_all(&self, mut data: &[u8]) -> io::Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "rfcomm closed"));
        }
        let fd_arc = {
            let g = self.fd.lock();
            match g.as_ref() {
                Some(f) => f.clone(),
                None => return Err(io::Error::new(io::ErrorKind::BrokenPipe, "rfcomm closed")),
            }
        };
        while !data.is_empty() {
            let n = unsafe { libc::write(fd_arc.as_raw_fd(), data.as_ptr().cast(), data.len()) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            data = &data[n as usize..];
        }
        Ok(())
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(fd_arc) = self.fd.lock().take() {
            unsafe { libc::shutdown(fd_arc.as_raw_fd(), libc::SHUT_RDWR) };
            drop(fd_arc);
        }
    }
}

fn io_err<E: std::fmt::Display>(e: E) -> io::Error {
    io::Error::other(e.to_string())
}

fn parse_bdaddr(s: &str) -> io::Result<BdAddr> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 6 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid Bluetooth MAC"));
    }
    let mut b = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        b[5 - i] = u8::from_str_radix(p, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid Bluetooth MAC hex"))?;
    }
    Ok(BdAddr { b })
}

/// Minimal pure-Rust L2CAP PSM=1 SDP ServiceSearchAttribute query to find the RFCOMM channel
/// for the 128-bit iAP2 UUID (`00000000-deca-fade-deca-deafdecacafe`).
fn sdp_lookup_rfcomm_channel(bdaddr: BdAddr, service: Uuid) -> io::Result<u8> {
    let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, BTPROTO_L2CAP) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let _guard = unsafe { OwnedFd::from_raw_fd(fd) };
    let tv = libc::timeval { tv_sec: 5, tv_usec: 0 };
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&tv as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    let addr = SockAddrL2 {
        l2_family: AF_BLUETOOTH as libc::sa_family_t,
        l2_psm: 1u16.to_le(),
        l2_bdaddr: bdaddr,
        l2_cid: 0,
        l2_bdaddr_type: 0,
    };
    if unsafe {
        libc::connect(
            fd,
            (&addr as *const SockAddrL2).cast(),
            std::mem::size_of::<SockAddrL2>() as libc::socklen_t,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }

    // Build SDP_ServiceSearchAttributeRequest (0x06) for 128-bit UUID + attr 0x0004 (ProtocolDescriptorList)
    let mut params = Vec::new();
    // ServiceSearchPattern: Sequence(18) -> UUID128(16 bytes)
    params.push(0x35);
    params.push(17);
    params.push(0x1c);
    params.extend_from_slice(service.as_bytes());
    // MaxAttributeByteCount = 1024
    params.extend_from_slice(&1024u16.to_be_bytes());
    // AttributeIDList: Sequence(3) -> uint16(0x0004)
    params.extend_from_slice(&[0x35, 0x03, 0x09, 0x00, 0x04]);
    // ContinuationState = 0
    params.push(0x00);

    let mut req = Vec::with_capacity(5 + params.len());
    req.push(0x06);
    req.extend_from_slice(&1u16.to_be_bytes());
    req.extend_from_slice(&(params.len() as u16).to_be_bytes());
    req.extend_from_slice(&params);

    if unsafe { libc::send(fd, req.as_ptr().cast(), req.len(), 0) } <= 0 {
        return Err(io::Error::last_os_error());
    }
    let mut ready = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    match unsafe { libc::poll(&mut ready, 1, 5000) } {
        -1 => return Err(io::Error::last_os_error()),
        0 => return Err(io::Error::new(io::ErrorKind::TimedOut, "SDP response timeout")),
        _ => {}
    }
    let mut resp = [0u8; 2048];
    let n = unsafe { libc::recv(fd, resp.as_mut_ptr().cast(), resp.len(), 0) };
    if n <= 7 || resp[0] != 0x07 {
        return Err(io::Error::new(io::ErrorKind::NotFound, "SDP lookup returned no record"));
    }
    // Scan response payload for RFCOMM UUID16 (0x19, 0x00, 0x03) followed by uint8 (0x08, channel)
    let body = &resp[7..(n as usize)];
    for w in body.windows(5) {
        if w[0] == 0x19 && w[1] == 0x00 && w[2] == 0x03 && w[3] == 0x08 && w[4] >= 1 && w[4] <= 30 {
            return Ok(w[4]);
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "RFCOMM channel not found in SDP"))
}
