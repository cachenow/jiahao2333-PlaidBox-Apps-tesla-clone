//! Tesla QtCar CenterDisplay window management & post-voice fullscreen auto-recovery (#23).
//!
//! Keeps `webapp.json` `"showAppWindowTopBar": false` cleanly intact while ensuring that when
//! steering-wheel voice recognition shrinks CarPlay from fullscreen to a card window, CarPlay
//! automatically re-maximizes via `com.tesla.CenterDisplayDbus.maximizeAppWindow("CarPlay", true)`
//! once voice recognition finishes — AND provides a zero-fork D-Bus bridge for the floating
//! `⛶ 全屏` pill button (`POST /api/window/fullscreen`).
//!
//! Strictly obeys the PlaidBox#9 sleep-quietness invariant: when the vehicle display backlight
//! is off (`bl_power != 0` or `brightness == 0`), background D-Bus polling is 100% dormant.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};

pub const CARPLAY_WINDOW_TITLE: &str = "CarPlay";

const CENTER_DISPLAY_DEST: &str = "com.tesla.CenterDisplay";
const LOCAL_DV_PATH: &str = "/LocalDataValue";
const LOCAL_DV_IFACE: &str = "com.tesla.LocalDataValue";

const CENTER_DISPLAY_DBUS_DEST: &str = "com.tesla.CenterDisplayDbus";
const CENTER_DISPLAY_DBUS_PATH: &str = "/CenterDisplayDbus";
const CENTER_DISPLAY_DBUS_IFACE: &str = "com.tesla.CenterDisplayDbus";

/// Inspects a backlight sysfs directory (`PLAIDBOX_BACKLIGHT_DIR` or `/sys/class/backlight`).
/// Returns `true` iff at least one backlight entry exists and every readable entry reports
/// `bl_power != 0` or `brightness == 0`. Fail-open (`false`) when no backlight directory exists.
pub fn is_display_sleeping_in(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    let mut found_any = false;
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_dir() {
            continue;
        }
        let bl_power = fs::read_to_string(p.join("bl_power"))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        let brightness = fs::read_to_string(p.join("brightness"))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        if bl_power.is_none() && brightness.is_none() {
            continue;
        }
        found_any = true;
        let power_off = bl_power.is_some_and(|v| v != 0);
        let dark = brightness.is_some_and(|v| v == 0);
        if !power_off && !dark {
            return false;
        }
    }
    found_any
}

pub fn is_vehicle_display_sleeping() -> bool {
    if let Ok(override_dir) = std::env::var("PLAIDBOX_BACKLIGHT_DIR") {
        let clean = override_dir.trim();
        if !clean.is_empty() {
            return is_display_sleeping_in(Path::new(clean));
        }
    }
    is_display_sleeping_in(Path::new("/sys/class/backlight"))
}

fn find_matching_brace(s: &str, open_idx: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0usize;
    let mut in_str = false;
    let mut quote = 0u8;
    let mut i = open_idx;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == quote {
                in_str = false;
            }
        } else if b == b'"' || b == b'\'' {
            in_str = true;
            quote = b;
        } else if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn extract_bool_field(obj: &str, key: &str) -> Option<bool> {
    let bytes = obj.as_bytes();
    let kbytes = key.as_bytes();
    let mut i = 0usize;
    while i + kbytes.len() < bytes.len() {
        let at_start = i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_';
        if at_start && &bytes[i..i + kbytes.len()] == kbytes {
            let mut j = i + kbytes.len();
            if j < bytes.len() && matches!(bytes[j], b'"' | b'\'') {
                j += 1;
            }
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                let rest = &obj[j..];
                if rest.starts_with("true") {
                    return Some(true);
                }
                if rest.starts_with("false") {
                    return Some(false);
                }
            }
        }
        i += 1;
    }
    None
}

