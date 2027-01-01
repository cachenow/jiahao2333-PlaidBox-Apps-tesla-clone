//! Car-Hosted 5GHz CarPlay SoftAP (`ve-cp0`) & Embedded Routerless DHCPv4 Responder.
//!
//! Why this exists:
//! Apple Wireless CarPlay iAP2 `0x5703` always instructs iOS to join the advertised SSID as a
//! Wi-Fi Station (client). If the car connects to the iPhone's own Personal Hotspot and hands that
//! same SSID back over Bluetooth, iOS shuts down its Personal Hotspot AP to scan for itself.
//!
//! On Tesla AMD Ryzen (Qualcomm QCA6595 `cnss_pci` `phy0`):
//!   - `phy0` supports Dual-MAC DBS STA+AP concurrency (`#{ managed } <= 2, #{ AP } <= 2, #channels <= 2`)
//!     and UNII-3 5GHz channels `149..165` (`5745..5825 MHz`, `33 dBm`, zero NO-IR/DFS).
//!   - `/etc/connman/main*.conf` blacklists `ve-*` (`NetworkInterfaceBlacklist`), so naming our
//!     virtual AP interface `ve-cp0` keeps ConnMan, `wlan0` (car Wi-Fi), and `eth0.2` (car 4G LTE)
//!     100% undisturbed.
//!   - `/usr/sbin/wpa_supplicant` v2.10 (`AP-ENABLED`) runs with `-u -O /var/run/wpa_supplicant`
//!     and grants `root` full `fi.w1.wpa_supplicant1` D-Bus access.
//!   - Tesla's `dnsmasq` is built with `no-DHCP`, so we embed a pure-Rust routerless DHCPv4 server
//!     strictly bound (`SO_BINDTODEVICE`) to `ve-cp0` (`192.168.49.1/24`), omitting DHCP Option 3
//!     (Router) and Option 6 (DNS) so iOS keeps using its own 5G cellular data for internet while
//!     streaming 60fps CarPlay over 5GHz Wi-Fi.

use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::mem;
use std::net::Ipv4Addr;
use std::os::fd::RawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use parking_lot::Mutex;
use serde::Serialize;
use zbus::zvariant::{OwnedObjectPath, Value};

pub const CAR_AP_IFACE: &str = "ve-cp0";
pub const CAR_AP_IPV4: Ipv4Addr = Ipv4Addr::new(192, 168, 49, 1);
pub const CAR_AP_SUBNET_CIDR: &str = "192.168.49.1/24";
const CAR_AP_BROADCAST: Ipv4Addr = Ipv4Addr::new(192, 168, 49, 255);
const CAR_AP_NETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
const DHCP_LEASE_SECS: u32 = 43_200; // 12 hours
const DHCP_MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];

#[derive(Clone, Debug, Serialize)]
pub struct CarSoftApStatus {
    pub supported: bool,
    pub active: bool,
    pub is_tcu_sap: bool,
    pub iface: String,
    pub ssid: String,
    pub channel: u8,
    pub frequency_mhz: u32,
    pub band: String,
    pub ipv4: String,
    pub bssid: Option<String>,
    pub dhcp_leases: usize,
    pub last_client_ip: Option<String>,
    pub error: Option<String>,
}

impl CarSoftApStatus {
    pub fn idle() -> Self {
        let is_tcu = detect_softap_phy().is_none() && is_tcu_wifi_platform();
        Self {
            supported: is_softap_supported(),
            active: false,
            is_tcu_sap: is_tcu,
            iface: if is_tcu { "wlan1".to_owned() } else { CAR_AP_IFACE.to_owned() },
            ssid: String::new(),
            channel: 0,
            frequency_mhz: 0,
            band: String::new(),
            ipv4: if is_tcu { String::new() } else { CAR_AP_IPV4.to_string() },
            bssid: None,
            dhcp_leases: 0,
            last_client_ip: None,
            error: None,
        }
    }

    pub fn bssid_bytes(&self) -> Option<[u8; 6]> {
        let s = self.bssid.as_deref()?;
        parse_mac_bytes(s)
    }
}

fn is_valid_phy_name(name: &str) -> bool {
    name.strip_prefix("phy")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

pub fn detect_softap_phy_in(wlan0_phy_link: &Path, ieee80211_dir: &Path) -> Option<String> {
    // 1. Prefer the exact phy backing wlan0 (e.g. phy0 or dynamic phy95 on 2026.26.300.12+).
    //    On vehicles where wlan0 is a VLAN (wlan0@eth0) with no MCU radio (e.g. Model Y L),
    //    phy80211 does not exist and step 2 also yields None.
    if let Ok(target) = fs::read_link(wlan0_phy_link) {
        if let Some(name) = target.file_name().and_then(|s| s.to_str()) {
            if is_valid_phy_name(name) && ieee80211_dir.join(name).exists() {
                return Some(name.to_owned());
            }
        }
    }
    // 2. Fallback: scan /sys/class/ieee80211/phy* deduplicating by canonical target path
    //    (coexists cleanly with any external /run/fakephy bind-mount aliases).
    let rd = fs::read_dir(ieee80211_dir).ok()?;
    let mut entries: Vec<(String, Option<std::path::PathBuf>)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if !is_valid_phy_name(&name) {
                return None;
            }
            let canon = fs::canonicalize(e.path()).ok();
            Some((name, canon))
        })
        .collect();
    if entries.is_empty() {
        return None;
    }
    entries.sort_by(|a, b| {
        let na = a.0.strip_prefix("phy").and_then(|s| s.parse::<u32>().ok()).unwrap_or(u32::MAX);
        let nb = b.0.strip_prefix("phy").and_then(|s| s.parse::<u32>().ok()).unwrap_or(u32::MAX);
        na.cmp(&nb).then_with(|| a.0.cmp(&b.0))
    });
    let mut unique: Vec<String> = Vec::new();
    let mut seen_canon: Vec<std::path::PathBuf> = Vec::new();
    for (name, canon) in entries {
        if let Some(c) = canon {
            if seen_canon.contains(&c) {
                continue;
            }
            seen_canon.push(c);
        }
        unique.push(name);
    }
    unique.into_iter().next()
}

pub fn detect_softap_phy() -> Option<String> {
    if !Path::new("/usr/sbin/iw").exists() || system_dbus_socket_path().is_none() {
        return None;
    }
    detect_softap_phy_in(
        Path::new("/sys/class/net/wlan0/phy80211"),
        Path::new("/sys/class/ieee80211"),
    )
}

pub fn is_tcu_wifi_platform() -> bool {
    if std::env::var_os("CARPLAY_TEST_TCU_SAP_BUS_ADDR").is_some() {
        return true;
    }
    Path::new("/sys/bus/platform/devices/TCU0001:00").exists()
}

pub fn is_bcmdhd_driver() -> bool {
    if Path::new("/sys/module/bcmdhd").is_dir() {
        return true;
    }
    fs::read_to_string("/var/lib/wifi-bt-module-name")
        .map(|s| s.trim().to_ascii_uppercase().starts_with("BCM"))
        .unwrap_or(false)
}

pub fn is_softap_supported() -> bool {
    if detect_softap_phy().is_some() {
        return true;
    }
    is_tcu_wifi_platform()
        && (std::env::var_os("CARPLAY_TEST_TCU_SAP_BUS_ADDR").is_some()
            || system_dbus_socket_path().is_some())
}

const CONNMAN_DEST: &str = "com.tesla.ConnmanDbus";
const CONNMAN_PATH: &str = "/ConnmanDbus";
const CONNMAN_IFACE: &str = "com.tesla.ConnmanDbus";

async fn open_tcu_connman_dbus() -> Result<zbus::Connection, String> {
    if let Ok(addr) = std::env::var("CARPLAY_TEST_TCU_SAP_BUS_ADDR") {
        let clean = addr.trim();
        if !clean.is_empty() {
            return zbus::connection::Builder::address(clean)
                .map_err(|e| format!("无效测试 D-Bus 地址: {e}"))?
                .build()
                .await
                .map_err(|e| format!("连接测试 TCU ConnmanDbus 失败: {e}"));
        }
    }
    open_system_dbus().await
}

async fn tcu_get_sap_enabled() -> Result<bool, String> {
    let conn = open_tcu_connman_dbus().await?;
    let proxy = zbus::Proxy::new(
        &conn,
        CONNMAN_DEST,
        CONNMAN_PATH,
        "org.freedesktop.DBus.Properties",
    )
    .await
    .map_err(|e| format!("打开 ConnmanDbus Properties 失败: {e}"))?;
    let val: zbus::zvariant::OwnedValue = tokio::time::timeout(
        Duration::from_secs(4),
        proxy.call("Get", &(CONNMAN_IFACE, "SapEnabled")),
    )
    .await
    .map_err(|_| "读取 ConnmanDbus SapEnabled 超时".to_owned())?
    .map_err(|e| format!("读取 ConnmanDbus SapEnabled 失败: {e}"))?;
    bool::try_from(&val).map_err(|e| format!("SapEnabled 类型异常: {e}"))
}

