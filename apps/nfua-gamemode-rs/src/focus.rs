//! Smart Game & Creator Auto-Focus policy and non-blocking IPC coordinator.
//!
//! Responsibilities:
//! - Classify the active focus profile (`FocusProfile`: `Game`, `Creator`, `Manual`).
//! - Match creator applications (`resolve`, `obs`, `blender`, `kdenlive`, `audacity`, ...)
//!   when running fullscreen without false-positiving Steam helpers or windowed tools.
//! - Enforce automation / test-fence gates (`core::may_act()`, `core::test_env()`, `core::fence()`).
//! - Send non-blocking Unix-socket IPC (`FOCUS_ON` / `FOCUS_OFF`) to `nfua-actioncenter`
//!   and update desktop live-wallpaper pause state (`nfua-gamemode.json` + non-blocking
//!   IPC wake to `nfua-desktop`), cleanly restoring prior state when the app exits.

use nfua_common_rs::i18n;
use nfua_common_rs::ipc;
use nfua_common_rs::paths;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::core::{self, Proc};
use crate::sys;
use crate::x11_probe::{WindowMap, WindowProbeInfo};

/// Built-in creator application stems (lowercase) eligible for fullscreen Auto-Focus.
pub const CREATOR_APPS: &[&str] = &[
    "resolve",
    "obs",
    "obs-studio",
    "com.obsproject.studio",
    "blender",
    "kdenlive",
    "audacity",
    "shotcut",
    "krita",
    "darktable",
    "openshot",
    "openshot-qt",
    "pitivi",
    "lmms",
    "handbrake",
    "ghb",
    "natron",
];

const IPC_IO_TIMEOUT: Duration = Duration::from_millis(80);

/// Focus Mode activation profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusProfile {
    Game,
    Creator,
    Manual,
}

impl FocusProfile {
    /// Wire / JSON representation (`"game"`, `"creator"`, `"manual"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Game => "game",
            Self::Creator => "creator",
            Self::Manual => "manual",
        }
    }

    /// Human-readable display label.
    pub fn label(self) -> &'static str {
        match self {
            Self::Game => i18n::tr("Game"),
            Self::Creator => i18n::tr("Creator"),
            Self::Manual => i18n::tr("Manual"),
        }
    }

    /// Parse a wire / settings string into a [`FocusProfile`].
    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "game" => Some(Self::Game),
            "creator" => Some(Self::Creator),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }
}

/// Configurable Auto-Focus behavior flags read from `settings.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FocusPolicy {
    pub auto_focus_dnd: bool,
    pub auto_pause_wallpaper: bool,
}

impl Default for FocusPolicy {
    fn default() -> Self {
        Self {
            auto_focus_dnd: true,
            auto_pause_wallpaper: true,
        }
    }
}

impl FocusPolicy {
    /// Build policy from Game Mode settings JSON (both flags default to `true`).
    pub fn from_settings(settings: &Value) -> Self {
        let dnd = settings
            .get("auto_focus_dnd")
            .and_then(Value::as_bool)
            .unwrap_or(true)
            && settings
                .get("focus_assist")
                .and_then(Value::as_bool)
                .unwrap_or(true);
        let pause_wp = settings
            .get("auto_pause_wallpaper")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        Self {
            auto_focus_dnd: dnd,
            auto_pause_wallpaper: pause_wp,
        }
    }
}

/// Detected focus trigger on the desktop or via manual Game Mode toggle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FocusTarget {
    pub profile: FocusProfile,
    pub app: String,
    pub pid: Option<u32>,
}

/// Persisted runtime focus state across CLI invocations, watcher, and daemon.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FocusRuntimeState {
    pub active: bool,
    pub profile: Option<FocusProfile>,
    pub app: String,
    pub pid: Option<u32>,
    pub dnd_sent: bool,
    pub wallpaper_paused: bool,
}

impl FocusRuntimeState {
    pub fn to_json(&self) -> Value {
        json!({
            "active": self.active,
            "profile": self.profile.map(FocusProfile::as_str),
            "app": self.app,
            "pid": self.pid,
            "dnd_sent": self.dnd_sent,
            "wallpaper_paused": self.wallpaper_paused,
        })
    }