/// Parses QtCar's `GUI_appWindowStates` value, which may be standard JSON
/// (`{"CarPlay":{"allowsMaximize":true,"isMaximized":false}}`) or unquoted QML/JS object syntax
/// (`{CarPlay:{allowsMaximize:true,isMaximized:false}}`), returning `(allows_maximize, is_maximized)`.
pub fn parse_carplay_window_state(raw: &str, app_title: &str) -> Option<(bool, bool)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(obj) = val.get(app_title).and_then(|v| v.as_object()) {
            let allows = obj
                .get("allowsMaximize")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let is_max = obj.get("isMaximized").and_then(|v| v.as_bool())?;
            return Some((allows, is_max));
        }
    }

    let bytes = trimmed.as_bytes();
    let title_b = app_title.as_bytes();
    let mut i = 0usize;
    while i + title_b.len() < bytes.len() {
        let prev_ok = i == 0 || matches!(bytes[i - 1], b'{' | b',' | b'"' | b'\'' | b' ' | b'\t' | b'\n');
        if prev_ok && &bytes[i..i + title_b.len()] == title_b {
            let mut j = i + title_b.len();
            if j < bytes.len() && matches!(bytes[j], b'"' | b'\'') {
                j += 1;
            }
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'{' {
                    if let Some(end) = find_matching_brace(trimmed, j) {
                        let sub = &trimmed[j..=end];
                        let is_max = extract_bool_field(sub, "isMaximized")?;
                        let allows = extract_bool_field(sub, "allowsMaximize").unwrap_or(true);
                        return Some((allows, is_max));
                    }
                }
            }
        }
        i += 1;
    }
    None
}

pub fn is_voice_overlay_active(voice_open_raw: &str, voice_state_raw: &str) -> bool {
    let open = voice_open_raw.trim().to_ascii_lowercase();
    if open == "true" || open == "1" {
        return true;
    }
    let state = voice_state_raw.trim().to_ascii_lowercase();
    if state.is_empty() {
        return false;
    }
    !matches!(
        state.as_str(),
        "idle" | "off" | "none" | "0" | "false" | "inactive" | "closed" | "invalid" | "@invalid()"
    )
}

#[derive(Debug, Default)]
pub struct VoiceWindowRestoreTracker {
    was_maximized_before_voice: bool,
    voice_active: bool,
    pending_restore: bool,
    voice_ended_at: Option<Instant>,
    restore_attempts: u8,
    last_restore_at: Option<Instant>,
}

impl VoiceWindowRestoreTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn note_manual_target(&mut self, maximize: bool) {
        self.was_maximized_before_voice = maximize;
        self.pending_restore = false;
        self.restore_attempts = 0;
        self.last_restore_at = None;
    }

    /// Evaluates one periodic snapshot and returns `true` iff `maximizeAppWindow("CarPlay", true)`
    /// should be sent now.
    pub fn on_tick(
        &mut self,
        is_maximized: Option<bool>,
        active_app_is_carplay: bool,
        voice_now: bool,
        now: Instant,
    ) -> bool {
        if voice_now {
            self.voice_active = true;
            self.voice_ended_at = None;
            if is_maximized == Some(true) {
                self.was_maximized_before_voice = true;
            }
            if self.was_maximized_before_voice && is_maximized == Some(false) {
                self.pending_restore = true;
                self.restore_attempts = 0;
            }
            return false;
        }

        if self.voice_active {
            self.voice_active = false;
            self.voice_ended_at = Some(now);
            // Catch fast voice overlays where QtCar already shrank the window before the tick
            if self.was_maximized_before_voice && is_maximized == Some(false) {
                self.pending_restore = true;
                self.restore_attempts = 0;
            }
        }

        if is_maximized == Some(true) {
            self.was_maximized_before_voice = true;
            self.pending_restore = false;
            self.restore_attempts = 0;
            return false;
        }

        if self.pending_restore {
            if !active_app_is_carplay {
                self.pending_restore = false;
                self.restore_attempts = 0;
                return false;
            }
            if let Some(ended) = self.voice_ended_at
                && now.saturating_duration_since(ended) < Duration::from_millis(350)
            {
                return false;
            }
            if let Some(last) = self.last_restore_at
                && now.saturating_duration_since(last) < Duration::from_millis(1_500)
            {
                return false;
            }
            self.restore_attempts = self.restore_attempts.saturating_add(1);
            self.last_restore_at = Some(now);
            if self.restore_attempts >= 2 {
                self.pending_restore = false;
            }
            return true;
        }

        if is_maximized == Some(false) {
            self.was_maximized_before_voice = false;
        }
        false
    }
}

