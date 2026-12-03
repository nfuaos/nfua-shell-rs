//! R25 "Taskbar Wall" (Hidden-Process Wall) — 1:1 parity with Python Beta 1.3 `wall.py`.
//!
//! Keeps vanished/withdrawn X11 windows whose `/proc/<pid>` is still alive reachable on the
//! taskbar with a dimmed icon (55% opacity), crisp orange/amber dot badge, exact hover tooltip
//! `"Window hidden — process still running"`, and right-click `Bring back` / `Force close`
//! (strictly respecting `nfua_common_rs::protected` + UID + starttime + automation gate!).

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use nfua_common_rs::paths;
use nfua_common_rs::protected::{self, Protection};
use serde_json::{json, Value};
use x11rb::protocol::xproto::Window;

use crate::glyphs::IconRgba;

pub const WALL_TOOLTIP: &str = "Window hidden — process still running";

const RESIDENT_NFUA_APPS: &[&str] = &[
    "nfua-explorer",
    "nfua-photoviewer",
    "nfua-taskmgr",
    "nfua-settings",
    "nfua-games",
    "nfua-actioncenter",
    "nfua-startmenu",
    "nfua-search",
    "nfua-search-ui",
    "nfua-snip",
    "nfua-project",
    "nfua-clipboard",
    "nfua-alttab",
    "nfua_alttab",
    "nfua-cad",
    "nfua-osd",
    "nfua-power",
    "nfua-lockscreen",
    "nfua-presets",
    "nfua-phonelink",
    "nfua-polkit-agent",
    "nfua-network",
    "nfua-devices",
    "nfua-desktop",
    "nfua-taskbar",
    "nfua-overlay",
    "nfua-filedialog",
    "nfua-eventviewer",
    "nfua-dictate",
    "nfua-voice",
    "nfua-tray",
];

const RESIDENT_FLAGS: &[&str] = &[
    "--background",
    "--daemon",
    "--hidden",
    "--resident",
    "--watch",
    "--agent",
    "--steam-watch",
    "--in-unit",
    "--portal",
    "--serve",
    "--service",
];

const WINE_PROTON_BINS: &[&str] = &[
    "wine",
    "wine64",
    "wine-preloader",
    "wine64-preloader",
    "wineserver",
    "proton",
    "pressure-vessel-wrap",
    "pressure-vessel-adverb",
];

#[derive(Debug, Clone)]
pub struct ProcStat {
    pub comm: String,
    pub state: char,
    pub ppid: u32,
    pub starttime: u64,
}

pub fn read_stat(pid: u32) -> Option<ProcStat> {
    if pid <= 1 {
        return None;
    }
    let raw = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let lp = raw.iter().position(|&b| b == b'(')?;
    let rp = raw.iter().rposition(|&b| b == b')')?;
    if rp < lp {
        return None;
    }
    let comm = String::from_utf8_lossy(&raw[lp + 1..rp]).into_owned();
    let rest = String::from_utf8_lossy(&raw[rp + 1..]);
    let fields: Vec<&str> = rest.split_whitespace().collect();
    if fields.len() <= 19 {
        return None;
    }
    let state = fields[0].chars().next().unwrap_or('?');
    let ppid = fields[1].parse::<u32>().unwrap_or(0);
    let starttime = fields[19].parse::<u64>().unwrap_or(0);
    Some(ProcStat {
        comm,
        state,
        ppid,
        starttime,
    })
}