    pub fn from_json(v: &Value) -> Self {
        Self {
            active: v.get("active").and_then(Value::as_bool).unwrap_or(false),
            profile: v
                .get("profile")
                .and_then(Value::as_str)
                .and_then(FocusProfile::from_str_opt),
            app: v
                .get("app")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            pid: v.get("pid").and_then(Value::as_u64).map(|p| p as u32),
            dnd_sent: v.get("dnd_sent").and_then(Value::as_bool).unwrap_or(false),
            wallpaper_paused: v
                .get("wallpaper_paused")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }
}

/// Runtime focus state file inside fenced `$XDG_RUNTIME_DIR/nfua/gamemode/focus.json`.
pub fn focus_state_path() -> PathBuf {
    core::runtime_dir().join("focus.json")
}

/// Read the persisted [`FocusRuntimeState`].
pub fn read_focus_state() -> FocusRuntimeState {
    fs::read_to_string(focus_state_path())
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .map(|v| FocusRuntimeState::from_json(&v))
        .unwrap_or_default()
}

fn write_focus_state(st: &FocusRuntimeState) {
    let p = focus_state_path();
    let bytes = serde_json::to_string(&st.to_json()).unwrap_or_else(|_| "{}".into());
    let _ = sys::write_atomic_fsync(&p, bytes.as_bytes());
}

/// Path to the `nfua-desktop` game-mode pause marker (`$XDG_RUNTIME_DIR/nfua-gamemode.json`).
pub fn desktop_gamemode_marker_path() -> PathBuf {
    core::fence(paths::runtime_dir().join("nfua-gamemode.json"))
}

fn display_tag() -> String {
    let raw = env::var("DISPLAY").unwrap_or_else(|_| ":0".into());
    raw.split('.').next().unwrap_or(":0").replace('/', "_")
}

/// Resolve the `nfua-actioncenter` Unix socket, respecting test isolation.
pub fn ac_socket_path() -> Option<PathBuf> {
    if let Ok(over) = env::var("NFUA_GAMEMODE_AC_SOCKET") {
        let t = over.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    if !core::may_act() || core::test_env() {
        return None;
    }
    let sock = ipc::socket_path("nfua-actioncenter", false);
    sock.exists().then_some(sock)
}

/// Resolve the `nfua-desktop` Unix socket, respecting test isolation.
pub fn desktop_socket_path() -> Option<PathBuf> {
    if let Ok(over) = env::var("NFUA_GAMEMODE_DESKTOP_SOCKET") {
        let t = over.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    if !core::may_act() || core::test_env() {
        return None;
    }
    if let Ok(s) = env::var("NFUA_DESKTOP_SERVER") {
        let t = s.trim();
        if !t.is_empty() {
            let p = if t.starts_with('/') {
                PathBuf::from(t)
            } else {
                paths::runtime_dir().join(format!("{t}{}.sock", display_tag()))
            };
            if p.exists() {
                return Some(p);
            }
        }
    }
    let disp_sock = paths::runtime_dir().join(format!("nfua-desktop{}.sock", display_tag()));
    if disp_sock.exists() {
        return Some(disp_sock);
    }
    let generic = ipc::socket_path("nfua-desktop", false);
    generic.exists().then_some(generic)
}

/// Send a single line command over a Unix domain socket with tight timeouts so the
/// caller loop never blocks on a slow or unresponsive peer.
pub fn send_ipc_nonblocking(sock: &Path, line: &str) -> bool {
    let Ok(mut stream) = UnixStream::connect(sock) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(IPC_IO_TIMEOUT));
    let _ = stream.set_read_timeout(Some(IPC_IO_TIMEOUT));
    let _ = stream.set_nonblocking(true);
    let payload = format!("{}\n", line.trim());
    stream.write_all(payload.as_bytes()).is_ok()
}

fn path_stem_lower(raw: &str) -> String {
    let norm = raw.replace('\\', "/");
    let base = Path::new(&norm)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    base.strip_suffix(".exe").unwrap_or(&base).to_string()
}

/// Check whether a process / window belongs to a supported Creator application.
pub fn match_creator_app(
    comm: &str,
    argv: &[String],
    exe: &str,
    wm_class: &str,
    extra_allowlist: &[String],
) -> Option<String> {
    if core::is_game_helper(comm, argv) || comm.starts_with("nfua-") {
        return None;
    }
    let joined_exe = format!(
        "{} {}",
        argv.first().map(String::as_str).unwrap_or(""),
        exe
    );
    if joined_exe.contains("/.steam/")
        || joined_exe.contains("/.local/share/Steam/")
        || joined_exe.contains("pressure-vessel")
    {
        return None;
    }

    let mut cands: Vec<String> = Vec::new();
    let push_cand = |cands: &mut Vec<String>, s: String| {
        if !s.is_empty() && !cands.iter().any(|x| x == &s) {
            cands.push(s);
        }
    };

    push_cand(&mut cands, comm.trim().to_ascii_lowercase());
    push_cand(&mut cands, path_stem_lower(exe));
    if let Some(a0) = argv.first() {
        push_cand(&mut cands, path_stem_lower(a0));
    }
    if !wm_class.trim().is_empty() {
        let wc = wm_class.trim().to_ascii_lowercase();
        push_cand(&mut cands, wc.clone());
        if let Some(last) = wc.rsplit('.').next() {
            push_cand(&mut cands, last.to_string());
        }
    }

    let extra_lower: Vec<String> = extra_allowlist
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    for cand in &cands {
        if CREATOR_APPS.contains(&cand.as_str()) || extra_lower.iter().any(|e| e == cand) {
            return Some(cand.clone());
        }
    }
    None
}

fn creator_allowlist(settings: &Value) -> Vec<String> {
    settings
        .get("creator_apps")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn window_map_from_probe(windows: &[WindowProbeInfo]) -> WindowMap {
    let mut map: WindowMap = BTreeMap::new();
    for w in windows {
        if w.pid > 0 {
            map.entry(w.pid)
                .or_default()
                .push((w.wm_class.clone(), w.title.clone()));
        }
    }
    map
}

/// Evaluate the current [`FocusTarget`] from running processes, X11 windows, and
/// manual Game Mode state.
pub fn detect_focus_target(
    procs: &BTreeMap<u32, Proc>,
    windows: &[WindowProbeInfo],
    settings: &Value,
    game_mode_on: bool,
    now: f64,
) -> Option<FocusTarget> {
    let win_map = window_map_from_probe(windows);
    let (active_games, _, _) = core::active_game_pids(procs, Some(&win_map), now);
    if !active_games.is_empty() {
        let rep = active_games
            .iter()
            .filter_map(|pid| procs.get(pid))
            .find(|p| !core::is_game_helper(&p.comm, &p.argv));
        let app = rep.map(core::app_key).unwrap_or_else(|| "game".to_string());
        let pid = rep.map(|p| p.pid).or_else(|| active_games.iter().next().copied());
        return Some(FocusTarget {
            profile: FocusProfile::Game,
            app,
            pid,
        });
    }

    let extra_creator = creator_allowlist(settings);
    for w in windows {
        if !w.fullscreen {
            continue;
        }
        let matched = if let Some(p) = procs.get(&w.pid) {
            if p.game {
                None
            } else {
                match_creator_app(&p.comm, &p.argv, &p.exe, &w.wm_class, &extra_creator)
            }
        } else if w.pid == 0 && !w.wm_class.is_empty() {
            match_creator_app("", &[], "", &w.wm_class, &extra_creator)
        } else {
            None
        };
        if let Some(app) = matched {
            return Some(FocusTarget {
                profile: FocusProfile::Creator,
                app,
                pid: (w.pid > 0).then_some(w.pid),
            });
        }
    }

    if game_mode_on {
        return Some(FocusTarget {
            profile: FocusProfile::Manual,
            app: "manual".to_string(),
            pid: None,
        });
    }
    None
}

fn set_desktop_wallpaper_paused(paused: bool, profile: Option<FocusProfile>) -> bool {
    let marker = desktop_gamemode_marker_path();
    if let Some(parent) = marker.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let payload = if paused {
        json!({
            "active": true,
            "profile": profile.map(FocusProfile::as_str).unwrap_or("manual"),
        })
    } else {
        json!({"active": false})
    };
    let wrote = sys::write_atomic_fsync(
        &marker,
        serde_json::to_string(&payload)
            .unwrap_or_else(|_| "{\"active\":false}".into())
            .as_bytes(),
    )
    .is_ok();
    if let Some(sock) = desktop_socket_path() {
        let _ = send_ipc_nonblocking(&sock, "STATUS");
    }
    wrote
}

/// Engage Auto-Focus DND and/or desktop wallpaper pause for `target` per `settings`.
/// Respects `core::may_act()` — returns inactive state inside ungated automation sessions.
pub fn engage(target: &FocusTarget, settings: &Value) -> FocusRuntimeState {
    if !core::may_act() {
        return FocusRuntimeState::default();
    }
    let policy = FocusPolicy::from_settings(settings);
    let prev = read_focus_state();

    let mut dnd_sent = prev.dnd_sent;
    if policy.auto_focus_dnd {
        if let Some(sock) = ac_socket_path() {
            let cmd = format!("FOCUS_ON {}", target.profile.as_str());
            let _ = send_ipc_nonblocking(&sock, &cmd);
        }
        dnd_sent = true;
    } else if prev.dnd_sent {
        if let Some(sock) = ac_socket_path() {
            let _ = send_ipc_nonblocking(&sock, "FOCUS_OFF");
        }
        dnd_sent = false;
    }

    let mut wallpaper_paused = prev.wallpaper_paused;
    if policy.auto_pause_wallpaper {
        let _ = set_desktop_wallpaper_paused(true, Some(target.profile));
        wallpaper_paused = true;
    } else if prev.wallpaper_paused {
        let _ = set_desktop_wallpaper_paused(false, None);
        wallpaper_paused = false;
    }

    let next = FocusRuntimeState {
        active: dnd_sent || wallpaper_paused,
        profile: Some(target.profile),
        app: target.app.clone(),
        pid: target.pid,
        dnd_sent,
        wallpaper_paused,
    };
    write_focus_state(&next);
    next
}

/// Cleanly restore Auto-Focus DND (`FOCUS_OFF`) and desktop wallpaper pause when exiting.
/// Respects `core::may_act()`.
pub fn disengage() -> FocusRuntimeState {
    if !core::may_act() {
        return FocusRuntimeState::default();
    }
    let prev = read_focus_state();
    if prev.dnd_sent {
        if let Some(sock) = ac_socket_path() {
            let _ = send_ipc_nonblocking(&sock, "FOCUS_OFF");
        }
    }
    if prev.wallpaper_paused {
        let _ = set_desktop_wallpaper_paused(false, None);
    }
    let next = FocusRuntimeState::default();
    if prev.active || prev.dnd_sent || prev.wallpaper_paused || focus_state_path().exists() {
        write_focus_state(&next);
    }
    next
}

/// Synchronize Auto-Focus state against the latest `procs` and `windows` snapshot.
pub fn sync(
    procs: &BTreeMap<u32, Proc>,
    windows: &[WindowProbeInfo],
    settings: &Value,
    game_mode_on: bool,
    declined_pids: &[u32],
    now: f64,
) -> FocusRuntimeState {
    if !core::may_act() {
        return FocusRuntimeState::default();
    }
    let policy = FocusPolicy::from_settings(settings);
    let mut target = detect_focus_target(procs, windows, settings, game_mode_on, now);
    if !game_mode_on {
        if let Some(ref t) = target {
            if let Some(pid) = t.pid {
                if declined_pids.contains(&pid) {
                    target = None;
                }
            }
        }
    }

    let cur = read_focus_state();
    match target {
        Some(t) if policy.auto_focus_dnd || policy.auto_pause_wallpaper => {
            let unchanged = cur.active
                && cur.profile == Some(t.profile)
                && cur.app == t.app
                && cur.dnd_sent == policy.auto_focus_dnd
                && cur.wallpaper_paused == policy.auto_pause_wallpaper;
            if unchanged {
                cur
            } else {
                engage(&t, settings)
            }
        }
        _ => {
            if cur.active || cur.dnd_sent || cur.wallpaper_paused {
                disengage()
            } else {
                cur
            }
        }
    }
}