async fn tcu_get_sap_string(prop: &str) -> Result<String, String> {
    let conn = open_tcu_connman_dbus().await?;
    let proxy = zbus::Proxy::new(
        &conn,
        CONNMAN_DEST,
        CONNMAN_PATH,
        "org.freedesktop.DBus.Properties",
    )
    .await
    .map_err(|e| format!("打开 ConnmanDbus Properties 失败: {e}"))?;
    let val: zbus::zvariant::OwnedValue = tokio::time::timeout(
        Duration::from_secs(4),
        proxy.call("Get", &(CONNMAN_IFACE, prop)),
    )
    .await
    .map_err(|_| format!("读取 ConnmanDbus {prop} 超时"))?
    .map_err(|e| format!("读取 ConnmanDbus {prop} 失败: {e}"))?;
    String::try_from(val).map_err(|e| format!("{prop} 类型异常: {e}"))
}

fn channel_to_freq_mhz(ch: u8) -> u32 {
    match ch {
        1..=13 => 2407 + (ch as u32) * 5,
        14 => 2484,
        32..=177 => 5000 + (ch as u32) * 5,
        _ => 0,
    }
}

async fn tcu_get_sap_channel() -> u8 {
    let Ok(conn) = open_tcu_connman_dbus().await else {
        return 0;
    };
    let Ok(proxy) = zbus::Proxy::new(
        &conn,
        CONNMAN_DEST,
        CONNMAN_PATH,
        "org.freedesktop.DBus.Properties",
    )
    .await
    else {
        return 0;
    };
    let Ok(Ok(val)) = tokio::time::timeout(
        Duration::from_secs(3),
        proxy.call::<_, _, zbus::zvariant::OwnedValue>("Get", &(CONNMAN_IFACE, "SapChannel")),
    )
    .await
    else {
        return 0;
    };
    u8::try_from(&val)
        .ok()
        .or_else(|| u16::try_from(&val).ok().and_then(|v| u8::try_from(v).ok()))
        .or_else(|| u32::try_from(&val).ok().and_then(|v| u8::try_from(v).ok()))
        .or_else(|| i32::try_from(&val).ok().and_then(|v| u8::try_from(v).ok()))
        .or_else(|| u64::try_from(&val).ok().and_then(|v| u8::try_from(v).ok()))
        .or_else(|| i64::try_from(&val).ok().and_then(|v| u8::try_from(v).ok()))
        .or_else(|| String::try_from(val).ok().and_then(|s| s.trim().parse::<u8>().ok()))
        .unwrap_or(0)
}

async fn tcu_get_sap_credentials() -> Result<(String, String), String> {
    let ssid = tcu_get_sap_string("SapSsid").await?.trim().to_owned();
    let pwd = tcu_get_sap_string("SapPwd").await?;
    if ssid.is_empty() || ssid.len() > 32 {
        return Err("TCU 原厂热点 SSID 为空或长度非法".to_owned());
    }
    if pwd.len() < 8 || pwd.len() > 63 {
        return Err("TCU 原厂热点密码长度非法".to_owned());
    }
    Ok((ssid, pwd))
}

async fn tcu_toggle_sap(enabled: bool) -> Result<(), String> {
    let conn = open_tcu_connman_dbus().await?;
    let proxy = zbus::Proxy::new(&conn, CONNMAN_DEST, CONNMAN_PATH, CONNMAN_IFACE)
        .await
        .map_err(|e| format!("打开 ConnmanDbus 失败: {e}"))?;
    let _: () = tokio::time::timeout(
        Duration::from_secs(10),
        proxy.call("ToggleSap", &(enabled,)),
    )
    .await
    .map_err(|_| format!("ConnmanDbus ToggleSap({enabled}) 超时"))?
    .map_err(|e| format!("ConnmanDbus ToggleSap({enabled}) 失败: {e}"))?;
    Ok(())
}

pub(crate) fn parse_proc_net_vlan_is_tcu_sap(text: &str) -> bool {
    let mut has_vid_22 = false;
    let mut has_dev_eth0 = false;
    for line in text.lines() {
        let t = line.trim();
        if let Some(pos) = t.find("VID:") {
            let after = t[pos + 4..].trim();
            if after.split_whitespace().next() == Some("22") {
                has_vid_22 = true;
            }
        }
        if let Some(rest) = t.strip_prefix("Device:") {
            if rest.trim() == "eth0" {
                has_dev_eth0 = true;
            }
        }
    }
    has_vid_22 && has_dev_eth0
}

#[cfg(target_os = "linux")]
fn is_iface_tcu_vlan22(ifname: &str) -> bool {
    if ifname.is_empty() || ifname.len() >= 24 {
        return false;
    }
    // Primary path: read-only `/proc/net/vlan/<ifname>` (zero risk of mutating kernel VLAN state)
    if let Ok(proc_text) = fs::read_to_string(format!("/proc/net/vlan/{ifname}")) {
        return parse_proc_net_vlan_is_tcu_sap(&proc_text);
    }

    // Fallback: Linux `<uapi/linux/if_vlan.h>` `SIOCGIFVLAN` read-only queries (`8` & `9`)
    #[repr(C)]
    struct VlanIoctlArgs {
        cmd: libc::c_int,
        device1: [libc::c_char; 24],
        u_bytes: [u8; 24],
        vlan_qos: libc::c_short,
    }
    const SIOCGIFVLAN: libc::c_ulong = 0x8982;
    const GET_VLAN_REALDEV_NAME_CMD: libc::c_int = 8;
    const GET_VLAN_VID_CMD: libc::c_int = 9;

    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd >= 0 {
        let _sock = OwnedSock(fd);
        let mut req: VlanIoctlArgs = unsafe { mem::zeroed() };
        req.cmd = GET_VLAN_VID_CMD;
        for (idx, b) in ifname.bytes().enumerate() {
            req.device1[idx] = b as libc::c_char;
        }
        let rc_vid = unsafe { libc::ioctl(fd, SIOCGIFVLAN as libc::Ioctl, &mut req) };
        if rc_vid == 0 {
            let vid = u32::from_ne_bytes([req.u_bytes[0], req.u_bytes[1], req.u_bytes[2], req.u_bytes[3]]);
            if vid != 22 {
                return false;
            }
            req.u_bytes = [0u8; 24];
            req.cmd = GET_VLAN_REALDEV_NAME_CMD;
            let rc_dev = unsafe { libc::ioctl(fd, SIOCGIFVLAN as libc::Ioctl, &mut req) };
            if rc_dev == 0 {
                let nul = req.u_bytes.iter().position(|&b| b == 0).unwrap_or(req.u_bytes.len());
                if let Ok(realdev) = std::str::from_utf8(&req.u_bytes[..nul]) {
                    return realdev == "eth0";
                }
            }
        }
    }
    false
}

#[cfg(not(target_os = "linux"))]
fn is_iface_tcu_vlan22(_ifname: &str) -> bool {
    false
}

fn discover_tcu_sap_interface() -> Option<(String, Ipv4Addr)> {
    if std::env::var_os("CARPLAY_TEST_TCU_SAP_BUS_ADDR").is_some() {
        if let Ok(mock_if) = std::env::var("CARPLAY_TEST_TCU_SAP_IFACE") {
            let mock_ip = std::env::var("CARPLAY_TEST_TCU_SAP_IP")
                .ok()
                .and_then(|s| s.trim().parse::<Ipv4Addr>().ok())
                .unwrap_or(Ipv4Addr::new(192, 168, 22, 2));
            let clean = mock_if.trim();
            if !clean.is_empty() {
                return Some((clean.to_owned(), mock_ip));
            }
        }
    }
    let ifaces = if_addrs::get_if_addrs().ok()?;
    for iface in ifaces {
        if iface.is_loopback() {
            continue;
        }
        let std::net::IpAddr::V4(v4) = iface.ip() else {
            continue;
        };
        if v4.is_link_local() || v4.is_unspecified() {
            continue;
        }
        let oct = v4.octets();
        // Exclude Tesla internal APE/Gateway subnets (192.168.90..=93.x)
        if oct[0] == 192 && oct[1] == 168 && (90..=93).contains(&oct[2]) {
            continue;
        }
        if is_iface_tcu_vlan22(&iface.name) {
            return Some((iface.name, v4));
        }
    }
    None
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

fn parse_mac_bytes(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut out = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        out[i] = u8::from_str_radix(p, 16).ok()?;
    }
    Some(out)
}

fn format_mac(b: [u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5]
    )
}

fn derive_ap_mac() -> [u8; 6] {
    let mut base = fs::read_to_string("/sys/class/net/wlan0/address")
        .ok()
        .and_then(|s| parse_mac_bytes(&s))
        .unwrap_or([0x4c, 0xfc, 0xaa, 0x49, 0x16, 0xd9]);
    // Locally administered unicast MAC distinct from wlan0 and p2p0
    base[0] = (base[0] | 0x02) & 0xfe;
    base[5] ^= 0x35;
    base
}

fn run_cmd(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn run_cmd_capture(bin: &str, args: &[&str]) -> (bool, String) {
    match Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => {
            let ok = out.status.success();
            let err_s = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            let out_s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            let detail = if !err_s.is_empty() {
                err_s
            } else if !out_s.is_empty() {
                out_s
            } else {
                format!("exit={:?}", out.status.code())
            };
            (ok, detail)
        }
        Err(e) => (false, e.to_string()),
    }
}