pub struct WindowManager {
    cached_maximized: RwLock<Option<bool>>,
    tracker: Mutex<VoiceWindowRestoreTracker>,
    conn: tokio::sync::Mutex<Option<zbus::Connection>>,
    last_ui_poll: Mutex<Option<Instant>>,
}

impl WindowManager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            cached_maximized: RwLock::new(None),
            tracker: Mutex::new(VoiceWindowRestoreTracker::new()),
            conn: tokio::sync::Mutex::new(None),
            last_ui_poll: Mutex::new(None),
        })
    }

    pub fn cached_maximized(&self) -> Option<bool> {
        *self.cached_maximized.read()
    }

    pub fn touch_ui_poll(&self) {
        *self.last_ui_poll.lock() = Some(Instant::now());
    }

    async fn get_connection(&self) -> Result<zbus::Connection, String> {
        let mut guard = self.conn.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Ok(existing.clone());
        }
        let addr = if let Ok(custom) = std::env::var("CARPLAY_TEST_DBUS_ADDR") {
            let clean = custom.trim().to_owned();
            if !clean.is_empty() {
                clean
            } else {
                default_system_bus_addr()
            }
        } else {
            default_system_bus_addr()
        };
        let built = tokio::time::timeout(
            Duration::from_millis(1_200),
            zbus::connection::Builder::address(addr.as_str())
                .map_err(|e| format!("invalid dbus addr: {e}"))?
                .build(),
        )
        .await
        .map_err(|_| "connect CenterDisplay D-Bus timed out".to_owned())?
        .map_err(|e| format!("connect CenterDisplay D-Bus failed: {e}"))?;
        *guard = Some(built.clone());
        Ok(built)
    }

    async fn reset_connection(&self) {
        *self.conn.lock().await = None;
    }

    async fn read_local_dv(&self, key: &str) -> Result<Option<String>, String> {
        let conn = self.get_connection().await?;
        let res = tokio::time::timeout(
            Duration::from_millis(600),
            conn.call_method(
                Some(CENTER_DISPLAY_DEST),
                LOCAL_DV_PATH,
                Some(LOCAL_DV_IFACE),
                "DataGetValueRequest",
                &(key,),
            ),
        )
        .await;
        match res {
            Ok(Ok(reply)) => {
                let body = reply.body();
                if let Ok((ok, val)) = body.deserialize::<(bool, String)>() {
                    return Ok(ok.then_some(val));
                }
                if let Ok(val) = body.deserialize::<String>() {
                    return Ok(Some(val));
                }
                Ok(None)
            }
            Ok(Err(e)) => {
                let msg = e.to_string();
                if msg.contains("closed") || msg.contains("Broken pipe") || msg.contains("EOF") {
                    self.reset_connection().await;
                }
                Err(msg)
            }
            Err(_) => Err("DataGetValueRequest timed out".to_owned()),
        }
    }

    async fn send_maximize_dbus(&self, maximize: bool) -> Result<(), String> {
        let conn = self.get_connection().await?;
        let res = tokio::time::timeout(
            Duration::from_millis(1_500),
            conn.call_method(
                Some(CENTER_DISPLAY_DBUS_DEST),
                CENTER_DISPLAY_DBUS_PATH,
                Some(CENTER_DISPLAY_DBUS_IFACE),
                "maximizeAppWindow",
                &(CARPLAY_WINDOW_TITLE, maximize),
            ),
        )
        .await;
        match res {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => {
                let msg = e.to_string();
                if msg.contains("closed") || msg.contains("Broken pipe") || msg.contains("EOF") {
                    self.reset_connection().await;
                }
                Err(format!("CenterDisplayDbus.maximizeAppWindow failed: {msg}"))
            }
            Err(_) => Err("CenterDisplayDbus.maximizeAppWindow timed out".to_owned()),
        }
    }

    pub async fn set_maximized(&self, maximize: bool) -> Result<(), String> {
        self.send_maximize_dbus(maximize).await?;
        *self.cached_maximized.write() = Some(maximize);
        self.tracker.lock().note_manual_target(maximize);
        Ok(())
    }

    pub fn spawn_watcher(
        self: &Arc<Self>,
        rt: tokio::runtime::Handle,
        is_stream_active: Arc<dyn Fn() -> bool + Send + Sync>,
        on_log: Arc<dyn Fn(String) + Send + Sync>,
    ) {
        let mgr = self.clone();
        rt.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                // PlaidBox#9 sleep-quietness guard: ZERO D-Bus traffic when display backlight is off.
                if is_vehicle_display_sleeping() {
                    continue;
                }
                let ui_recent = mgr
                    .last_ui_poll
                    .lock()
                    .is_some_and(|t| t.elapsed() <= Duration::from_secs(15));
                if !is_stream_active() && !ui_recent {
                    continue;
                }

                let Ok(win_opt) = mgr.read_local_dv("GUI_appWindowStates").await else {
                    continue;
                };
                let is_maximized = win_opt
                    .as_deref()
                    .and_then(|raw| parse_carplay_window_state(raw, CARPLAY_WINDOW_TITLE))
                    .map(|(_, m)| m);
                if is_maximized.is_some() {
                    *mgr.cached_maximized.write() = is_maximized;
                }

                // Distinguish unavailable key `Ok(None)` (fail-open true) from explicit empty
                // `Ok(Some(""))` (no active app / CarPlay dismissed to map -> false).
                let active_is_carplay = match mgr.read_local_dv("GUI_activeAppView").await {
                    Ok(Some(s)) => {
                        let t = s.trim();
                        !t.is_empty()
                            && (t.eq_ignore_ascii_case(CARPLAY_WINDOW_TITLE)
                                || t.to_ascii_lowercase().contains("carplay"))
                    }
                    Ok(None) | Err(_) => true,
                };

                let voice_open = mgr
                    .read_local_dv("GUI_voiceCommandViewOpen")
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let voice_state = mgr
                    .read_local_dv("GUI_voiceRecState")
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let voice_now = is_voice_overlay_active(&voice_open, &voice_state);

                let should_restore = mgr.tracker.lock().on_tick(
                    is_maximized,
                    active_is_carplay,
                    voice_now,
                    Instant::now(),
                );
                if should_restore {
                    // Use `send_maximize_dbus` so retry Attempt 2 stays armed if QtCar drops Attempt 1
                    // during the voice-close animation; `is_maximized == Some(true)` disarms it once live.
                    match mgr.send_maximize_dbus(true).await {
                        Ok(()) => {
                            on_log("[窗口管理] 检测到原车语音识别结束，已自动恢复 CarPlay 全屏窗口".to_owned());
                        }
                        Err(e) => {
                            on_log(format!("[窗口管理] 自动恢复全屏失败: {e}"));
                        }
                    }
                }
            }
        });
    }
}

fn default_system_bus_addr() -> String {
    if Path::new("/var/run/dbus/system_bus_socket").exists() {
        "unix:path=/var/run/dbus/system_bus_socket".to_owned()
    } else {
        "unix:path=/run/dbus/system_bus_socket".to_owned()
    }
}