pub fn read_cmdline(pid: u32) -> Vec<String> {
    if pid <= 1 {
        return Vec::new();
    }
    fs::read(format!("/proc/{pid}/cmdline"))
        .map(|raw| {
            raw.split(|&b| b == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect()
        })
        .unwrap_or_default()
}

pub fn read_exe(pid: u32) -> String {
    if pid <= 1 {
        return String::new();
    }
    fs::read_link(format!("/proc/{pid}/exe"))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn read_environ(pid: u32) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if pid <= 1 {
        return map;
    }
    if let Ok(raw) = fs::read(format!("/proc/{pid}/environ")) {
        for item in raw.split(|&b| b == 0) {
            if let Some(eq) = item.iter().position(|&b| b == b'=') {
                let k = String::from_utf8_lossy(&item[..eq]).into_owned();
                let v = String::from_utf8_lossy(&item[eq + 1..]).into_owned();
                map.insert(k, v);
            }
        }
    }
    map
}

pub fn read_uid(pid: u32) -> Option<u32> {
    fs::metadata(format!("/proc/{pid}")).ok().map(|m| m.uid())
}

pub fn is_pid_alive(pid: u32, starttime: Option<u64>) -> bool {
    let Some(st) = read_stat(pid) else {
        return false;
    };
    if matches!(st.state, 'Z' | 'X' | 'x') {
        return false;
    }
    if let Some(want) = starttime {
        if st.starttime != want {
            return false;
        }
    }
    true
}

fn clean_basename(s: &str) -> String {
    let norm = s.replace('\\', "/");
    Path::new(&norm)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase()
}

pub fn own_ancestors() -> HashSet<u32> {
    let mut out = HashSet::new();
    let mut cur = std::process::id();
    for _ in 0..64 {
        if cur <= 1 || !out.insert(cur) {
            break;
        }
        match read_stat(cur) {
            Some(st) => cur = st.ppid,
            None => break,
        }
    }
    out
}

/// Hard safety gate: never allow Force Close on init, kernel threads, self/ancestors,
/// other users' processes, or any process protected by `nfua_common_rs::protected`.
pub fn is_protected_pid(pid: u32) -> bool {
    if pid <= 1 {
        return true;
    }
    if own_ancestors().contains(&pid) {
        return true;
    }
    let my_uid = unsafe { libc::geteuid() };
    match read_uid(pid) {
        Some(uid) if uid == my_uid => {}
        _ => return true,
    }
    if protected::is_protected(pid) {
        return true;
    }
    if protected::protection_of(pid) != Protection::None {
        return true;
    }
    if let Some(st) = read_stat(pid) {
        let low = st.comm.to_lowercase();
        if matches!(
            low.as_str(),
            "xvfb" | "xorg" | "xwayland" | "xfwm4" | "xfce4-session" | "dbus-daemon" | "dbus-broker"
        ) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct GameInfo {
    pub is_game: bool,
    pub reason: String,
    pub steam_app_id: Option<String>,
}

pub fn classify_game(pid: u32, wm_class: &str) -> GameInfo {
    let mut info = GameInfo {
        is_game: false,
        reason: String::new(),
        steam_app_id: None,
    };
    let cls = wm_class.trim().to_lowercase();
    if let Some(rest) = cls.strip_prefix("steam_app_") {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            info.is_game = true;
            info.steam_app_id = Some(rest.to_string());
            info.reason = "wm_class:steam_app".into();
        }
    } else if cls == "gamescope" {
        info.is_game = true;
        info.reason = "wm_class:gamescope".into();
    } else if cls.ends_with(".exe") {
        info.is_game = true;
        info.reason = "wm_class:exe".into();
    } else if cls == "steam_proton" || cls == "wine" {
        info.is_game = true;
        info.reason = format!("wm_class:{cls}");
    }

    if pid <= 1 {
        return info;
    }
    let mut cur = pid;
    let mut seen = HashSet::new();
    for _ in 0..8 {
        if cur <= 1 || !seen.insert(cur) {
            break;
        }
        let Some(st) = read_stat(cur) else { break };
        let comm = st.comm.to_lowercase();
        if matches!(
            comm.as_str(),
            "systemd" | "init" | "xfce4-session" | "lightdm" | "dbus-daemon" | "dbus-broker"
        ) {
            break;
        }
        let argv = read_cmdline(cur);
        let exe = read_exe(cur);
        let env_map = read_environ(cur);

        for k in ["STEAM_GAME", "SteamAppId", "SteamGameId", "STEAM_COMPAT_APP_ID"] {
            if let Some(v) = env_map.get(k) {
                let vt = v.trim();
                if !vt.is_empty() && vt != "0" {
                    info.is_game = true;
                    if info.steam_app_id.is_none() && vt.chars().all(|c| c.is_ascii_digit()) {
                        info.steam_app_id = Some(vt.to_string());
                    }
                    if info.reason.is_empty() {
                        info.reason = format!("env:{k}");
                    }
                }
            }
        }
        for k in [
            "PROTON_VERB",
            "STEAM_COMPAT_DATA_PATH",
            "WINELOADER",
            "NFUA_GAME",
            "NFUA_GAME_ID",
            "NFUA_GAMES_LAUNCH",
            "GAMESCOPE_WAYLAND_DISPLAY",
        ] {
            if env_map.get(k).map(|v| !v.trim().is_empty()).unwrap_or(false) {
                info.is_game = true;
                if info.reason.is_empty() {
                    info.reason = format!("env:{k}");
                }
            }
        }
        let bin0 = argv.first().map(|s| clean_basename(s)).unwrap_or_default();
        let exeb = clean_basename(&exe);
        if WINE_PROTON_BINS.contains(&comm.as_str())
            || WINE_PROTON_BINS.contains(&bin0.as_str())
            || WINE_PROTON_BINS.contains(&exeb.as_str())
            || argv.iter().any(|a| a.to_lowercase().ends_with(".exe"))
        {
            info.is_game = true;
            if info.reason.is_empty() {
                info.reason = "wine_proton".into();
            }
        }
        if comm == "gamescope" || bin0 == "gamescope" || exeb == "gamescope" {
            info.is_game = true;
            if info.reason.is_empty() {
                info.reason = "gamescope".into();
            }
        }
        cur = st.ppid;
    }
    info
}

pub fn is_resident_shell_daemon(pid: u32, app_id: &str) -> bool {
    let clean_app = app_id
        .strip_suffix(".desktop")
        .unwrap_or(app_id)
        .to_lowercase();
    if RESIDENT_NFUA_APPS.contains(&clean_app.as_str()) {
        return true;
    }
    if pid <= 1 {
        return false;
    }
    let comm = read_stat(pid).map(|st| st.comm.to_lowercase()).unwrap_or_default();
    RESIDENT_NFUA_APPS
        .iter()
        .any(|r| *r == comm || r.chars().take(15).collect::<String>() == comm)
        || is_resident_cmdline(&comm, &read_cmdline(pid))
}

/// One of our programs (by process name or command line) started to stay in the background: closing
/// its window is its normal state, not a hidden window.
fn is_resident_cmdline(comm: &str, argv: &[String]) -> bool {
    let ours = comm.starts_with("nfua-")
        || argv.iter().any(|a| {
            let b = clean_basename(a);
            RESIDENT_NFUA_APPS.contains(&b.strip_suffix(".py").unwrap_or(&b))
        });
    ours && argv.iter().any(|a| RESIDENT_FLAGS.contains(&a.as_str()))
}

#[derive(Clone)]
pub struct WallEntry {
    pub xid: Window,
    pub pid: u32,
    pub starttime: u64,
    pub comm: String,
    pub app_id: String,
    pub title: String,
    pub icon: Option<IconRgba>,
    pub is_game: bool,
    pub game_reason: String,
    pub steam_app_id: Option<String>,
    pub pending_until: Option<Instant>,
    pub kill_escalate_at: Option<Instant>,
}

impl WallEntry {
    pub fn is_active(&self) -> bool {
        self.pending_until.is_none()
    }

    pub fn is_alive(&self) -> bool {
        is_pid_alive(self.pid, Some(self.starttime))
    }

    pub fn to_json(&self) -> Value {
        json!({
            "xid": self.xid,
            "pid": self.pid,
            "starttime": self.starttime,
            "comm": self.comm,
            "app_id": self.app_id,
            "title": self.title,
            "is_game": self.is_game,
            "game_reason": self.game_reason,
            "steam_app_id": self.steam_app_id,
            "tooltip": WALL_TOOLTIP,
        })
    }
}

#[derive(Debug, Clone)]
pub struct WallActionResult {
    pub action: String,
    pub pid: u32,
    pub ok: bool,
    pub refused: bool,
    pub reason: String,
    pub signals: Vec<String>,
}

impl WallActionResult {
    pub fn to_json(&self) -> Value {
        json!({
            "action": self.action,
            "pid": self.pid,
            "ok": self.ok,
            "refused": self.refused,
            "reason": self.reason,
            "signals": self.signals,
        })
    }
}

fn is_safe_test_target(pid: u32) -> bool {
    let hidden = env::var("NFUA_HIDDEN_DISPLAY").unwrap_or_default();
    let disp = env::var("DISPLAY").unwrap_or_default();
    if hidden.is_empty() || disp != hidden || hidden == ":0" || hidden == ":0.0" {
        return false;
    }
    let emap = read_environ(pid);
    emap.get("NFUA_TASKBAR_WALL_TEST_TARGET").map(|s| s.as_str()) == Some("1")
        && emap.get("DISPLAY").map(|s| s.as_str()) == Some(hidden.as_str())
}

fn in_automation_gate() -> bool {
    paths::in_automation()
        || env::var("NFUA_TASKBAR_POWER_DRYRUN")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
        || env::var("NFUA_HIDDEN_DISPLAY")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
}

/// Force-close a withdrawn process with full safety checks:
/// - Verifies `nfua_common_rs::protected` + UID + self/ancestor + starttime.
/// - Honors automation gate (only allows explicit `NFUA_TASKBAR_WALL_TEST_TARGET=1` on hidden display).
/// - Sends `SIGTERM` immediately and arms `SIGKILL` escalation after 1500 ms.
pub fn force_close_entry(entry: &mut WallEntry) -> WallActionResult {
    if !entry.is_alive() {
        return WallActionResult {
            action: "force_close".into(),
            pid: entry.pid,
            ok: false,
            refused: false,
            reason: "process already exited".into(),
            signals: Vec::new(),
        };
    }
    if is_protected_pid(entry.pid) {
        return WallActionResult {
            action: "force_close".into(),
            pid: entry.pid,
            ok: false,
            refused: true,
            reason: "protected process".into(),
            signals: Vec::new(),
        };
    }
    if in_automation_gate() && !is_safe_test_target(entry.pid) {
        return WallActionResult {
            action: "force_close".into(),
            pid: entry.pid,
            ok: false,
            refused: true,
            reason: "automation session gate".into(),
            signals: Vec::new(),
        };
    }
    // Re-verify starttime right before signaling
    if !is_pid_alive(entry.pid, Some(entry.starttime)) {
        return WallActionResult {
            action: "force_close".into(),
            pid: entry.pid,
            ok: false,
            refused: false,
            reason: "pid recycled or exited".into(),
            signals: Vec::new(),
        };
    }
    let rc = unsafe { libc::kill(entry.pid as libc::pid_t, libc::SIGTERM) };
    if rc == 0 {
        let esc_ms = env::var("NFUA_TASKBAR_WALL_KILL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(1500)
            .max(50);
        entry.kill_escalate_at = Some(Instant::now() + Duration::from_millis(esc_ms));
        WallActionResult {
            action: "force_close".into(),
            pid: entry.pid,
            ok: true,
            refused: false,
            reason: String::new(),
            signals: vec!["SIGTERM".into()],
        }
    } else {
        WallActionResult {
            action: "force_close".into(),
            pid: entry.pid,
            ok: false,
            refused: false,
            reason: "kill failed".into(),
            signals: Vec::new(),
        }
    }
}

pub fn check_escalation(entry: &mut WallEntry) -> bool {
    let Some(at) = entry.kill_escalate_at else {
        return false;
    };
    if Instant::now() < at {
        return false;
    }
    entry.kill_escalate_at = None;
    if !is_protected_pid(entry.pid) && is_pid_alive(entry.pid, Some(entry.starttime)) {
        let rc = unsafe { libc::kill(entry.pid as libc::pid_t, libc::SIGKILL) };
        return rc == 0;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resident(comm: &str, line: &str) -> bool {
        is_resident_cmdline(comm, &line.split(' ').map(str::to_string).collect::<Vec<_>>())
    }

    #[test]
    fn resident_daemons_never_go_on_the_wall() {
        for app in [
            "nfua-snip", "nfua-clipboard", "nfua-taskmgr", "nfua-overlay", "nfua-search-ui", "nfua-filedialog",
            "nfua-phonelink", "nfua-presets", "nfua-project", "nfua-startmenu", "nfua-actioncenter", "nfua-alttab",
            "nfua-cad", "nfua-osd",
        ] {
            assert!(is_resident_shell_daemon(0, app), "{app} by window class");
            // The kernel keeps 15 characters of a process name.
            let comm = &app[..app.len().min(15)];
            for flag in ["--daemon", "--hidden", "--resident", "--serve"] {
                assert!(resident(comm, &format!("/usr/bin/{app} {flag}")), "{app} {flag}");
            }
        }
        assert!(resident("nfua-shell-bin", "/usr/lib/nfua-os/nfua-shell-bin nfua-snip --daemon"));
        assert!(resident("nfua-brand-new", "nfua-brand-new --daemon"), "later programs need no entry");
        assert!(!resident("nfua-notepad", "/usr/bin/nfua-notepad notes.txt"), "an ordinary window");
        assert!(!resident("game", "./game --daemon"), "not one of ours");
    }
}