/// Safely removes `ve-cp0` on both Qualcomm `QCA6595` and Broadcom `BCM4359` (`bcmdhd`).
/// Broadcom's `wl_cfg80211_del_virtual_iface` returns `-EPERM` (`Operation not permitted`) if
/// you delete a virtual interface while `UP` or in `type managed` mode. Bringing the link `down`
/// and switching to `type __ap` before `iw dev ve-cp0 del` guarantees clean removal.
fn teardown_virtual_ap_iface(iface: &str, on_log: Option<&(dyn Fn(String) + Send + Sync)>) -> bool {
    let sys_net = format!("/sys/class/net/{iface}");
    if !Path::new(&sys_net).exists() {
        return true;
    }
    let _ = run_cmd("/sbin/ip", &["link", "set", "dev", iface, "down"]);
    let (ok_direct, err_direct) = run_cmd_capture("/usr/sbin/iw", &["dev", iface, "del"]);
    if ok_direct || !Path::new(&sys_net).exists() {
        return true;
    }
    // bcmdhd workaround: switch downed VIF to `__ap` before deleting
    let _ = run_cmd("/sbin/ip", &["link", "set", "dev", iface, "down"]);
    let (ok_type, err_type) = run_cmd_capture("/usr/sbin/iw", &["dev", iface, "set", "type", "__ap"]);
    let (ok_del2, err_del2) = run_cmd_capture("/usr/sbin/iw", &["dev", iface, "del"]);
    if ok_del2 || !Path::new(&sys_net).exists() {
        return true;
    }
    if let Some(log) = on_log {
        log(format!(
            "[车载热点] 删除残留虚拟网卡 {iface} 失败: del1=({err_direct}) set_type_ap=({ok_type}:{err_type}) del2=({err_del2})"
        ));
    }
    false
}

#[derive(Debug, Clone, Copy, Default)]
struct Wlan0LinkInfo {
    connected: bool,
    freq_mhz: Option<u32>,
    beacon_int: Option<u32>,
}

fn read_wlan0_link() -> Wlan0LinkInfo {
    let mut info = Wlan0LinkInfo::default();
    let Ok(out) = Command::new("/usr/sbin/iw")
        .args(["dev", "wlan0", "link"])
        .output()
    else {
        return info;
    };
    if !out.status.success() {
        return info;
    }
    let txt = String::from_utf8_lossy(&out.stdout);
    let trimmed = txt.trim();
    if trimmed.starts_with("Connected to ") {
        info.connected = true;
    }
    for line in txt.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("freq:") {
            if let Some(f) = rest.trim().split('.').next().and_then(|s| s.parse::<u32>().ok()) {
                if (2412..=2484).contains(&f) || (5180..=5885).contains(&f) {
                    info.freq_mhz = Some(f);
                }
            }
        } else if let Some(rest) = t.strip_prefix("int:") {
            if let Some(bi) = rest.split_whitespace().next().and_then(|s| s.parse::<u32>().ok()) {
                if (15..=1000).contains(&bi) {
                    info.beacon_int = Some(bi);
                }
            }
        }
    }
    if info.connected && info.freq_mhz.is_none() {
        if let Some(iw_info) = read_iw_ap_info("wlan0") {
            if iw_info.frequency_mhz > 0 {
                info.freq_mhz = Some(iw_info.frequency_mhz);
            }
        }
    }
    info
}

pub(crate) fn parse_phy_capabilities(phy_info: &str) -> (Option<u32>, Vec<u32>) {
    let mut max_channels: Option<u32> = None;
    let mut allowed_freqs: Vec<u32> = Vec::new();
    for raw in phy_info.lines() {
        let t = raw.trim();
        if t.contains("managed") && t.contains("AP") {
            if let Some(pos) = t.find("#channels <=") {
                let after = t[pos + "#channels <=".len()..].trim();
                if let Some(n) = after
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
                    .and_then(|s| s.parse::<u32>().ok())
                {
                    max_channels = Some(max_channels.map_or(n, |cur| cur.max(n)));
                }
            }
        }
        if let Some(rest) = t.strip_prefix("* ") {
            if let Some(mhz_pos) = rest.find(" MHz [") {
                let f_str = rest[..mhz_pos].trim().split('.').next().unwrap_or("");
                if let Ok(freq) = f_str.parse::<u32>() {
                    let lower = t.to_ascii_lowercase();
                    let usable = !lower.contains("disabled")
                        && !lower.contains("no ir")
                        && !lower.contains("radar")
                        && !lower.contains("passive scan")
                        && ((2412..=2472).contains(&freq) || (5180..=5825).contains(&freq));
                    if usable && !allowed_freqs.contains(&freq) {
                        allowed_freqs.push(freq);
                    }
                }
            }
        }
    }
    (max_channels, allowed_freqs)
}

fn read_phy_capabilities(phy_name: &str) -> (Option<u32>, Vec<u32>) {
    let Ok(out) = Command::new("/usr/sbin/iw")
        .args(["phy", phy_name, "info"])
        .output()
    else {
        return (None, Vec::new());
    };
    if !out.status.success() {
        return (None, Vec::new());
    }
    parse_phy_capabilities(&String::from_utf8_lossy(&out.stdout))
}

pub(crate) fn plan_softap_frequencies(
    wlan0_freq: Option<u32>,
    single_channel_phy: bool,
    allowed_freqs: &[u32],
) -> Vec<u32> {
    let mut freqs: Vec<u32> = Vec::new();
    let is_allowed = |f: u32| allowed_freqs.is_empty() || allowed_freqs.contains(&f);
    let push_uniq = |list: &mut Vec<u32>, f: u32| {
        if !list.contains(&f) {
            list.push(f);
        }
    };

    if single_channel_phy {
        if let Some(f) = wlan0_freq {
            // Single-channel STA+AP radios (e.g. Broadcom BCM4359) MUST lock to wlan0's exact
            // channel regardless of whether wlan0 is on 2.4 GHz or 5 GHz.
            return vec![f];
        }
        for &cand in &[5745u32, 5805, 5180, 2437, 2412, 2462] {
            if is_allowed(cand) {
                push_uniq(&mut freqs, cand);
            }
        }
        if freqs.is_empty() {
            for &f in allowed_freqs {
                push_uniq(&mut freqs, f);
            }
        }
        if freqs.is_empty() {
            freqs.extend_from_slice(&[5745, 2437]);
        }
        return freqs;
    }

    if let Some(f5) = wlan0_freq.filter(|&f| f >= 5000) {
        // Dual-MAC DBS radio (QCA6595): try same-channel 5GHz SCC first, then 2.4GHz DBS MAC.
        push_uniq(&mut freqs, f5);
        for &cand in &[2437u32, 2412, 5745] {
            if is_allowed(cand) {
                push_uniq(&mut freqs, cand);
            }
        }
    } else {
        for &cand in &[5745u32, 5805, 5180, 2437, 2412] {
            if is_allowed(cand) {
                push_uniq(&mut freqs, cand);
            }
        }
        if freqs.is_empty() {
            freqs.extend_from_slice(&[5745, 5805, 2437]);
        }
    }
    freqs
}

fn freq_to_channel(freq_mhz: u32) -> u8 {
    match freq_mhz {
        2412..=2472 if (freq_mhz - 2407) % 5 == 0 => ((freq_mhz - 2407) / 5) as u8,
        2484 => 14,
        5160..=5895 if (freq_mhz - 5000) % 5 == 0 => ((freq_mhz - 5000) / 5) as u8,
        _ => 0,
    }
}

#[derive(Debug, Clone)]
struct IwApInfo {
    is_ap: bool,
    channel: u8,
    frequency_mhz: u32,
    addr: Option<String>,
}

fn read_iw_ap_info(iface: &str) -> Option<IwApInfo> {
    let out = Command::new("/usr/sbin/iw")
        .args(["dev", iface, "info"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let txt = String::from_utf8_lossy(&out.stdout);
    let mut is_ap = false;
    let mut channel = 0u8;
    let mut frequency_mhz = 0u32;
    let mut addr = None;
    for line in txt.lines() {
        let t = line.trim();
        if t == "type AP" {
            is_ap = true;
        } else if let Some(rest) = t.strip_prefix("addr ") {
            let m = rest.trim();
            if parse_mac_bytes(m).is_some() {
                addr = Some(m.to_ascii_lowercase());
            }
        } else if let Some(rest) = t.strip_prefix("channel ") {
            // e.g. "channel 149 (5745 MHz), width: 20 MHz, center1: 5745 MHz"
            let mut parts = rest.split_whitespace();
            if let Some(ch_s) = parts.next() {
                channel = ch_s.parse::<u8>().unwrap_or(0);
            }
            if let Some(open) = rest.find('(') {
                let after = &rest[open + 1..];
                if let Some(f_s) = after.split_whitespace().next() {
                    frequency_mhz = f_s.parse::<u32>().unwrap_or(0);
                }
            }
        }
    }
    Some(IwApInfo {
        is_ap,
        channel,
        frequency_mhz,
        addr,
    })
}

fn iface_has_ipv4(iface: &str, target: Ipv4Addr) -> bool {
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return false;
    };
    ifaces
        .into_iter()
        .any(|i| i.name == iface && i.ip() == std::net::IpAddr::V4(target))
}

async fn wpa_remove_iface(ifname: &str) {
    let Ok(conn) = open_system_dbus().await else { return };
    let Ok(root) = zbus::Proxy::new(
        &conn,
        "fi.w1.wpa_supplicant1",
        "/fi/w1/wpa_supplicant1",
        "fi.w1.wpa_supplicant1",
    )
    .await
    else {
        return;
    };
    if let Ok(path) = root.call::<_, _, OwnedObjectPath>("GetInterface", &(ifname,)).await {
        let _: Result<(), _> = root.call("RemoveInterface", &(path,)).await;
    }
}

async fn wpa_ensure_iface(ifname: &str) -> Result<OwnedObjectPath, String> {
    let conn = open_system_dbus().await?;
    let root = zbus::Proxy::new(
        &conn,
        "fi.w1.wpa_supplicant1",
        "/fi/w1/wpa_supplicant1",
        "fi.w1.wpa_supplicant1",
    )
    .await
    .map_err(|e| format!("无法连接 wpa_supplicant D-Bus: {e}"))?;

    if let Ok(existing) = root.call::<_, _, OwnedObjectPath>("GetInterface", &(ifname,)).await {
        return Ok(existing);
    }

    let mut args: HashMap<&str, Value<'_>> = HashMap::new();
    args.insert("Ifname", Value::from(ifname));
    args.insert("Driver", Value::from("nl80211"));
    root.call::<_, _, OwnedObjectPath>("CreateInterface", &(args,))
        .await
        .map_err(|e| format!("wpa_supplicant CreateInterface({ifname}) 失败: {e}"))
}

async fn wpa_iface_is_completed(if_path: &OwnedObjectPath) -> bool {
    let Ok(conn) = open_system_dbus().await else {
        return false;
    };
    let Ok(iface) = zbus::Proxy::new(
        &conn,
        "fi.w1.wpa_supplicant1",
        if_path.as_str(),
        "fi.w1.wpa_supplicant1.Interface",
    )
    .await
    else {
        return false;
    };
    iface
        .get_property::<String>("State")
        .await
        .map(|s| s.eq_ignore_ascii_case("completed"))
        .unwrap_or(false)
}

async fn wpa_configure_ap_dbus(
    if_path: &OwnedObjectPath,
    ssid: &str,
    passphrase: &str,
    freq_mhz: u32,
    beacon_int: Option<u32>,
    narrow_20mhz: bool,
) -> Result<(), String> {
    let conn = open_system_dbus().await?;
    let iface = zbus::Proxy::new(
        &conn,
        "fi.w1.wpa_supplicant1",
        if_path.as_str(),
        "fi.w1.wpa_supplicant1.Interface",
    )
    .await
    .map_err(|e| format!("打开 wpa_supplicant Interface 失败: {e}"))?;

    let _: Result<(), _> = iface.call("RemoveAllNetworks", &()).await;
    // Keep default ap_scan=1: wpa_supplicant v2.10 handles mode=2 AP directly under nl80211
    // and warns that ap_scan=2 can break nl80211 concurrency.

    let build_net_args = |with_ht20: bool, with_bi: bool| {
        let mut net_args: HashMap<&str, Value<'_>> = HashMap::new();
        // In wpa_supplicant D-Bus `set_network_properties`, `ssid` & `psk` strings are auto-quoted.
        net_args.insert("ssid", Value::from(ssid));
        net_args.insert("mode", Value::I32(2));
        net_args.insert("frequency", Value::I32(freq_mhz as i32));
        net_args.insert("key_mgmt", Value::from("WPA-PSK"));
        net_args.insert("proto", Value::from("RSN"));
        net_args.insert("pairwise", Value::from("CCMP"));
        net_args.insert("group", Value::from("CCMP"));
        net_args.insert("psk", Value::from(passphrase));
        if with_ht20 {
            net_args.insert("ht40", Value::I32(0));
            net_args.insert("max_oper_chwidth", Value::I32(0));
        }
        if with_bi {
            if let Some(bi) = beacon_int.filter(|&b| (15..=1000).contains(&b)) {
                net_args.insert("beacon_int", Value::I32(bi as i32));
            }
        }
        net_args
    };

    let want_bi = beacon_int.is_some();
    let net_path: OwnedObjectPath = match iface
        .call("AddNetwork", &(build_net_args(narrow_20mhz, want_bi),))
        .await
    {
        Ok(p) => p,
        Err(_) if narrow_20mhz => match iface.call("AddNetwork", &(build_net_args(false, want_bi),)).await {
            Ok(p) => p,
            Err(_) if want_bi => iface
                .call("AddNetwork", &(build_net_args(false, false),))
                .await
                .map_err(|e| format!("wpa_supplicant AddNetwork 失败: {e}"))?,
            Err(e) => return Err(format!("wpa_supplicant AddNetwork 失败: {e}")),
        },
        Err(_) if want_bi => iface
            .call("AddNetwork", &(build_net_args(false, false),))
            .await
            .map_err(|e| format!("wpa_supplicant AddNetwork 失败: {e}"))?,
        Err(e) => return Err(format!("wpa_supplicant AddNetwork 失败: {e}")),
    };

    let net = zbus::Proxy::new(
        &conn,
        "fi.w1.wpa_supplicant1",
        net_path.as_str(),
        "fi.w1.wpa_supplicant1.Network",
    )
    .await
    .map_err(|e| format!("打开 wpa_supplicant Network 失败: {e}"))?;
    let _ = net.set_property("Enabled", true).await;

    let _: () = iface
        .call("SelectNetwork", &(net_path,))
        .await
        .map_err(|e| format!("wpa_supplicant SelectNetwork 失败: {e}"))?;
    Ok(())
}

fn wpa_cli_cmd(iface: &str, args: &[&str]) -> Option<String> {
    if !Path::new("/usr/sbin/wpa_cli").exists() {
        return None;
    }
    let out = Command::new("/usr/sbin/wpa_cli")
        .args(["-p", "/var/run/wpa_supplicant", "-i", iface])
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn wpa_configure_ap_cli(iface: &str, ssid: &str, passphrase: &str, freq_mhz: u32) -> bool {
    let sock_path = format!("/var/run/wpa_supplicant/{iface}");
    if !Path::new(&sock_path).exists() {
        return false;
    }
    let _ = wpa_cli_cmd(iface, &["remove_network", "all"]);
    let Some(id_raw) = wpa_cli_cmd(iface, &["add_network"]) else {
        return false;
    };
    let Some(id) = id_raw.lines().last().map(str::trim).filter(|s| s.chars().all(|c| c.is_ascii_digit()) && !s.is_empty()) else {
        return false;
    };
    let quoted_ssid = format!("\"{ssid}\"");
    let quoted_psk = format!("\"{passphrase}\"");
    let freq_s = freq_mhz.to_string();
    let _ = wpa_cli_cmd(iface, &["ap_scan", "2"]);
    let _ = wpa_cli_cmd(iface, &["set_network", id, "ssid", &quoted_ssid]);
    let _ = wpa_cli_cmd(iface, &["set_network", id, "mode", "2"]);
    let _ = wpa_cli_cmd(iface, &["set_network", id, "frequency", &freq_s]);
    let _ = wpa_cli_cmd(iface, &["set_network", id, "key_mgmt", "WPA-PSK"]);
    let _ = wpa_cli_cmd(iface, &["set_network", id, "proto", "RSN"]);
    let _ = wpa_cli_cmd(iface, &["set_network", id, "pairwise", "CCMP"]);
    let _ = wpa_cli_cmd(iface, &["set_network", id, "group", "CCMP"]);
    let _ = wpa_cli_cmd(iface, &["set_network", id, "psk", &quoted_psk]);
    let _ = wpa_cli_cmd(iface, &["enable_network", id]);
    wpa_cli_cmd(iface, &["select_network", id]).is_some()
}

// ---------------- Embedded Pure-Rust Routerless DHCPv4 Server ----------------

struct DhcpState {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

struct OwnedSock(RawFd);
impl Drop for OwnedSock {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe { libc::close(self.0) };
            self.0 = -1;
        }
    }
}

fn fnv1a_mac(mac: &[u8; 6]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in mac {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

pub fn assign_client_ipv4(mac: &[u8; 6]) -> Ipv4Addr {
    let last_octet = 20u8 + (fnv1a_mac(mac) % 180) as u8;
    Ipv4Addr::new(192, 168, 49, last_octet)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DhcpReply {
    msg_type: u8,
    assigned_ip: Ipv4Addr,
    dest_ip: Ipv4Addr,
    bytes: Vec<u8>,
}

/// Parses a DHCPv4 request packet and builds a routerless (no Option 3 / no Option 6)
/// DHCPOFFER / DHCPACK / DHCPNAK response so iOS preserves its 5G cellular internet route.
fn build_dhcp_reply(req: &[u8]) -> Option<DhcpReply> {
    if req.len() < 244 {
        return None;
    }
    // op=BOOTREQUEST(1), htype=Ethernet(1), hlen=6
    if req[0] != 1 || req[1] != 1 || req[2] != 6 {
        return None;
    }
    if req[236..240] != DHCP_MAGIC_COOKIE {
        return None;
    }

    let mut chaddr = [0u8; 6];
    chaddr.copy_from_slice(&req[28..34]);
    let ciaddr = Ipv4Addr::new(req[12], req[13], req[14], req[15]);

    let mut msg_type: Option<u8> = None;
    let mut requested_ip: Option<Ipv4Addr> = None;
    let mut server_id: Option<Ipv4Addr> = None;

    let mut i = 240usize;
    while i < req.len() {
        let code = req[i];
        if code == 0 {
            i += 1;
            continue;
        }
        if code == 255 {
            break;
        }
        if i + 1 >= req.len() {
            break;
        }
        let len = req[i + 1] as usize;
        if i + 2 + len > req.len() {
            break;
        }
        let val = &req[i + 2..i + 2 + len];
        match code {
            53 if len >= 1 => msg_type = Some(val[0]),
            50 if len == 4 => requested_ip = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3])),
            54 if len == 4 => server_id = Some(Ipv4Addr::new(val[0], val[1], val[2], val[3])),
            _ => {}
        }
        i += 2 + len;
    }

    let kind = msg_type?;
    if kind != 1 && kind != 3 {
        // Only handle DHCPDISCOVER (1) and DHCPREQUEST (3)
        return None;
    }
    if let Some(sid) = server_id {
        if sid != CAR_AP_IPV4 {
            return None;
        }
    }

    let default_ip = assign_client_ipv4(&chaddr);
    let (reply_type, yiaddr) = if kind == 1 {
        (2u8, default_ip) // DHCPOFFER
    } else {
        // DHCPREQUEST: honor valid 192.168.49.x IP, or send DHCPNAK if client asked for foreign subnet
        let candidate = requested_ip.or_else(|| if !ciaddr.is_unspecified() { Some(ciaddr) } else { None });
        match candidate {
            Some(rip) => {
                let o = rip.octets();
                if o[0] == 192 && o[1] == 168 && o[2] == 49 && (2..=250).contains(&o[3]) {
                    (5u8, rip) // DHCPACK
                } else {
                    (6u8, Ipv4Addr::UNSPECIFIED) // DHCPNAK -> forces fast DISCOVER
                }
            }
            None => (5u8, default_ip),
        }
    };

    let mut out = vec![0u8; 300];
    out[0] = 2; // BOOTREPLY
    out[1] = 1; // Ethernet
    out[2] = 6; // MAC len
    out[3] = 0; // hops
    out[4..8].copy_from_slice(&req[4..8]); // xid
    out[10..12].copy_from_slice(&req[10..12]); // flags
    if reply_type != 6 {
        out[16..20].copy_from_slice(&yiaddr.octets()); // yiaddr
        out[20..24].copy_from_slice(&CAR_AP_IPV4.octets()); // siaddr
    }
    out[28..44].copy_from_slice(&req[28..44]); // chaddr
    out[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);

    let mut pos = 240usize;
    let mut push_opt = |code: u8, data: &[u8]| {
        if pos + 2 + data.len() + 1 > out.len() {
            out.resize(pos + 2 + data.len() + 16, 0);
        }
        out[pos] = code;
        out[pos + 1] = data.len() as u8;
        out[pos + 2..pos + 2 + data.len()].copy_from_slice(data);
        pos += 2 + data.len();
    };

    push_opt(53, &[reply_type]);
    push_opt(54, &CAR_AP_IPV4.octets());
    if reply_type != 6 {
        push_opt(51, &DHCP_LEASE_SECS.to_be_bytes());
        push_opt(1, &CAR_AP_NETMASK.octets());
        push_opt(28, &CAR_AP_BROADCAST.octets());
        // Deliberately NO Option 3 (Router) and NO Option 6 (DNS) -> iOS retains 5G cellular internet!
    }
    out[pos] = 255; // END

    let broadcast_flag = (u16::from_be_bytes([req[10], req[11]]) & 0x8000) != 0;
    let dest_ip = if reply_type != 6 && !broadcast_flag && !ciaddr.is_unspecified() && ciaddr == yiaddr {
        ciaddr
    } else {
        Ipv4Addr::BROADCAST
    };

    Some(DhcpReply {
        msg_type: reply_type,
        assigned_ip: yiaddr,
        dest_ip,
        bytes: out,
    })
}

fn spawn_routerless_dhcp(
    iface: String,
    leases: Arc<AtomicUsize>,
    last_client_ip: Arc<Mutex<Option<String>>>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
) -> Result<DhcpState, String> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(format!("创建 DHCP socket 失败: {}", std::io::Error::last_os_error()));
    }
    let sock = OwnedSock(fd);

    let one: libc::c_int = 1;
    let tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 500_000,
    };
    let cname = CString::new(iface.as_str()).map_err(|_| "非法网卡名".to_owned())?;
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&one as *const libc::c_int).cast(),
            mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BROADCAST,
            (&one as *const libc::c_int).cast(),
            mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&tv as *const libc::timeval).cast(),
            mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
        if libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_BINDTODEVICE,
            cname.as_ptr().cast(),
            cname.as_bytes_with_nul().len() as libc::socklen_t,
        ) != 0
        {
            return Err(format!(
                "DHCP SO_BINDTODEVICE({iface}) 失败: {}",
                std::io::Error::last_os_error()
            ));
        }

        let mut sa: libc::sockaddr_in = mem::zeroed();
        sa.sin_family = libc::AF_INET as libc::sa_family_t;
        sa.sin_port = 67u16.to_be();
        sa.sin_addr = libc::in_addr { s_addr: 0 };
        if libc::bind(
            fd,
            (&sa as *const libc::sockaddr_in).cast(),
            mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        ) != 0
        {
            return Err(format!(
                "DHCP bind({iface}:67) 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let handle = std::thread::Builder::new()
        .name("carplay-dhcp".to_owned())
        .spawn(move || {
            let _sock = sock;
            let mut buf = [0u8; 1500];
            while !stop_bg.load(Ordering::Acquire) {
                let n = unsafe { libc::recv(_sock.0, buf.as_mut_ptr().cast(), buf.len(), 0) };
                if n <= 0 {
                    continue;
                }
                if let Some(reply) = build_dhcp_reply(&buf[..n as usize]) {
                    let mut dst: libc::sockaddr_in = unsafe { mem::zeroed() };
                    dst.sin_family = libc::AF_INET as libc::sa_family_t;
                    dst.sin_port = 68u16.to_be();
                    dst.sin_addr = libc::in_addr {
                        s_addr: u32::from_ne_bytes(reply.dest_ip.octets()),
                    };
                    let _ = unsafe {
                        libc::sendto(
                            _sock.0,
                            reply.bytes.as_ptr().cast(),
                            reply.bytes.len(),
                            0,
                            (&dst as *const libc::sockaddr_in).cast(),
                            mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                        )
                    };
                    if reply.msg_type == 5 {
                        leases.fetch_add(1, Ordering::AcqRel);
                        let ip_str = reply.assigned_ip.to_string();
                        *last_client_ip.lock() = Some(ip_str.clone());
                        on_log(format!(
                            "[车载热点] 已为手机分配无网关快连地址 {ip_str}（手机保持自身 5G 流量上网）"
                        ));
                    }
                }
            }
        })
        .map_err(|e| format!("启动 DHCP 线程失败: {e}"))?;

    Ok(DhcpState {
        stop,
        handle: Some(handle),
    })
}

/// Offline self-test verifying the routerless DHCPv4 DISCOVER -> OFFER & REQUEST -> ACK codec.
pub fn selftest_dhcp_packet() -> Result<(), String> {
    let mac = [0x90, 0x4c, 0xc5, 0x89, 0xa5, 0x8d];
    let expected_ip = assign_client_ipv4(&mac);
    if expected_ip.octets()[0..3] != [192, 168, 49] || expected_ip.octets()[3] < 20 {
        return Err(format!("invalid assigned IP {expected_ip}"));
    }

    let make_pkt = |kind: u8, req_ip: Option<Ipv4Addr>| -> Vec<u8> {
        let mut p = vec![0u8; 300];
        p[0] = 1;
        p[1] = 1;
        p[2] = 6;
        p[4..8].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        p[28..34].copy_from_slice(&mac);
        p[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);
        p[240..243].copy_from_slice(&[53, 1, kind]);
        let mut pos = 243;
        if let Some(ip) = req_ip {
            p[pos..pos + 2].copy_from_slice(&[50, 4]);
            p[pos + 2..pos + 6].copy_from_slice(&ip.octets());
            pos += 6;
            p[pos..pos + 2].copy_from_slice(&[54, 4]);
            p[pos + 2..pos + 6].copy_from_slice(&CAR_AP_IPV4.octets());
            pos += 6;
        }
        p[pos] = 255;
        p
    };

    let offer = build_dhcp_reply(&make_pkt(1, None)).ok_or("DHCPDISCOVER produced no offer")?;
    if offer.msg_type != 2 || offer.assigned_ip != expected_ip {
        return Err(format!("unexpected DHCPOFFER: {offer:?}"));
    }
    let ack = build_dhcp_reply(&make_pkt(3, Some(expected_ip))).ok_or("DHCPREQUEST produced no ack")?;
    if ack.msg_type != 5 || ack.assigned_ip != expected_ip {
        return Err(format!("unexpected DHCPACK: {ack:?}"));
    }
    // Verify ZERO Option 3 (Router) and ZERO Option 6 (DNS) in reply options
    let mut i = 240usize;
    while i < ack.bytes.len() {
        let code = ack.bytes[i];
        if code == 255 {
            break;
        }
        if code == 0 {
            i += 1;
            continue;
        }
        if code == 3 || code == 6 {
            return Err(format!("routerless DHCP unexpectedly emitted option {code}"));
        }
        let len = ack.bytes[i + 1] as usize;
        i += 2 + len;
    }
    // Foreign-subnet REQUEST must receive DHCPNAK (6)
    let nak = build_dhcp_reply(&make_pkt(3, Some(Ipv4Addr::new(172, 20, 10, 8))))
        .ok_or("foreign DHCPREQUEST produced no NAK")?;
    if nak.msg_type != 6 {
        return Err(format!("expected DHCPNAK(6), got {}", nak.msg_type));
    }
    Ok(())
}

// ---------------- Manager ----------------

enum ActiveApInner {
    VirtualPhy {
        ssid: String,
        passphrase: String,
        channel: u8,
        frequency_mhz: u32,
        bssid: Option<String>,
        dhcp: DhcpState,
    },
    TcuSap {
        we_enabled: bool,
        iface: String,
        ssid: String,
        passphrase: String,
        ipv4: Ipv4Addr,
        channel: u8,
    },
}

#[derive(Clone)]
enum ApSnapshot {
    VirtualPhy {
        ssid: String,
        passphrase: String,
        channel: u8,
        frequency_mhz: u32,
        bssid: Option<String>,
    },
    TcuSap {
        iface: String,
        ssid: String,
        passphrase: String,
        ipv4: Ipv4Addr,
        channel: u8,
    },
}

impl ActiveApInner {
    fn snapshot(&self) -> ApSnapshot {
        match self {
            ActiveApInner::VirtualPhy {
                ssid,
                passphrase,
                channel,
                frequency_mhz,
                bssid,
                ..
            } => ApSnapshot::VirtualPhy {
                ssid: ssid.clone(),
                passphrase: passphrase.clone(),
                channel: *channel,
                frequency_mhz: *frequency_mhz,
                bssid: bssid.clone(),
            },
            ActiveApInner::TcuSap {
                iface,
                ssid,
                passphrase,
                ipv4,
                channel,
                ..
            } => ApSnapshot::TcuSap {
                iface: iface.clone(),
                ssid: ssid.clone(),
                passphrase: passphrase.clone(),
                ipv4: *ipv4,
                channel: *channel,
            },
        }
    }
}

pub struct CarSoftApManager {
    rt: tokio::runtime::Handle,
    /// Serializes long-running start/stop operations without blocking short `status()` snapshots.
    op_lock: Mutex<()>,
    /// Short-lived state lock: NEVER held across sleeps, D-Bus calls, or subprocesses.
    inner: Mutex<Option<ActiveApInner>>,
    last_error: Mutex<Option<String>>,
    leases: Arc<AtomicUsize>,
    last_client_ip: Arc<Mutex<Option<String>>>,
    on_log: Arc<dyn Fn(String) + Send + Sync>,
}

impl CarSoftApManager {
    fn run_async<F, T>(&self, fut: F) -> T
    where
        F: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        if tokio::runtime::Handle::try_current().is_ok() {
            let rt = self.rt.clone();
            std::thread::spawn(move || rt.block_on(fut))
                .join()
                .expect("car_ap async helper thread panicked")
        } else {
            self.rt.block_on(fut)
        }
    }

    pub fn new(rt: tokio::runtime::Handle, on_log: Arc<dyn Fn(String) + Send + Sync>) -> Arc<Self> {
        Arc::new(Self {
            rt,
            op_lock: Mutex::new(()),
            inner: Mutex::new(None),
            last_error: Mutex::new(None),
            leases: Arc::new(AtomicUsize::new(0)),
            last_client_ip: Arc::new(Mutex::new(None)),
            on_log,
        })
    }

    /// Returns `(ssid, passphrase, iface, ipv4)` for whichever car AP backend (`VirtualPhy` or `TcuSap`) is live.
    pub fn active_wireless_config(&self) -> Option<(String, String, String, Ipv4Addr)> {
        let snap = self.inner.lock().as_ref().map(ActiveApInner::snapshot)?;
        match snap {
            ApSnapshot::VirtualPhy {
                ssid,
                passphrase,
                ..
            } => {
                let live = read_iw_ap_info(CAR_AP_IFACE).map(|i| i.is_ap).unwrap_or(false)
                    && iface_has_ipv4(CAR_AP_IFACE, CAR_AP_IPV4);
                live.then(|| (ssid, passphrase, CAR_AP_IFACE.to_owned(), CAR_AP_IPV4))
            }
            ApSnapshot::TcuSap {
                iface,
                ssid,
                passphrase,
                ipv4,
                ..
            } => {
                let live_link = discover_tcu_sap_interface();
                let (cur_iface, cur_ip) = live_link.unwrap_or((iface, ipv4));
                let enabled = self.run_async(tcu_get_sap_enabled()).unwrap_or(false);
                (enabled && !ssid.is_empty()).then(|| (ssid, passphrase, cur_iface, cur_ip))
            }
        }
    }

    pub fn status(&self) -> CarSoftApStatus {
        let snap = self.inner.lock().as_ref().map(ActiveApInner::snapshot);
        let leases = self.leases.load(Ordering::Acquire);
        let last_client_ip = self.last_client_ip.lock().clone();
        let err = self.last_error.lock().clone();
        match snap {
            Some(ApSnapshot::VirtualPhy {
                ssid,
                channel,
                frequency_mhz,
                bssid,
                ..
            }) => {
                let live_iw = read_iw_ap_info(CAR_AP_IFACE);
                let live = live_iw.as_ref().map(|i| i.is_ap).unwrap_or(false)
                    && iface_has_ipv4(CAR_AP_IFACE, CAR_AP_IPV4);
                let cur_freq = live_iw
                    .as_ref()
                    .filter(|i| i.is_ap && i.frequency_mhz > 0)
                    .map(|i| i.frequency_mhz)
                    .unwrap_or(frequency_mhz);
                let cur_ch = live_iw
                    .as_ref()
                    .filter(|i| i.is_ap && i.frequency_mhz > 0)
                    .map(|i| {
                        if i.channel > 0 {
                            i.channel
                        } else {
                            freq_to_channel(i.frequency_mhz)
                        }
                    })
                    .unwrap_or(channel);
                CarSoftApStatus {
                    supported: is_softap_supported(),
                    active: live,
                    is_tcu_sap: false,
                    iface: CAR_AP_IFACE.to_owned(),
                    ssid,
                    channel: cur_ch,
                    frequency_mhz: cur_freq,
                    band: if cur_freq >= 5000 {
                        "5 GHz".to_owned()
                    } else {
                        "2.4 GHz".to_owned()
                    },
                    ipv4: CAR_AP_IPV4.to_string(),
                    bssid: live_iw
                        .as_ref()
                        .and_then(|i| i.addr.clone())
                        .or(bssid),
                    dhcp_leases: leases,
                    last_client_ip,
                    error: if live { None } else { err },
                }
            }
            Some(ApSnapshot::TcuSap {
                iface,
                ssid,
                ipv4,
                channel,
                ..
            }) => {
                let sap_on = self.run_async(tcu_get_sap_enabled()).unwrap_or(false);
                let live_link = discover_tcu_sap_interface();
                let live = sap_on && live_link.is_some();
                let (cur_iface, cur_ip) = live_link.unwrap_or((iface, ipv4));
                CarSoftApStatus {
                    supported: is_softap_supported(),
                    active: live,
                    is_tcu_sap: true,
                    iface: cur_iface,
                    ssid,
                    channel,
                    frequency_mhz: channel_to_freq_mhz(channel),
                    band: "TCU 原厂热点".to_owned(),
                    ipv4: cur_ip.to_string(),
                    bssid: None,
                    dhcp_leases: leases,
                    last_client_ip,
                    error: if live { None } else { err },
                }
            }
            None => {
                let mut st = CarSoftApStatus::idle();
                st.dhcp_leases = leases;
                st.last_client_ip = last_client_ip;
                st.error = err;
                st
            }
        }
    }

    pub fn clear_last_client_ip(&self) {
        *self.last_client_ip.lock() = None;
    }

    pub fn stop(&self) {
        let _op = self.op_lock.lock();
        let prev = self.inner.lock().take();
        *self.last_client_ip.lock() = None;
        self.leases.store(0, Ordering::Release);
        match prev {
            Some(ActiveApInner::VirtualPhy { mut dhcp, .. }) => {
                dhcp.stop.store(true, Ordering::Release);
                if let Some(h) = dhcp.handle.take() {
                    let _ = h.join();
                }
                self.run_async(wpa_remove_iface(CAR_AP_IFACE));
                let _ = teardown_virtual_ap_iface(CAR_AP_IFACE, Some(self.on_log.as_ref()));
            }
            Some(ActiveApInner::TcuSap { we_enabled, .. }) => {
                if we_enabled {
                    if let Err(e) = self.run_async(tcu_toggle_sap(false)) {
                        (self.on_log)(format!("[车载热点] 关闭 TCU 原厂热点失败: {e}"));
                    } else {
                        (self.on_log)("[车载热点] 已关闭由 CarPlay 开启的 TCU 原厂热点".to_owned());
                    }
                }
            }
            None => {
                if Path::new("/sys/class/net/ve-cp0").exists() {
                    self.run_async(wpa_remove_iface(CAR_AP_IFACE));
                    let _ = teardown_virtual_ap_iface(CAR_AP_IFACE, Some(self.on_log.as_ref()));
                }
            }
        }
    }

    fn ensure_tcu_sap_started(&self) -> Result<CarSoftApStatus, String> {
        let snap = self.inner.lock().as_ref().map(ActiveApInner::snapshot);
        if let Some(ApSnapshot::TcuSap { ssid, channel, .. }) = snap {
            let sap_on = self.run_async(tcu_get_sap_enabled()).unwrap_or(false);
            if sap_on {
                if let Some((cur_if, cur_ip)) = discover_tcu_sap_interface() {
                    let ch = if channel > 0 {
                        channel
                    } else {
                        self.run_async(tcu_get_sap_channel())
                    };
                    return Ok(CarSoftApStatus {
                        supported: true,
                        active: true,
                        is_tcu_sap: true,
                        iface: cur_if,
                        ssid,
                        channel: ch,
                        frequency_mhz: channel_to_freq_mhz(ch),
                        band: "TCU 原厂热点".to_owned(),
                        ipv4: cur_ip.to_string(),
                        bssid: None,
                        dhcp_leases: self.leases.load(Ordering::Acquire),
                        last_client_ip: self.last_client_ip.lock().clone(),
                        error: None,
                    });
                }
            }
        }

        let was_enabled = self.run_async(tcu_get_sap_enabled()).unwrap_or(false);
        let mut toggled_on_by_us = false;
        let mut ready_link: Option<(String, Ipv4Addr)> = None;

        if was_enabled {
            ready_link = discover_tcu_sap_interface();
        }
        if ready_link.is_none() {
            if !was_enabled {
                (self.on_log)("[车载热点] 检测到 TCU 车型，正在通过 ConnmanDbus.ToggleSap(true) 开启原厂热点...".to_owned());
                self.run_async(tcu_toggle_sap(true))?;
                toggled_on_by_us = true;
            }
            for _ in 0..30 {
                let enabled_now = self.run_async(tcu_get_sap_enabled()).unwrap_or(false);
                if enabled_now {
                    if let Some(link) = discover_tcu_sap_interface() {
                        ready_link = Some(link);
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }

        // Single recovery cycle when SapEnabled gets stuck without VLAN 22 IPv4 interface
        if ready_link.is_none() {
            (self.on_log)("[车载热点] TCU 原厂热点未就绪，执行一次 ToggleSap(false -> true) 复位重试...".to_owned());
            let _ = self.run_async(tcu_toggle_sap(false));
            std::thread::sleep(Duration::from_secs(2));
            if let Err(e) = self.run_async(tcu_toggle_sap(true)) {
                *self.last_error.lock() = Some(e.clone());
                return Err(e);
            }
            if !was_enabled {
                toggled_on_by_us = true;
            }
            for _ in 0..30 {
                let enabled_now = self.run_async(tcu_get_sap_enabled()).unwrap_or(false);
                if enabled_now {
                    if let Some(link) = discover_tcu_sap_interface() {
                        ready_link = Some(link);
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }

        let Some((iface, ipv4)) = ready_link else {
            if toggled_on_by_us {
                let _ = self.run_async(tcu_toggle_sap(false));
            }
            let err = "TCU 原厂热点开启超时（未检测到 eth0 VLAN 22 热点网卡上线）".to_owned();
            *self.last_error.lock() = Some(err.clone());
            return Err(err);
        };

        let (sap_ssid, sap_pwd) = match self.run_async(tcu_get_sap_credentials()) {
            Ok(creds) => creds,
            Err(e) => {
                if toggled_on_by_us {
                    let _ = self.run_async(tcu_toggle_sap(false));
                }
                *self.last_error.lock() = Some(e.clone());
                return Err(e);
            }
        };

        let sap_ch = self.run_async(tcu_get_sap_channel());
        *self.inner.lock() = Some(ActiveApInner::TcuSap {
            we_enabled: !was_enabled,
            iface: iface.clone(),
            ssid: sap_ssid.clone(),
            passphrase: sap_pwd,
            ipv4,
            channel: sap_ch,
        });
        *self.last_error.lock() = None;

        Ok(CarSoftApStatus {
            supported: true,
            active: true,
            is_tcu_sap: true,
            iface,
            ssid: sap_ssid,
            channel: sap_ch,
            frequency_mhz: channel_to_freq_mhz(sap_ch),
            band: "TCU 原厂热点".to_owned(),
            ipv4: ipv4.to_string(),
            bssid: None,
            dhcp_leases: self.leases.load(Ordering::Acquire),
            last_client_ip: self.last_client_ip.lock().clone(),
            error: None,
        })
    }

    pub fn ensure_started(&self, ssid: &str, passphrase: &str) -> Result<CarSoftApStatus, String> {
        let _op = self.op_lock.lock();
        let phy_opt = detect_softap_phy();
        if phy_opt.is_none() && is_tcu_wifi_platform() {
            return self.ensure_tcu_sap_started();
        }

        let ssid_clean = ssid.trim();
        if ssid_clean.is_empty() || passphrase.len() < 8 {
            return Err("车载热点名称为空或密码不足 8 位".to_owned());
        }
        let Some(phy_name) = phy_opt else {
            return Err("当前车机未检测到内置 Wi-Fi 射频 (ieee80211 phy) 或 TCU 热点，请切换共享 Wi-Fi 模式".to_owned());
        };

        let snap = self.inner.lock().as_ref().map(ActiveApInner::snapshot);
        if let Some(ApSnapshot::VirtualPhy {
            ssid: cur_ssid,
            passphrase: cur_pass,
            channel,
            frequency_mhz,
            bssid,
        }) = snap
        {
            let still_live = cur_ssid == ssid_clean
                && cur_pass == passphrase
                && read_iw_ap_info(CAR_AP_IFACE).map(|i| i.is_ap).unwrap_or(false)
                && iface_has_ipv4(CAR_AP_IFACE, CAR_AP_IPV4);
            if still_live {
                return Ok(CarSoftApStatus {
                    supported: true,
                    active: true,
                    is_tcu_sap: false,
                    iface: CAR_AP_IFACE.to_owned(),
                    ssid: cur_ssid,
                    channel,
                    frequency_mhz,
                    band: if frequency_mhz >= 5000 { "5 GHz".to_owned() } else { "2.4 GHz".to_owned() },
                    ipv4: CAR_AP_IPV4.to_string(),
                    bssid,
                    dhcp_leases: self.leases.load(Ordering::Acquire),
                    last_client_ip: self.last_client_ip.lock().clone(),
                    error: None,
                });
            }
        }

        // Tear down stale state before creating fresh AP (holding only op_lock, not inner!)
        if let Some(ActiveApInner::VirtualPhy { mut dhcp, .. }) = self.inner.lock().take() {
            dhcp.stop.store(true, Ordering::Release);
            if let Some(h) = dhcp.handle.take() {
                let _ = h.join();
            }
        }
        self.run_async(wpa_remove_iface(CAR_AP_IFACE));
        let _ = teardown_virtual_ap_iface(CAR_AP_IFACE, Some(self.on_log.as_ref()));
        std::thread::sleep(Duration::from_millis(150));

        let ap_mac = derive_ap_mac();
        let ap_mac_str = format_mac(ap_mac);

        let bcmdhd = is_bcmdhd_driver();
        let (max_ch, allowed_freqs) = read_phy_capabilities(&phy_name);
        let single_channel_phy = bcmdhd || max_ch == Some(1);
        let wlan0 = read_wlan0_link();
        let freqs = plan_softap_frequencies(wlan0.freq_mhz, single_channel_phy, &allowed_freqs);
        if bcmdhd {
            (self.on_log)(format!(
                "[车载热点] 检测到 Broadcom bcmdhd 单信道网卡 ({phy_name})，wlan0={:?}，候选频点={:?}",
                wlan0.freq_mhz, freqs
            ));
        }

        let mut started_info: Option<IwApInfo> = None;
        let mut last_cfg_err: Option<String> = None;

        for (attempt_idx, freq) in freqs.into_iter().enumerate() {
            if attempt_idx > 0 {
                self.run_async(wpa_remove_iface(CAR_AP_IFACE));
                let _ = teardown_virtual_ap_iface(CAR_AP_IFACE, Some(self.on_log.as_ref()));
                std::thread::sleep(Duration::from_millis(150));
            }

            let created = if bcmdhd {
                // On BCM4359, creating as `managed` and letting wpa_supplicant transition to AP avoids
                // silent beacon failures seen when created directly as `__ap`.
                let (ok1, err1) = run_cmd_capture(
                    "/usr/sbin/iw",
                    &["phy", &phy_name, "interface", "add", CAR_AP_IFACE, "type", "managed", "addr", &ap_mac_str],
                );
                if ok1 {
                    true
                } else {
                    let (ok2, err2) = run_cmd_capture(
                        "/usr/sbin/iw",
                        &["phy", &phy_name, "interface", "add", CAR_AP_IFACE, "type", "managed"],
                    );
                    if !ok2 {
                        last_cfg_err = Some(format!("iw add managed 失败: {err1} / {err2}"));
                    }
                    ok2
                }
            } else {
                let (ok1, err1) = run_cmd_capture(
                    "/usr/sbin/iw",
                    &["phy", &phy_name, "interface", "add", CAR_AP_IFACE, "type", "managed", "addr", &ap_mac_str],
                );
                if ok1 {
                    true
                } else {
                    let (ok2, err2) = run_cmd_capture(
                        "/usr/sbin/iw",
                        &["phy", &phy_name, "interface", "add", CAR_AP_IFACE, "type", "managed"],
                    );
                    if ok2 {
                        true
                    } else {
                        let (ok3, err3) = run_cmd_capture(
                            "/usr/sbin/iw",
                            &["phy", &phy_name, "interface", "add", CAR_AP_IFACE, "type", "__ap"],
                        );
                        if !ok3 {
                            last_cfg_err = Some(format!("iw add 失败: {err1} / {err2} / {err3}"));
                        }
                        ok3
                    }
                }
            };
            if !created {
                continue;
            }
            let _ = run_cmd("/sbin/sysctl", &["-w", "net.ipv6.conf.ve-cp0.disable_ipv6=0"]);
            let _ = run_cmd("/sbin/ip", &["link", "set", "dev", CAR_AP_IFACE, "up"]);

            let if_path = match self.run_async(wpa_ensure_iface(CAR_AP_IFACE)) {
                Ok(p) => p,
                Err(e) => {
                    last_cfg_err = Some(e);
                    continue;
                }
            };

            let path_c = if_path.clone();
            let ssid_c = ssid_clean.to_owned();
            let pass_c = passphrase.to_owned();
            let bi = wlan0.beacon_int;
            let narrow_20mhz = wlan0.freq_mhz.is_some();
            if let Err(e) = self.run_async(async move {
                wpa_configure_ap_dbus(&path_c, &ssid_c, &pass_c, freq, bi, narrow_20mhz).await
            }) {
                last_cfg_err = Some(e);
            }
            let mut saw_is_ap = false;
            for _ in 0..14 {
                std::thread::sleep(Duration::from_millis(200));
                if let Some(mut info) = read_iw_ap_info(CAR_AP_IFACE) {
                    if info.is_ap {
                        saw_is_ap = true;
                        if info.frequency_mhz > 0 {
                            started_info = Some(info);
                            break;
                        }
                        // Broadcom bcmdhd (BCM4359) omits the `channel` line in `iw dev ve-cp0 info`
                        // even after AP mode is active and beaconing. Confirm via wpa_supplicant State=completed.
                        let p_chk = if_path.clone();
                        if single_channel_phy && self.run_async(async move { wpa_iface_is_completed(&p_chk).await }) {
                            info.frequency_mhz = freq;
                            info.channel = freq_to_channel(freq);
                            started_info = Some(info);
                            break;
                        }
                    }
                }
            }
            if started_info.is_some() {
                break;
            }
            // Fallback via wpa_cli control socket ONLY if D-Bus did not already put the VIF in AP mode
            // (running remove_network + ap_scan 2 on bcmdhd drops an active AP back to managed mode!)
            if !saw_is_ap && wpa_configure_ap_cli(CAR_AP_IFACE, ssid_clean, passphrase, freq) {
                for _ in 0..10 {
                    std::thread::sleep(Duration::from_millis(200));
                    if let Some(mut info) = read_iw_ap_info(CAR_AP_IFACE) {
                        if info.is_ap {
                            if info.frequency_mhz > 0 {
                                started_info = Some(info);
                                break;
                            }
                            let p_chk = if_path.clone();
                            if single_channel_phy && self.run_async(async move { wpa_iface_is_completed(&p_chk).await }) {
                                info.frequency_mhz = freq;
                                info.channel = freq_to_channel(freq);
                                started_info = Some(info);
                                break;
                            }
                        }
                    }
                }
            }
            if started_info.is_some() {
                break;
            }
        }

        let Some(ap_info) = started_info else {
            self.run_async(wpa_remove_iface(CAR_AP_IFACE));
            let _ = teardown_virtual_ap_iface(CAR_AP_IFACE, Some(self.on_log.as_ref()));
            let err = format!(
                "车机 5GHz/2.4GHz 虚拟热点启动超时 ({})",
                last_cfg_err.unwrap_or_else(|| "ve-cp0 未进入 AP 模式".to_owned())
            );
            *self.last_error.lock() = Some(err.clone());
            return Err(err);
        };

        let _ = run_cmd("/sbin/sysctl", &["-w", "net.ipv6.conf.ve-cp0.disable_ipv6=0"]);
        let _ = run_cmd("/sbin/ip", &["link", "set", "dev", CAR_AP_IFACE, "up"]);
        if !run_cmd(
            "/sbin/ip",
            &["addr", "replace", CAR_AP_SUBNET_CIDR, "brd", "192.168.49.255", "dev", CAR_AP_IFACE],
        ) {
            self.run_async(wpa_remove_iface(CAR_AP_IFACE));
            let _ = teardown_virtual_ap_iface(CAR_AP_IFACE, Some(self.on_log.as_ref()));
            let err = "为 ve-cp0 配置 192.168.49.1/24 失败".to_owned();
            *self.last_error.lock() = Some(err.clone());
            return Err(err);
        }

        let dhcp = match spawn_routerless_dhcp(
            CAR_AP_IFACE.to_owned(),
            self.leases.clone(),
            self.last_client_ip.clone(),
            self.on_log.clone(),
        ) {
            Ok(d) => d,
            Err(e) => {
                self.run_async(wpa_remove_iface(CAR_AP_IFACE));
                let _ = teardown_virtual_ap_iface(CAR_AP_IFACE, Some(self.on_log.as_ref()));
                *self.last_error.lock() = Some(e.clone());
                return Err(e);
            }
        };

        let ch = if ap_info.channel > 0 {
            ap_info.channel
        } else {
            freq_to_channel(ap_info.frequency_mhz)
        };
        let bssid = ap_info.addr.or(Some(ap_mac_str));
        let band = if ap_info.frequency_mhz >= 5000 {
            "5 GHz".to_owned()
        } else {
            "2.4 GHz".to_owned()
        };

        *self.inner.lock() = Some(ActiveApInner::VirtualPhy {
            ssid: ssid_clean.to_owned(),
            passphrase: passphrase.to_owned(),
            channel: ch,
            frequency_mhz: ap_info.frequency_mhz,
            bssid: bssid.clone(),
            dhcp,
        });
        *self.last_error.lock() = None;

        Ok(CarSoftApStatus {
            supported: true,
            active: true,
            is_tcu_sap: false,
            iface: CAR_AP_IFACE.to_owned(),
            ssid: ssid_clean.to_owned(),
            channel: ch,
            frequency_mhz: ap_info.frequency_mhz,
            band,
            ipv4: CAR_AP_IPV4.to_string(),
            bssid,
            dhcp_leases: self.leases.load(Ordering::Acquire),
            last_client_ip: self.last_client_ip.lock().clone(),
            error: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn detect_softap_phy_handles_dynamic_phy95_and_empty_vlan_host() {
        let base = std::env::temp_dir().join(format!("pb-car-ap-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let ieee = base.join("ieee80211");
        let target_dev = base.join("devices/phy95");
        let net_wlan = base.join("net/wlan0");
        fs::create_dir_all(&ieee).unwrap();
        fs::create_dir_all(&target_dev).unwrap();
        fs::create_dir_all(&net_wlan).unwrap();

        // Empty ieee80211 (e.g. Model Y L wlan0@eth0 with no MCU Wi-Fi radio) -> None
        assert_eq!(detect_softap_phy_in(&net_wlan.join("phy80211"), &ieee), None);

        // Dynamic phy95 with no phy0 -> Some("phy95")
        symlink(&target_dev, ieee.join("phy95")).unwrap();
        assert_eq!(
            detect_softap_phy_in(&net_wlan.join("phy80211"), &ieee).as_deref(),
            Some("phy95")
        );

        // wlan0/phy80211 symlink takes priority even if another phy exists
        let target_dev2 = base.join("devices/phy2");
        fs::create_dir_all(&target_dev2).unwrap();
        symlink(&target_dev2, ieee.join("phy2")).unwrap();
        symlink(&target_dev, net_wlan.join("phy80211")).unwrap();
        assert_eq!(
            detect_softap_phy_in(&net_wlan.join("phy80211"), &ieee).as_deref(),
            Some("phy95")
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn bcmdhd_single_channel_locks_to_wlan0_and_filters_no_ir() {
        let phy_info = "\
\tvalid interface combinations:
\t\t * #{ managed } <= 2, #{ AP } <= 1, total <= 2, #channels <= 1
\t\t* 2412 MHz [1] (20.0 dBm)
\t\t* 2437 MHz [6] (20.0 dBm)
\t\t* 5180 MHz [36] (20.0 dBm) (no IR)
\t\t* 5745 MHz [149] (20.0 dBm)
\t\t* 5805 MHz [161] (disabled)
";
        let (max_ch, allowed) = parse_phy_capabilities(phy_info);
        assert_eq!(max_ch, Some(1));
        assert_eq!(allowed, vec![2412, 2437, 5745]);
        // Single-channel STA+AP with wlan0 on 2.4GHz MUST lock to 2437 only!
        assert_eq!(plan_softap_frequencies(Some(2437), true, &allowed), vec![2437]);
        // Single-channel unassociated skips no-IR 5180 and disabled 5805
        assert_eq!(plan_softap_frequencies(None, true, &allowed), vec![5745, 2437, 2412]);
        // Dual-channel DBS QCA6595 with wlan0 on 2.4GHz keeps 5GHz priority
        assert_eq!(plan_softap_frequencies(Some(2437), false, &allowed), vec![5745, 2437, 2412]);
    }

    #[test]
    fn proc_net_vlan_parser_detects_tcu_vid_22_on_eth0() {
        let valid = "wlan1  VID: 22\t REORDER_HDR: 1  dev->priv_flags: 1021\nDevice: eth0\n";
        let sta_vlan = "wlan0  VID: 21\t REORDER_HDR: 1\nDevice: eth0\n";
        let other_dev = "eth1.22  VID: 22\t REORDER_HDR: 1\nDevice: eth1\n";
        assert!(parse_proc_net_vlan_is_tcu_sap(valid));
        assert!(!parse_proc_net_vlan_is_tcu_sap(sta_vlan));
        assert!(!parse_proc_net_vlan_is_tcu_sap(other_dev));
    }
}
