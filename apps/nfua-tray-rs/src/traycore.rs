//! Tray settings backend mirroring `nfua-tray/traycore.py`, `tasktray.py`,
//! `xfcetray.py`, and `app.py`'s non-blocking `Loader` + `collect`.
//!
//! - Uses `io.github.nfuaos.Taskbar` (or `$NFUA_TASKBAR_APP_ID`) over session D-Bus
//!   when running, falling back to `xfce4-panel` / `org.xfce.Xfconf`.
//! - Enumerates `org.kde.StatusNotifierWatcher` (`RegisteredStatusNotifierItems`) and
//!   fetches each `StatusNotifierItem` in its own worker thread (5 s timeout) so slow
//!   apps never stall the UI or fast apps.
//! - Matches PIDs to `.desktop` entries via systemd cgroup unit + `Exec=` verification.
//! - Persists seen tray apps atomically in `~/.config/nfua/tray/config.json` (or
//!   `$NFUA_TRAY_CONFIG_DIR/config.json`).

use nfua_common_rs::icon_loader::IconPixmap;
use nfua_common_rs::paths::{self, XdgKind};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedValue, Value};

pub const DEFAULT_TASKBAR_APP_ID: &str = "io.github.nfuaos.Taskbar";
pub const XFCE_CHANNEL: &str = "xfce4-panel";
pub const LEGACY_PREFIX: &str = "legacy:";

/// System icons on `nfua-taskbar` (exact order, titles, and slot IDs from `tasktray.py`).
pub const TASKBAR_SYSTEM_ICONS: &[(&str, &str, &str)] = &[
    ("bar:network", "Network", "symbol.ethernet"),
    ("bar:volume", "Volume", "symbol.volume-3"),
    ("bar:layout", "Input indicator", "symbol.keyboard"),
    ("bar:clock", "Clock (time and date)", "symbol.date-time"),
    ("bar:solarclock", "Sunrise / sunset clock", "symbol.brightness"),
    ("bar:actioncenter", "Action Center", "nfua:actioncenter"),
];

pub const TASKBAR_ORDER: &[&str] = &[
    "start",
    "tasks",
    "tray",
    "network",
    "volume",
    "layout",
    "clock",
    "solarclock",
    "actioncenter",
    "peek",
];

/// System icons on `xfce4-panel` (exact order, titles, and slot IDs from `xfcetray.py`).
pub const XFCE_SYSTEM_ICONS: &[(&str, &str, &str)] = &[
    ("xfce:pulseaudio", "Volume", "symbol.volume-3"),
    ("xfce:xkb", "Input indicator", "symbol.keyboard"),
    ("xfce:power-manager-plugin", "Power", "symbol.battery"),
    ("xfce:clock", "Clock (Xfce)", "symbol.date-time"),
    ("xfce:solarclock", "Sunrise / sunset clock", "symbol.brightness"),
    ("xfce:actioncenter", "Action Center", "nfua:actioncenter"),
];

pub const XFCE_ORDER: &[&str] = &[
    "systray",
    "pulseaudio",
    "xkb",
    "power-manager-plugin",
    "clock",
    "solarclock",
    "actioncenter",
    "showdesktop",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Taskbar,
    Xfce,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Show,
    Notify,
    Off,
    Auto,
}

/// Live tray state returned by either `nfua-taskbar` or `xfce4-panel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayState {
    pub backend: BackendKind,
    pub live: bool,
    pub known: Vec<String>,
    pub shown: Vec<String>,
    pub hidden: Vec<String>,
    pub extra: Vec<String>,
    pub running: Vec<String>,
    pub xembed: HashMap<String, String>,
    pub hide_new: bool,
    pub items: Vec<String>,
    pub available: Vec<String>,
    // XFCE-only fields
    pub xfce_tray_id: Option<i32>,
    pub xfce_panel_key: Option<String>,
    pub xfce_plugin_ids: Vec<i32>,
    pub xfce_plugins: HashMap<i32, String>,
}

/// Generic tray write request mirroring `tray_write(state, **keys)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrayWriteReq {
    pub shown: Option<Vec<String>>,
    pub hidden: Option<Vec<String>>,
    pub order: Option<Vec<String>>,
    pub hide_new: Option<bool>,
    pub extra: Option<Vec<String>>,
}

impl TrayWriteReq {
    pub fn is_empty(&self) -> bool {
        self.shown.is_none()
            && self.hidden.is_none()
            && self.order.is_none()
            && self.hide_new.is_none()
            && self.extra.is_none()
    }
}

/// Properties read from one live `org.kde.StatusNotifierItem` over D-Bus.
#[derive(Debug, Clone)]
pub struct SniProps {
    pub id: String,
    pub title: String,
    pub status: String,
    pub icon_name: String,
    pub icon_theme_path: String,
    pub tooltip_title: String,
    pub pixmap: Option<IconPixmap>,
    pub pid: u32,
}

/// Compact visual fingerprint used to skip redundant tray repaints.
pub type VisualFingerprint = (String, String, String, String, Option<(u32, u32, usize)>);

impl SniProps {
    pub fn visual_fingerprint(&self) -> VisualFingerprint {
        (
            self.title.clone(),
            self.status.clone(),
            self.icon_name.clone(),
            self.tooltip_title.clone(),
            self.pixmap.as_ref().map(|p| (p.w, p.h, p.rgba.len())),
        )
    }
}

/// Persistent app record inside `~/.config/nfua/tray/config.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppRecord {
    #[serde(default)]
    pub first_seen: u64,
    #[serde(default)]
    pub last_seen: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_icon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrayConfig {
    #[serde(default)]
    pub apps: BTreeMap<String, AppRecord>,
}

/// One UI row item (either an app icon or a system icon).
#[derive(Debug, Clone)]
pub struct TrayItem {
    pub id: String,
    pub title: String,
    pub sub: String,
    pub icon: Option<String>,
    pub icon_path: Option<String>,
    pub desktop_icon: Option<String>,
    pub pixmap: Option<IconPixmap>,
    pub running: bool,
    pub active: bool,
    pub choice: Choice,
    pub system: bool,
    pub locked: bool,
}

impl TrayItem {
    /// Exact match with `app.py:on_bar`.
    pub fn on_bar(&self) -> bool {
        self.choice == Choice::Show || (self.choice == Choice::Auto && self.active && self.running)
    }
}

// ---------------------------------------------------------------------------
// Config paths & atomic load/save
// ---------------------------------------------------------------------------

pub fn conf_dir() -> PathBuf {
    if let Ok(own) = env::var("NFUA_TRAY_CONFIG_DIR") {
        if !own.trim().is_empty() {
            return PathBuf::from(own);
        }
    }
    paths::config_dir("tray")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("tray"))
}

pub fn config_path() -> PathBuf {
    conf_dir().join("config.json")
}

pub fn windows_path() -> PathBuf {
    conf_dir().join("windows.json")
}

pub fn taskbar_app_id() -> String {
    env::var("NFUA_TASKBAR_APP_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_TASKBAR_APP_ID.to_string())
}

pub fn load_config() -> TrayConfig {
    load_config_from(&config_path())
}

pub fn load_config_from(path: &Path) -> TrayConfig {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<TrayConfig>(&text).unwrap_or_default(),
        Err(_) => TrayConfig::default(),
    }
}

pub fn save_config(cfg: &TrayConfig) -> std::io::Result<()> {
    save_config_to(&config_path(), cfg)
}

pub fn save_config_to(path: &Path, cfg: &TrayConfig) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let body = serde_json::to_string_pretty(cfg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let res = (|| {
        let mut f = fs::File::create(&tmp)?;
        std::io::Write::write_all(&mut f, body.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        // Never leave a half-written `config.json.<pid>.tmp` behind on a full disk / EACCES.
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Desktop entry matching (exact parity with traycore.py)
// ---------------------------------------------------------------------------

pub fn app_dirs() -> Vec<PathBuf> {
    let mut out = vec![paths::xdg_base(XdgKind::Data).join("applications")];
    let data_dirs =
        env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".to_string());
    for d in data_dirs.split(':') {
        if !d.is_empty() {
            out.push(PathBuf::from(d).join("applications"));
        }
    }
    out
}

pub fn autostart_dir() -> PathBuf {
    paths::xdg_base(XdgKind::Config).join("autostart")
}

/// A tray id that can safely name a desktop entry (no path parts, no spaces).
pub fn safe_id(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 200 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

pub fn find_desktop(desktop_id: &str) -> Option<PathBuf> {
    if !safe_id(desktop_id) {
        return None;
    }
    let fname = format!("{desktop_id}.desktop");
    for d in app_dirs()
        .into_iter()
        .chain(std::iter::once(autostart_dir()))
    {
        let p = d.join(&fname);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

pub fn read_desktop(path: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(text) = fs::read_to_string(path) else {
        return out;
    };
    let mut in_entry = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if in_entry {
            if let Some((k, v)) = line.split_once('=') {
                out.entry(k.trim().to_string())
                    .or_insert_with(|| v.trim().to_string());
            }
        }
    }
    out
}

pub fn desktop_icon_for(item_id: &str) -> Option<String> {
    if !safe_id(item_id) {
        return None;
    }
    let p = find_desktop(item_id)?;
    read_desktop(&p)
        .get("Icon")
        .filter(|s| !s.is_empty())
        .cloned()
}

pub fn app_gone(app: &AppRecord) -> bool {
    let exe = app.exe.as_deref().unwrap_or("");
    if exe.is_empty() {
        return false;
    }
    if Path::new(exe).exists() {
        return false;
    }
    if let Some(did) = app.desktop.as_deref() {
        if find_desktop(did).is_some() {
            return false;
        }
    }
    true
}

fn is_skip_interp(name: &str) -> bool {
    if matches!(
        name,
        "python3" | "python" | "bash" | "sh" | "env" | "flatpak" | "exec" | "perl" | "node"
    ) {
        return true;
    }
    for prefix in ["python", "pypy", "perl", "ruby", "node"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                return true;
            }
        }
    }
    false
}

fn proc_keys(pid: u32) -> HashSet<String> {
    let mut keys = HashSet::new();
    let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return keys;
    };
    let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) else {
        return keys;
    };
    let argv: Vec<String> = cmdline
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    for a in argv.iter().take(3) {
        if !a.starts_with('-') {
            if let Some(base) = Path::new(a).file_name().and_then(|s| s.to_str()) {
                keys.insert(base.to_string());
            }
        }
        if a.contains('/') {
            keys.insert(a.clone());
        }
    }
    if let Some(base) = exe.file_name().and_then(|s| s.to_str()) {
        keys.insert(base.to_string());
    }
    keys.retain(|k| !k.is_empty() && !is_skip_interp(k));
    keys
}

fn exec_matches(path: &Path, keys: &HashSet<String>) -> bool {
    let de = read_desktop(path);
    let Some(ex) = de.get("Exec") else {
        return false;
    };
    for raw in ex.split_whitespace() {
        let tok = raw.trim_matches('"');
        if tok.is_empty() || tok.starts_with('%') || tok.contains('=') || tok.starts_with('-') {
            continue;
        }
        let base = Path::new(tok)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(tok);
        if is_skip_interp(base) {
            continue;
        }
        if keys.contains(tok) || keys.contains(base) {
            return true;
        }
    }
    false
}

fn unescape_systemd(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() && bytes[i + 1] == b'x' {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 2..i + 4]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_cgroup_app_id(cg: &str) -> Option<String> {
    for line in cg.lines() {
        let trimmed = line.trim();
        let Some(last) = trimmed.rsplit('/').next() else {
            continue;
        };
        if let Some(rest) = last.strip_prefix("app-") {
            if let Some(base) = rest.strip_suffix(".service") {
                let id = base.split('@').next().unwrap_or(base);
                if !id.is_empty() {
                    return Some(unescape_systemd(id));
                }
            } else if let Some(base) = rest.strip_suffix(".scope") {
                if let Some((prefix, hex)) = base.rsplit_once('-') {
                    if !prefix.is_empty()
                        && !hex.is_empty()
                        && hex.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        return Some(unescape_systemd(prefix));
                    }
                }
            }
        }
    }
    None
}

pub fn desktop_for_pid(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let keys = proc_keys(pid);
    if keys.is_empty() {
        return None;
    }
    let auto = autostart_dir();
    if let Ok(cg) = fs::read_to_string(format!("/proc/{pid}/cgroup")) {
        if let Some(did) = parse_cgroup_app_id(&cg) {
            let mut cands = vec![did.clone()];
            if let Some((_, rest)) = did.split_once('-') {
                cands.push(rest.to_string());
            }
            for c in &cands {
                for alt in [format!("net.local.{c}"), c.clone()] {
                    if let Some(p) = find_desktop(&alt) {
                        if !p.starts_with(&auto) && exec_matches(&p, &keys) {
                            return Some(alt);
                        }
                    }
                }
                if let Some(p) = find_desktop(c) {
                    if exec_matches(&p, &keys) {
                        return Some(c.clone());
                    }
                }
            }
        }
    }
    for dir in app_dirs() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".desktop"))
            .collect();
        names.sort();
        for n in names {
            if exec_matches(&dir.join(&n), &keys) {
                return Some(n[..n.len() - 8].to_string());
            }
        }
    }
    None
}

pub fn item_title(props: &SniProps, desktop_name: Option<&str>) -> String {
    let t = if !props.title.trim().is_empty() {
        props.title.as_str()
    } else if !props.tooltip_title.trim().is_empty() {
        props.tooltip_title.as_str()
    } else if let Some(dn) = desktop_name.filter(|s| !s.trim().is_empty()) {
        dn
    } else if !props.id.trim().is_empty() {
        props.id.as_str()
    } else {
        "?"
    };
    t.trim().to_string()
}

pub fn record_sni(cfg: &mut TrayConfig, props: &SniProps) {
    if props.id.is_empty() {
        return;
    }
    let now = now_unix();
    let app = cfg
        .apps
        .entry(props.id.clone())
        .or_insert_with(|| AppRecord {
            first_seen: now,
            ..Default::default()
        });
    if app.first_seen == 0 {
        app.first_seen = now;
    }
    if props.pid != 0 && app.desktop.is_none() {
        if let Some(did) = desktop_for_pid(props.pid) {
            app.desktop = Some(did);
        }
    }
    if props.pid != 0 {
        if let Ok(exe) = fs::read_link(format!("/proc/{}/exe", props.pid)) {
            app.exe = Some(exe.to_string_lossy().into_owned());
        }
    }
    let mut dname: Option<String> = None;
    if let Some(ref did) = app.desktop {
        if let Some(p) = find_desktop(did) {
            let de = read_desktop(&p);
            if let Some(n) = de.get("Name").filter(|s| !s.is_empty()) {
                dname = Some(n.clone());
                app.desktop_name = Some(n.clone());
            }
            if let Some(ic) = de.get("Icon").filter(|s| !s.is_empty()) {
                app.desktop_icon = Some(ic.clone());
            }
        }
    }
    app.title = Some(item_title(props, dname.as_deref()));
    if !props.icon_name.is_empty() {
        app.icon = Some(props.icon_name.clone());
    }
    if !props.icon_theme_path.is_empty() {
        app.icon_path = Some(props.icon_theme_path.clone());
    }
    app.last_seen = now;
}

// ---------------------------------------------------------------------------
// D-Bus helpers via zbus::blocking
// ---------------------------------------------------------------------------

fn session_conn(timeout_ms: u64) -> Result<Connection, String> {
    zbus::blocking::connection::Builder::session()
        .map_err(|e| format!("session bus builder: {e}"))?
        .method_timeout(Duration::from_millis(timeout_ms.max(500)))
        .build()
        .map_err(|e| format!("session bus connect: {e}"))
}

pub fn has_owner(conn: &Connection, name: &str) -> bool {
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(name,),
    )
    .ok()
    .and_then(|m| m.body().deserialize::<bool>().ok())
    .unwrap_or(false)
}

pub fn pid_of(conn: &Connection, name: &str) -> u32 {
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetConnectionUnixProcessID",
        &(name,),
    )
    .ok()
    .and_then(|m| m.body().deserialize::<u32>().ok())
    .unwrap_or(0)
}

pub fn split_entry(entry: &str) -> (&str, String) {
    if let Some((svc, rest)) = entry.split_once('/') {
        (svc, format!("/{rest}"))
    } else {
        (entry, "/StatusNotifierItem".to_string())
    }
}

pub fn registered_items_on(conn: &Connection) -> Vec<String> {
    let Ok(reply) = conn.call_method(
        Some("org.kde.StatusNotifierWatcher"),
        "/StatusNotifierWatcher",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &(
            "org.kde.StatusNotifierWatcher",
            "RegisteredStatusNotifierItems",
        ),
    ) else {
        return Vec::new();
    };
    let Ok(val) = reply.body().deserialize::<OwnedValue>() else {
        return Vec::new();
    };
    Vec::<String>::try_from(val).unwrap_or_default()
}

/// Largest SNI pixmap side we accept from an (untrusted) tray item; anything bigger is skipped
/// so a hostile item cannot make us convert / cache a multi-hundred-MB RGBA buffer.
pub const MAX_SNI_PIXMAP_SIDE: i32 = 1024;

/// Convert SNI ARGB32 big-endian pixmap list into the single `IconPixmap` closest to `want` px.
pub fn best_sni_pixmap(pixmaps: &[(i32, i32, Vec<u8>)], want: i32) -> Option<IconPixmap> {
    let mut best: Option<(i64, u32, u32, &[u8])> = None;
    for (w, h, data) in pixmaps {
        if *w <= 0 || *h <= 0 || *w > MAX_SNI_PIXMAP_SIDE || *h > MAX_SNI_PIXMAP_SIDE {
            continue;
        }
        let need = (*w as usize).saturating_mul(*h as usize).saturating_mul(4);
        if data.len() < need {
            continue;
        }
        let score = (i64::from(*w) - i64::from(want)).abs() + if *w >= want { 0 } else { 1000 };
        if best.map(|b| score < b.0).unwrap_or(true) {
            best = Some((score, *w as u32, *h as u32, &data[..need]));
        }
    }
    let (_, w, h, src) = best?;
    let mut rgba = vec![0u8; src.len()];
    for (s, d) in src.as_chunks::<4>().0.iter().zip(rgba.as_chunks_mut::<4>().0) {
        // SNI IconPixmap is network byte order ARGB32 -> straight RGBA8
        d[0] = s[1]; // R
        d[1] = s[2]; // G
        d[2] = s[3]; // B
        d[3] = s[0]; // A
    }
    Some(IconPixmap { w, h, rgba })
}

pub fn sni_props_on(conn: &Connection, entry: &str) -> Option<SniProps> {
    let (svc, path) = split_entry(entry);
    let reply = conn
        .call_method(
            Some(svc),
            path.as_str(),
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &("org.kde.StatusNotifierItem",),
        )
        .ok()?;
    let map = reply
        .body()
        .deserialize::<HashMap<String, OwnedValue>>()
        .ok()?;

    let get_str = |k: &str| -> String {
        map.get(k)
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or("")
            .to_string()
    };

    let id = get_str("Id");
    let title = get_str("Title");
    let status = get_str("Status");
    let icon_name = get_str("IconName");
    let icon_theme_path = get_str("IconThemePath");

    let tooltip_title = map
        .get("ToolTip")
        .and_then(|v| {
            if let Value::Structure(st) = &**v {
                st.fields()
                    .get(2)
                    .and_then(|f| <&str>::try_from(f).ok())
                    .map(str::to_string)
            } else {
                None
            }
        })
        .unwrap_or_default();

    let pixmap = map.get("IconPixmap").and_then(|v| {
        let list = Vec::<(i32, i32, Vec<u8>)>::try_from(v.try_clone().ok()?).ok()?;
        best_sni_pixmap(&list, 64)
    });

    let pid = pid_of(conn, svc);
    Some(SniProps {
        id,
        title,
        status,
        icon_name,
        icon_theme_path,
        tooltip_title,
        pixmap,
        pid,
    })
}

// ---------------------------------------------------------------------------
// Taskbar backend (tasktray.py)
// ---------------------------------------------------------------------------

pub fn parse_taskbar_status_json(bar: &JsonValue) -> Result<TrayState, String> {
    let tray = bar
        .get("tray")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "the taskbar has no tray part (or is an older version)".to_string())?;
    if !tray.contains_key("cfg_order") {
        return Err("the taskbar has no tray part (or is an older version)".to_string());
    }
    let str_vec = |v: Option<&JsonValue>| -> Vec<String> {
        v.and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };

    let cfg_order = str_vec(tray.get("cfg_order"));
    let cfg_shown = str_vec(tray.get("cfg_shown"));
    let mut known = cfg_order;
    for x in &cfg_shown {
        if !known.contains(x) {
            known.push(x.clone());
        }
    }
    let shown: Vec<String> = known
        .iter()
        .filter(|x| cfg_shown.contains(x))
        .cloned()
        .collect();
    let hidden: Vec<String> = known
        .iter()
        .filter(|x| !cfg_shown.contains(x))
        .cloned()
        .collect();

    let items = str_vec(bar.get("items"));
    let available = bar
        .get("available")
        .and_then(JsonValue::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(JsonValue::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_else(|| TASKBAR_ORDER.iter().map(|s| (*s).to_string()).collect());

    let sys_keys: HashSet<&str> = TASKBAR_SYSTEM_ICONS.iter().map(|(k, _, _)| *k).collect();
    let present: Vec<String> = items
        .iter()
        .map(|n| format!("bar:{n}"))
        .filter(|k| sys_keys.contains(k.as_str()))
        .collect();

    let mut running = str_vec(tray.get("shown"));
    running.extend(str_vec(tray.get("hidden")));

    let mut xembed = HashMap::new();
    if let Some(icons) = tray
        .get("xembed")
        .and_then(|v| v.get("icons"))
        .and_then(JsonValue::as_array)
    {
        for entry in icons {
            if let Some(id) = entry.get("id").and_then(JsonValue::as_str) {
                let title = entry
                    .get("title")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id);
                xembed.insert(id.to_string(), title.to_string());
            }
        }
    }

    // M-79: omitted new_icons defaults to "bar" (hide_new = false)
    let hide_new = tray
        .get("new_icons")
        .and_then(JsonValue::as_str)
        .unwrap_or("bar")
        == "overflow";

    Ok(TrayState {
        backend: BackendKind::Taskbar,
        live: true,
        known,
        shown,
        hidden,
        extra: present,
        running,
        xembed,
        hide_new,
        items,
        available,
        xfce_tray_id: None,
        xfce_panel_key: None,
        xfce_plugin_ids: Vec::new(),
        xfce_plugins: HashMap::new(),
    })
}

fn taskbar_state(conn: &Connection) -> Result<TrayState, String> {
    let app_id = taskbar_app_id();
    if !has_owner(conn, &app_id) {
        return Err("the taskbar is not running".into());
    }
    let path = format!("/{}", app_id.replace('.', "/"));
    let hooks = format!("{app_id}.Hooks");
    let reply = conn
        .call_method(
            Some(app_id.as_str()),
            path.as_str(),
            Some(hooks.as_str()),
            "Status",
            &(),
        )
        .map_err(|e| format!("no answer from the taskbar: {e}"))?;
    let text = reply
        .body()
        .deserialize::<String>()
        .map_err(|e| format!("invalid taskbar Status reply: {e}"))?;
    let bar: JsonValue =
        serde_json::from_str(&text).map_err(|e| format!("invalid taskbar JSON: {e}"))?;
    parse_taskbar_status_json(&bar)
}

fn taskbar_activate(conn: &Connection, action_name: &str, payload: &str) -> Result<(), String> {
    let app_id = taskbar_app_id();
    let path = format!("/{}", app_id.replace('.', "/"));
    let params: Vec<Value<'_>> = vec![Value::from(payload)];
    let platform: HashMap<&str, Value<'_>> = HashMap::new();
    conn.call_method(
        Some(app_id.as_str()),
        path.as_str(),
        Some("org.gtk.Actions"),
        "Activate",
        &(action_name, params, platform),
    )
    .map_err(|e| format!("taskbar action {action_name}: {e}"))?;
    Ok(())
}

pub fn build_taskbar_tray_set(st: &TrayState, req: &TrayWriteReq) -> Option<JsonValue> {
    let mut obj = serde_json::Map::new();
    if req.shown.is_some() || req.hidden.is_some() || req.order.is_some() {
        let mut shown = req.shown.clone().unwrap_or_else(|| st.shown.clone());
        let mut hidden = req.hidden.clone().unwrap_or_else(|| st.hidden.clone());
        if req.shown.is_some() {
            hidden.retain(|x| !shown.contains(x));
        }
        if req.hidden.is_some() {
            shown.retain(|x| !hidden.contains(x));
        }
        let base: Vec<String> = if let Some(ref ord) = req.order {
            let mut v = ord.clone();
            for x in &st.known {
                if !v.contains(x) {
                    v.push(x.clone());
                }
            }
            v
        } else {
            st.known.clone()
        };
        let keep: HashSet<&str> = shown
            .iter()
            .chain(hidden.iter())
            .map(String::as_str)
            .collect();
        let mut order: Vec<String> = base
            .iter()
            .filter(|x| keep.contains(x.as_str()))
            .cloned()
            .collect();
        for x in shown.iter().chain(hidden.iter()) {
            if !order.contains(x) {
                order.push(x.clone());
            }
        }
        obj.insert("shown".into(), json!(shown));
        obj.insert("order".into(), json!(order));
    }
    if let Some(hn) = req.hide_new {
        obj.insert(
            "new_icons".into(),
            json!(if hn { "overflow" } else { "bar" }),
        );
    }
    if obj.is_empty() {
        None
    } else {
        Some(JsonValue::Object(obj))
    }
}

pub fn build_taskbar_items_set(st: &TrayState, extra: &[String]) -> Option<Vec<String>> {
    let wanted: HashSet<&str> = extra
        .iter()
        .filter_map(|w| w.strip_prefix("bar:"))
        .collect();
    let ours: HashSet<&str> = TASKBAR_SYSTEM_ICONS
        .iter()
        .filter_map(|(k, _, _)| k.strip_prefix("bar:"))
        .collect();
    let mut items: Vec<String> = st
        .items
        .iter()
        .filter(|n| !ours.contains(n.as_str()) || wanted.contains(n.as_str()))
        .cloned()
        .collect();
    for &name in TASKBAR_ORDER {
        let is_avail = st.available.is_empty() || st.available.iter().any(|a| a == name);
        if wanted.contains(name) && !items.iter().any(|i| i == name) && is_avail {
            let name_idx = TASKBAR_ORDER
                .iter()
                .position(|&o| o == name)
                .unwrap_or(TASKBAR_ORDER.len());
            let mut pos = 0usize;
            for (j, have) in items.iter().enumerate() {
                if let Some(h_idx) = TASKBAR_ORDER.iter().position(|&o| o == have) {
                    if h_idx < name_idx {
                        pos = j + 1;
                    }
                }
            }
            items.insert(pos, name.to_string());
        }
    }
    if items != st.items {
        Some(items)
    } else {
        None
    }
}

fn taskbar_write(conn: &Connection, st: &TrayState, req: &TrayWriteReq) -> Result<bool, String> {
    if let Some(payload) = build_taskbar_tray_set(st, req) {
        taskbar_activate(conn, "tray-set", &payload.to_string())?;
    }
    if let Some(ref extra) = req.extra {
        if let Some(items) = build_taskbar_items_set(st, extra) {
            let payload = serde_json::to_string(&items).map_err(|e| e.to_string())?;
            taskbar_activate(conn, "items-set", &payload)?;
        }
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// XFCE fallback backend (xfcetray.py)
// ---------------------------------------------------------------------------

fn value_as_string(v: &OwnedValue) -> Option<String> {
    <&str>::try_from(v).ok().map(str::to_string)
}

fn value_as_i32(v: &OwnedValue) -> Option<i32> {
    i32::try_from(v)
        .ok()
        .or_else(|| u32::try_from(v).ok().map(|u| u as i32))
}

fn value_as_string_list(v: &OwnedValue) -> Vec<String> {
    if let Ok(owned) = v.try_clone() {
        if let Ok(list) = Vec::<String>::try_from(owned) {
            return list;
        }
    }
    if let Value::Array(arr) = &**v {
        return arr
            .iter()
            .filter_map(|item| match item {
                Value::Str(s) => Some(s.to_string()),
                Value::Value(inner) => <&str>::try_from(inner.as_ref()).ok().map(str::to_string),
                _ => None,
            })
            .collect();
    }
    Vec::new()
}

fn value_as_i32_list(v: &OwnedValue) -> Vec<i32> {
    if let Ok(owned) = v.try_clone() {
        if let Ok(list) = Vec::<i32>::try_from(owned) {
            return list;
        }
    }
    if let Value::Array(arr) = &**v {
        return arr
            .iter()
            .filter_map(|item| match item {
                Value::I32(n) => Some(*n),
                Value::U32(n) => Some(*n as i32),
                Value::Value(inner) => i32::try_from(inner.as_ref())
                    .ok()
                    .or_else(|| u32::try_from(inner.as_ref()).ok().map(|u| u as i32)),
                _ => None,
            })
            .collect();
    }
    Vec::new()
}

fn xfconf_set_prop(conn: &Connection, prop: &str, val: Value<'_>) -> Result<(), String> {
    conn.call_method(
        Some("org.xfce.Xfconf"),
        "/org/xfce/Xfconf",
        Some("org.xfce.Xfconf"),
        "SetProperty",
        &(XFCE_CHANNEL, prop, val),
    )
    .map_err(|e| format!("xfconf SetProperty {prop}: {e}"))?;
    Ok(())
}

fn xfconf_reset(conn: &Connection, prop: &str, recursive: bool) -> Result<(), String> {
    conn.call_method(
        Some("org.xfce.Xfconf"),
        "/org/xfce/Xfconf",
        Some("org.xfce.Xfconf"),
        "ResetProperty",
        &(XFCE_CHANNEL, prop, recursive),
    )
    .map_err(|e| format!("xfconf ResetProperty {prop}: {e}"))?;
    Ok(())
}

fn xfconf_set_str_array(conn: &Connection, prop: &str, items: &[String]) -> Result<(), String> {
    if items.is_empty() {
        return xfconf_reset(conn, prop, false);
    }
    let vals: Vec<Value<'_>> = items.iter().map(|s| Value::from(s.as_str())).collect();
    xfconf_set_prop(conn, prop, Value::from(vals))
}

fn xfconf_set_i32_array(conn: &Connection, prop: &str, items: &[i32]) -> Result<(), String> {
    if items.is_empty() {
        return xfconf_reset(conn, prop, false);
    }
    let vals: Vec<Value<'_>> = items.iter().map(|&n| Value::from(n)).collect();
    xfconf_set_prop(conn, prop, Value::from(vals))
}

fn xfce_state(conn: &Connection) -> Result<TrayState, String> {
    if !(has_owner(conn, "org.xfce.Panel") && has_owner(conn, "org.xfce.Xfconf")) {
        return Err("xfce4-panel is not running".into());
    }
    let reply = conn
        .call_method(
            Some("org.xfce.Xfconf"),
            "/org/xfce/Xfconf",
            Some("org.xfce.Xfconf"),
            "GetAllProperties",
            &(XFCE_CHANNEL, "/"),
        )
        .map_err(|e| format!("xfconf GetAllProperties: {e}"))?;
    let allp = reply
        .body()
        .deserialize::<HashMap<String, OwnedValue>>()
        .map_err(|e| format!("xfconf decode: {e}"))?;

    let mut plugins: HashMap<i32, String> = HashMap::new();
    for (k, v) in &allp {
        let parts: Vec<&str> = k.split('/').collect();
        if parts.len() == 3 && parts[1] == "plugins" {
            if let Some(num) = parts[2].strip_prefix("plugin-") {
                if let Ok(pid) = num.parse::<i32>() {
                    let mut t = value_as_string(v).unwrap_or_default();
                    if t == "genmon" {
                        let cmd = allp
                            .get(&format!("{k}/command"))
                            .and_then(value_as_string)
                            .unwrap_or_default();
                        if cmd.contains("nfua-actioncenter") || cmd.contains("actioncenter") {
                            t = "actioncenter".to_string();
                        } else if cmd.contains("solar-clock") {
                            t = "solarclock".to_string();
                        }
                    }
                    plugins.insert(pid, t);
                }
            }
        }
    }

    let mut panel_key = None;
    let mut plugin_ids = Vec::new();
    for (k, v) in &allp {
        if k.starts_with("/panels/panel-") && k.ends_with("/plugin-ids") {
            let ids = value_as_i32_list(v);
            if ids
                .iter()
                .any(|id| plugins.get(id).map(String::as_str) == Some("systray"))
            {
                panel_key = Some(k.clone());
                plugin_ids = ids;
                break;
            }
        }
    }
    let tray = plugin_ids
        .iter()
        .copied()
        .find(|id| plugins.get(id).map(String::as_str) == Some("systray"))
        .ok_or_else(|| "no Status Tray plugin on the panel".to_string())?;

    let base = format!("/plugins/plugin-{tray}");
    let lst = |k: &str| -> Vec<String> {
        allp.get(&format!("{base}/{k}"))
            .map(value_as_string_list)
            .unwrap_or_default()
    };
    let known = lst("known-items");
    let hidden = lst("hidden-items");
    let lknown = lst("known-legacy-items");
    let lhidden = lst("hidden-legacy-items");

    let mut allk = known;
    allk.extend(lknown.into_iter().map(|x| format!("{LEGACY_PREFIX}{x}")));
    let mut allh = hidden;
    allh.extend(lhidden.into_iter().map(|x| format!("{LEGACY_PREFIX}{x}")));
    let shown: Vec<String> = allk
        .iter()
        .filter(|x| !allh.contains(x))
        .cloned()
        .collect();

    let present: Vec<String> = plugin_ids
        .iter()
        .filter_map(|id| plugins.get(id))
        .filter(|t| XFCE_ORDER.contains(&t.as_str()))
        .map(|t| format!("xfce:{t}"))
        .collect();

    let hide_new = allp
        .get(&format!("{base}/hide-new-items"))
        .and_then(|v| bool::try_from(v).ok().or_else(|| value_as_i32(v).map(|n| n != 0)))
        .unwrap_or(false);

    Ok(TrayState {
        backend: BackendKind::Xfce,
        live: true,
        known: allk,
        shown,
        hidden: allh,
        extra: present,
        running: Vec::new(),
        xembed: HashMap::new(),
        hide_new,
        items: Vec::new(),
        available: Vec::new(),
        xfce_tray_id: Some(tray),
        xfce_panel_key: panel_key,
        xfce_plugin_ids: plugin_ids,
        xfce_plugins: plugins,
    })
}

fn xfce_write(conn: &Connection, st: &TrayState, req: &TrayWriteReq) -> Result<bool, String> {
    let tray = st
        .xfce_tray_id
        .ok_or_else(|| "missing xfce tray plugin id".to_string())?;
    let base = format!("/plugins/plugin-{tray}");
    if req.hidden.is_some() || req.shown.is_some() {
        let mut hidden = req.hidden.clone().unwrap_or_else(|| st.hidden.clone());
        if let Some(ref shown) = req.shown {
            hidden.retain(|x| !shown.contains(x));
        }
        let sni_h: Vec<String> = hidden
            .iter()
            .filter(|x| !x.starts_with(LEGACY_PREFIX))
            .cloned()
            .collect();
        let leg_h: Vec<String> = hidden
            .iter()
            .filter_map(|x| x.strip_prefix(LEGACY_PREFIX).map(str::to_string))
            .collect();
        xfconf_set_str_array(conn, &format!("{base}/hidden-items"), &sni_h)?;
        xfconf_set_str_array(conn, &format!("{base}/hidden-legacy-items"), &leg_h)?;
    }
    if let Some(ref ord) = req.order {
        let mut full = ord.clone();
        for x in &st.known {
            if !full.contains(x) {
                full.push(x.clone());
            }
        }
        let sni_k: Vec<String> = full
            .iter()
            .filter(|x| !x.starts_with(LEGACY_PREFIX))
            .cloned()
            .collect();
        let leg_k: Vec<String> = full
            .iter()
            .filter_map(|x| x.strip_prefix(LEGACY_PREFIX).map(str::to_string))
            .collect();
        xfconf_set_str_array(conn, &format!("{base}/known-items"), &sni_k)?;
        xfconf_set_str_array(conn, &format!("{base}/known-legacy-items"), &leg_k)?;
    }
    if let Some(hn) = req.hide_new {
        xfconf_set_prop(conn, &format!("{base}/hide-new-items"), Value::from(hn))?;
    }
    if let Some(ref extra) = req.extra {
        let wanted: HashSet<&str> = extra
            .iter()
            .filter_map(|w| w.strip_prefix("xfce:"))
            .collect();
        let mut ids = st.xfce_plugin_ids.clone();
        let mut plugins = st.xfce_plugins.clone();
        let mut changed = false;
        for &id in &st.xfce_plugin_ids {
            if let Some(t) = plugins.get(&id).map(String::as_str) {
                if XFCE_ORDER.contains(&t)
                    && t != "systray"
                    && t != "showdesktop"
                    && !wanted.contains(t)
                {
                    ids.retain(|&x| x != id);
                    xfconf_reset(conn, &format!("/plugins/plugin-{id}"), true)?;
                    changed = true;
                }
            }
        }
        let mut present: HashSet<String> = ids
            .iter()
            .filter_map(|id| plugins.get(id).cloned())
            .collect();
        for &t in XFCE_ORDER {
            if wanted.contains(t) && !present.contains(t) {
                let Some(nid) = next_plugin_id(&plugins) else {
                    return Err("no free xfce4-panel plugin id".to_string());
                };
                plugins.insert(nid, t.to_string());
                let ptype = if t == "actioncenter" || t == "solarclock" {
                    "genmon"
                } else {
                    t
                };
                xfconf_set_prop(conn, &format!("/plugins/plugin-{nid}"), Value::from(ptype))?;
                let t_idx = XFCE_ORDER
                    .iter()
                    .position(|&o| o == t)
                    .unwrap_or(XFCE_ORDER.len());
                let mut pos = 0usize;
                for (j, &id) in ids.iter().enumerate() {
                    if let Some(pt) = plugins.get(&id) {
                        if let Some(p_idx) = XFCE_ORDER.iter().position(|&o| o == pt) {
                            if p_idx < t_idx {
                                pos = j + 1;
                            }
                        }
                    }
                }
                ids.insert(pos, nid);
                present.insert(t.to_string());
                changed = true;
            }
        }
        if changed {
            if let Some(ref pkey) = st.xfce_panel_key {
                xfconf_set_i32_array(conn, pkey, &ids)?;
            }
        }
        return Ok(changed);
    }
    Ok(false)
}

/// Next free xfce4-panel plugin id (`max + 1`), `None` instead of an i32 overflow panic when a
/// corrupt xfconf channel already holds `plugin-2147483647`.
pub fn next_plugin_id(plugins: &HashMap<i32, String>) -> Option<i32> {
    plugins.keys().copied().max().unwrap_or(0).max(0).checked_add(1)
}

pub fn reload_xfce_panel() {
    let extra = env::var("NFUA_TRAY_PANEL_ARGS").unwrap_or_default();
    let mut cmd = Command::new("xfce4-panel");
    cmd.arg("-r");
    for arg in extra.split_whitespace() {
        cmd.arg(arg);
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
}

// ---------------------------------------------------------------------------
// Unified tray_state / tray_write / choice_of / set_choice / collect
// ---------------------------------------------------------------------------

pub fn system_icons_for(st: Option<&TrayState>) -> &'static [(&'static str, &'static str, &'static str)] {
    match st.map(|s| s.backend) {
        Some(BackendKind::Xfce) => XFCE_SYSTEM_ICONS,
        _ => TASKBAR_SYSTEM_ICONS,
    }
}

pub fn tray_state() -> Option<TrayState> {
    let conn = session_conn(10000).ok()?;
    tray_state_on(&conn)
}

pub fn tray_state_on(conn: &Connection) -> Option<TrayState> {
    if let Ok(st) = taskbar_state(conn) {
        return Some(st);
    }
    xfce_state(conn).ok()
}

pub fn tray_write(st: &TrayState, req: &TrayWriteReq) -> Result<bool, String> {
    let conn = session_conn(10000)?;
    match st.backend {
        BackendKind::Taskbar => taskbar_write(&conn, st, req),
        BackendKind::Xfce => xfce_write(&conn, st, req),
    }
}

pub fn choice_of(st: Option<&TrayState>, item_id: &str, system: bool) -> Choice {
    let Some(st) = st else {
        return Choice::Auto;
    };
    if system {
        return if st.extra.iter().any(|x| x == item_id) {
            Choice::Show
        } else {
            Choice::Off
        };
    }
    if st.shown.iter().any(|x| x == item_id) {
        return Choice::Show;
    }
    if st.hidden.iter().any(|x| x == item_id) || st.hide_new {
        return Choice::Notify;
    }
    Choice::Auto
}

pub fn set_choice(st: &TrayState, item_id: &str, choice: Choice, system: bool) -> TrayWriteReq {
    if system {
        let mut extra: Vec<String> = st
            .extra
            .iter()
            .filter(|x| x.as_str() != item_id)
            .cloned()
            .collect();
        if choice != Choice::Off {
            extra.push(item_id.to_string());
        }
        let old_set: HashSet<&str> = st.extra.iter().map(String::as_str).collect();
        let new_set: HashSet<&str> = extra.iter().map(String::as_str).collect();
        if old_set != new_set {
            return TrayWriteReq {
                extra: Some(extra),
                ..Default::default()
            };
        }
        return TrayWriteReq::default();
    }

    let mut shown: Vec<String> = st
        .shown
        .iter()
        .filter(|x| x.as_str() != item_id)
        .cloned()
        .collect();
    let mut hidden: Vec<String> = st
        .hidden
        .iter()
        .filter(|x| x.as_str() != item_id)
        .cloned()
        .collect();
    match choice {
        Choice::Show => shown.push(item_id.to_string()),
        Choice::Notify => hidden.push(item_id.to_string()),
        Choice::Off | Choice::Auto => {}
    }
    let mut req = TrayWriteReq::default();
    if shown != st.shown {
        req.shown = Some(shown);
    }
    if hidden != st.hidden {
        req.hidden = Some(hidden);
    }
    req
}

/// Apply a `TrayWriteReq` optimistically to a copy of `TrayState` (`app.py:Window._apply`).
pub fn apply_optimistic(st: &mut TrayState, req: &TrayWriteReq) {
    if let Some(ref shown) = req.shown {
        st.shown = shown.clone();
        let mut hidden = req.hidden.clone().unwrap_or_else(|| st.hidden.clone());
        hidden.retain(|x| !st.shown.contains(x));
        st.hidden = hidden;
    } else if let Some(ref hidden) = req.hidden {
        st.hidden = hidden.clone();
        st.shown.retain(|x| !st.hidden.contains(x));
    }
    if let Some(ref order) = req.order {
        let mut known = order.clone();
        for x in &st.known {
            if !known.contains(x) {
                known.push(x.clone());
            }
        }
        st.known = known;
    }
    if let Some(hn) = req.hide_new {
        st.hide_new = hn;
    }
    if let Some(ref extra) = req.extra {
        st.extra = extra.clone();
    }
}

/// Build the sorted App and System item lists from `st`, `live`, and `cfg` (`app.py:collect`).
/// Never blocks on D-Bus!
pub fn collect(
    st: Option<&TrayState>,
    live: &HashMap<String, SniProps>,
    cfg: &TrayConfig,
) -> (Vec<TrayItem>, Vec<TrayItem>) {
    let on_tray: HashSet<&str> = st
        .map(|s| s.running.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let xembed: HashMap<&str, &str> = st
        .map(|s| {
            s.xembed
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect()
        })
        .unwrap_or_default();

    let mut apps: Vec<TrayItem> = Vec::new();
    for (sid, a) in &cfg.apps {
        if sid.is_empty() {
            continue;
        }
        let p = live.get(sid);
        let here = on_tray.contains(sid.as_str());
        if p.is_none() && !here && app_gone(a) {
            continue;
        }
        let mut desktop_icon = a.desktop_icon.clone();
        if p.and_then(|pr| pr.pixmap.as_ref()).is_none()
            && a.icon.is_none()
            && desktop_icon.is_none()
        {
            desktop_icon = desktop_icon_for(sid);
        }
        let sub = a
            .desktop_name
            .clone()
            .or_else(|| a.desktop.clone())
            .or_else(|| {
                a.exe
                    .as_deref()
                    .and_then(|e| Path::new(e).file_name())
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let active = match p {
            Some(pr) => pr.status == "Active" || pr.status == "NeedsAttention",
            None => here,
        };
        apps.push(TrayItem {
            id: sid.clone(),
            title: a.title.clone().filter(|t| !t.is_empty()).unwrap_or_else(|| sid.clone()),
            sub,
            icon: a.icon.clone(),
            icon_path: a.icon_path.clone(),
            desktop_icon,
            pixmap: p.and_then(|pr| pr.pixmap.clone()),
            running: p.is_some() || here,
            active,
            choice: choice_of(st, sid, false),
            system: false,
            locked: false,
        });
    }

    if let Some(st) = st {
        let have: HashSet<String> = apps.iter().map(|a| a.id.clone()).collect();
        let mut known = st.known.clone();
        let mut extra_running: Vec<&str> = on_tray
            .iter()
            .copied()
            .filter(|x| !known.iter().any(|k| k == x))
            .collect();
        extra_running.sort();
        for x in extra_running {
            known.push(x.to_string());
        }
        for kid in known {
            if have.contains(&kid) {
                continue;
            }
            let name = kid.strip_prefix(LEGACY_PREFIX).unwrap_or(&kid);
            let did = if safe_id(name) && find_desktop(name).is_some() {
                Some(name.to_string())
            } else {
                None
            };
            let de = did
                .as_deref()
                .and_then(find_desktop)
                .map(|p| read_desktop(&p))
                .unwrap_or_default();
            let old_style = kid.starts_with(LEGACY_PREFIX) || xembed.contains_key(kid.as_str());
            let title = de
                .get("Name")
                .filter(|s| !s.is_empty())
                .cloned()
                .or_else(|| xembed.get(kid.as_str()).map(|s| (*s).to_string()))
                .unwrap_or_else(|| name.to_string());
            let sub = if old_style {
                "old-style tray icon".to_string()
            } else {
                did.clone().unwrap_or_default()
            };
            let icon = de
                .get("Icon")
                .filter(|s| !s.is_empty())
                .cloned()
                .or_else(|| Some(name.to_string()));
            apps.push(TrayItem {
                id: kid.clone(),
                title,
                sub,
                icon,
                icon_path: None,
                desktop_icon: None,
                pixmap: None,
                running: on_tray.contains(kid.as_str()),
                active: true,
                choice: choice_of(Some(st), &kid, false),
                system: false,
                locked: false,
            });
        }
        let pos: HashMap<&str, usize> = st
            .known
            .iter()
            .enumerate()
            .map(|(i, k)| (k.as_str(), i))
            .collect();
        apps.sort_by(|a, b| {
            let ka = (
                !a.running && !pos.contains_key(a.id.as_str()),
                pos.get(a.id.as_str()).copied().unwrap_or(usize::MAX),
                a.title.to_lowercase(),
            );
            let kb = (
                !b.running && !pos.contains_key(b.id.as_str()),
                pos.get(b.id.as_str()).copied().unwrap_or(usize::MAX),
                b.title.to_lowercase(),
            );
            ka.cmp(&kb)
        });
    } else {
        apps.sort_by(|a, b| {
            (!a.running, a.title.to_lowercase()).cmp(&(!b.running, b.title.to_lowercase()))
        });
    }

    let present: HashSet<&str> = st
        .map(|s| s.extra.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let sys_defs = system_icons_for(st);
    let mut sysi: Vec<TrayItem> = sys_defs
        .iter()
        .map(|&(pid, name, icon)| TrayItem {
            id: pid.to_string(),
            title: name.to_string(),
            sub: String::new(),
            icon: Some(icon.to_string()),
            icon_path: None,
            desktop_icon: None,
            pixmap: None,
            running: present.contains(pid),
            active: true,
            choice: choice_of(st, pid, true),
            system: true,
            locked: false,
        })
        .collect();
    let order: HashMap<&str, usize> = sys_defs
        .iter()
        .enumerate()
        .map(|(i, (k, _, _))| (*k, i))
        .collect();
    sysi.sort_by_key(|x| {
        (
            x.choice == Choice::Off,
            order.get(x.id.as_str()).copied().unwrap_or(usize::MAX),
        )
    });

    (apps, sysi)
}

// ---------------------------------------------------------------------------
// Non-blocking background Loader with Linux eventfd wakeup
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum LoaderEvent {
    State(Option<TrayState>),
    Entries(Vec<String>),
    Item(String, Option<SniProps>),
    Wrote(Option<String>),
}

type WriteJob = Box<dyn FnOnce() -> Result<(), String> + Send + 'static>;

/// One session-bus connection shared by every loader thread. Opening a fresh connection per
/// 2.5 s tick (state + entries + one per tray item) cost a SASL handshake, a `Hello` and a new
/// zbus executor thread each time; the shared one is cloned (cheap `Arc`) and only rebuilt
/// after the bus stops answering.
type SharedBus = Arc<Mutex<Option<Connection>>>;

/// Clone the shared connection, opening it on first use (or after `drop_shared_bus`).
fn shared_bus(bus: &SharedBus) -> Option<Connection> {
    let mut slot = bus.lock().ok()?;
    if let Some(c) = slot.as_ref() {
        return Some(c.clone());
    }
    let c = session_conn(10000).ok()?;
    *slot = Some(c.clone());
    Some(c)
}

fn drop_shared_bus(bus: &SharedBus) {
    if let Ok(mut slot) = bus.lock() {
        *slot = None;
    }
}

/// `org.freedesktop.DBus.Peer.Ping` on the bus daemon: `false` once the socket is gone.
fn bus_alive(conn: &Connection) -> bool {
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus.Peer"),
        "Ping",
        &(),
    )
    .is_ok()
}

/// Shared connection verified alive; a dead one (bus restarted) is replaced once.
fn live_shared_bus(bus: &SharedBus) -> Option<Connection> {
    let c = shared_bus(bus)?;
    if bus_alive(&c) {
        return Some(c);
    }
    drop_shared_bus(bus);
    shared_bus(bus)
}

/// Background D-Bus loader mirroring `app.py:Loader`.
/// Every SNI item runs on its own thread with a 5 s timeout so slow items never block the UI.
pub struct Loader {
    tx: Sender<LoaderEvent>,
    rx: Receiver<LoaderEvent>,
    busy: Arc<Mutex<HashSet<String>>>,
    bus: SharedBus,
    writer_tx: Sender<WriteJob>,
    wake_fd: OwnedFd,
}

impl Loader {
    pub fn new() -> std::io::Result<Self> {
        let raw_fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw_fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let wake_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let wake_raw = wake_fd.as_raw_fd();
        let (tx, rx) = mpsc::channel();
        let (writer_tx, writer_rx) = mpsc::channel::<WriteJob>();

        let tx_w = tx.clone();
        thread::Builder::new()
            .name("nfua-tray-writer".into())
            .spawn(move || {
                while let Ok(job) = writer_rx.recv() {
                    let err = job().err().map(|e| format!("Couldn't change the tray: {e}"));
                    let _ = tx_w.send(LoaderEvent::Wrote(err));
                    signal_eventfd(wake_raw);
                }
            })?;

        Ok(Self {
            tx,
            rx,
            busy: Arc::new(Mutex::new(HashSet::new())),
            bus: Arc::new(Mutex::new(None)),
            writer_tx,
            wake_fd,
        })
    }

    pub fn wake_raw_fd(&self) -> RawFd {
        self.wake_fd.as_raw_fd()
    }

    pub fn drain_wake(&self) {
        let mut buf = [0u8; 8];
        unsafe {
            let _ = libc::read(self.wake_fd.as_raw_fd(), buf.as_mut_ptr().cast(), 8);
        }
    }

    pub fn try_recv(&self) -> Option<LoaderEvent> {
        self.rx.try_recv().ok()
    }

    pub fn is_busy(&self, key: &str) -> bool {
        self.busy
            .lock()
            .map(|b| b.contains(key))
            .unwrap_or(false)
    }

    pub fn clear_busy(&self, key: &str) {
        if let Ok(mut b) = self.busy.lock() {
            b.remove(key);
        }
    }

    fn spawn_once(&self, key: &str, work: impl FnOnce(Sender<LoaderEvent>) + Send + 'static) {
        let Ok(mut b) = self.busy.lock() else {
            return;
        };
        if b.contains(key) {
            return;
        }
        b.insert(key.to_string());
        drop(b);

        let tx = self.tx.clone();
        let wake_raw = self.wake_fd.as_raw_fd();
        let spawned = thread::Builder::new()
            .name(thread_name_for(key))
            .spawn(move || {
                work(tx);
                signal_eventfd(wake_raw);
            });
        if spawned.is_err() {
            // Out of threads: drop the busy mark so the next refresh tick can retry.
            self.clear_busy(key);
        }
    }

    pub fn refresh(&self) {
        let bus = Arc::clone(&self.bus);
        self.spawn_once("state", move |tx| {
            let st = live_shared_bus(&bus).and_then(|c| tray_state_on(&c));
            let _ = tx.send(LoaderEvent::State(st));
        });
        let bus = Arc::clone(&self.bus);
        let busy = Arc::clone(&self.busy);
        self.spawn_once("entries", move |tx| {
            // No bus at all: skip the tick instead of reporting "zero items", which would
            // wipe every live icon from the list until the bus is back. No event reaches the
            // UI then, so release the busy mark here or the next ticks would never retry.
            let Some(c) = live_shared_bus(&bus) else {
                if let Ok(mut b) = busy.lock() {
                    b.remove("entries");
                }
                return;
            };
            let list = registered_items_on(&c);
            let _ = tx.send(LoaderEvent::Entries(list));
        });
    }

    pub fn ask_item(&self, entry: String) {
        let key = entry.clone();
        let bus = Arc::clone(&self.bus);
        self.spawn_once(&key, move |tx| {
            let props = shared_bus(&bus).and_then(|c| sni_props_on(&c, &entry));
            let _ = tx.send(LoaderEvent::Item(entry, props));
        });
    }

    pub fn write(&self, job: WriteJob) {
        let _ = self.writer_tx.send(job);
    }
}

/// Short ASCII thread name for a loader key. Keys can be arbitrary watcher-supplied strings
/// (non-ASCII, NUL bytes): a raw byte slice could split a UTF-8 char and panic, and a NUL would
/// make `thread::Builder::spawn` panic.
pub fn thread_name_for(key: &str) -> String {
    let short: String = key
        .chars()
        .filter(|c| c.is_ascii_graphic())
        .take(10)
        .collect();
    format!("tray-{short}")
}

fn signal_eventfd(fd: RawFd) {
    let one: u64 = 1;
    unsafe {
        let _ = libc::write(fd, (&one as *const u64).cast(), 8);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_taskbar_status_m79_defaults_and_xembed() {
        let omitted = json!({
            "items": ["start", "tasks", "tray", "clock"],
            "available": ["tray", "clock"],
            "tray": {
                "cfg_order": ["a"],
                "cfg_shown": ["a"],
                "shown": ["a"],
                "hidden": []
            }
        });
        let st = parse_taskbar_status_json(&omitted).unwrap();
        assert!(!st.hide_new, "M-79: omitted new_icons defaults to bar");

        let overflow = json!({
            "items": ["start", "tasks", "tray", "volume", "clock"],
            "available": ["tray", "volume", "clock"],
            "tray": {
                "cfg_order": ["watch-stand-in"],
                "cfg_shown": ["watch-stand-in"],
                "new_icons": "overflow",
                "shown": ["watch-stand-in", "old-icon"],
                "hidden": [],
                "xembed": {
                    "host": true,
                    "icons": [
                        {"id": "watch-stand-in", "title": "Watch"},
                        {"id": "old-icon", "title": "Old icon"}
                    ]
                }
            }
        });
        let st2 = parse_taskbar_status_json(&overflow).unwrap();
        assert!(st2.hide_new);
        assert_eq!(st2.running, vec!["watch-stand-in", "old-icon"]);
        assert_eq!(st2.xembed.get("old-icon").map(String::as_str), Some("Old icon"));
        assert_eq!(st2.extra, vec!["bar:volume", "bar:clock"]);

        let mut cfg = TrayConfig::default();
        cfg.apps.insert(
            "watch-stand-in".into(),
            AppRecord {
                title: Some("watch-stand-in".into()),
                exe: Some("/bin/true".into()),
                first_seen: 1,
                last_seen: 1,
                ..Default::default()
            },
        );
        let (apps, sysi) = collect(Some(&st2), &HashMap::new(), &cfg);
        let r = apps.iter().find(|a| a.id == "watch-stand-in").unwrap();
        assert!(r.running);
        let o = apps.iter().find(|a| a.id == "old-icon").unwrap();
        assert!(o.running);
        assert_eq!(o.title, "Old icon");
        assert_eq!(o.sub, "old-style tray icon");
        assert_eq!(sysi.len(), TASKBAR_SYSTEM_ICONS.len());
    }

    #[test]
    fn test_choice_and_write_builders() {
        let bar = json!({
            "items": ["start", "tasks", "tray", "volume", "clock", "peek"],
            "available": ["tasks", "tray", "network", "volume", "clock"],
            "tray": {
                "cfg_order": ["alpha", "beta"],
                "cfg_shown": ["alpha"],
                "new_icons": "overflow",
                "shown": ["alpha"],
                "hidden": ["beta"]
            }
        });
        let st = parse_taskbar_status_json(&bar).unwrap();
        assert_eq!(choice_of(Some(&st), "alpha", false), Choice::Show);
        assert_eq!(choice_of(Some(&st), "beta", false), Choice::Notify);
        assert_eq!(choice_of(Some(&st), "bar:volume", true), Choice::Show);
        assert_eq!(choice_of(Some(&st), "bar:network", true), Choice::Off);

        // Move alpha to overflow
        let req = set_choice(&st, "alpha", Choice::Notify, false);
        let payload = build_taskbar_tray_set(&st, &req).unwrap();
        assert_eq!(payload["shown"], json!([]));
        assert_eq!(payload["order"], json!(["alpha", "beta"]));

        // Turn network on -> inserted before volume
        let sys_req = set_choice(&st, "bar:network", Choice::Show, true);
        let items = build_taskbar_items_set(&st, sys_req.extra.as_ref().unwrap()).unwrap();
        assert_eq!(
            items,
            vec!["start", "tasks", "tray", "network", "volume", "clock", "peek"]
        );
    }

    #[test]
    fn test_best_sni_pixmap_and_split_entry() {
        assert_eq!(split_entry(":1.42/org/ayatana/item"), (":1.42", "/org/ayatana/item".into()));
        assert_eq!(split_entry(":1.42"), (":1.42", "/StatusNotifierItem".into()));

        // Prefer 64 over 32 and 128
        let p32 = (32, 32, vec![255u8; 32 * 32 * 4]);
        let p64 = (64, 64, [255u8, 10, 20, 30].repeat(64 * 64));
        let p128 = (128, 128, vec![255u8; 128 * 128 * 4]);
        let best = best_sni_pixmap(&[p32, p128, p64], 64).unwrap();
        assert_eq!((best.w, best.h), (64, 64));
        // ARGB -> RGBA
        assert_eq!(&best.rgba[0..4], &[10, 20, 30, 255]);
    }

    fn scratch_dir(tag: &str) -> PathBuf {
        let d = env::temp_dir().join(format!("nfua-tray-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn test_chaos_config_corrupt_truncated_empty_wrong_types() {
        let d = scratch_dir("cfg");
        let p = d.join("config.json");
        // Missing file
        assert!(load_config_from(&p).apps.is_empty());
        for body in [
            "",
            "{",
            "{\"apps\": {\"a\": {\"first_seen\": 1",
            "null",
            "[]",
            "{\"apps\": 5}",
            "{\"apps\": {\"a\": {\"first_seen\": -3}}}",
            "{\"apps\": {\"a\": {\"title\": 7}}}",
        ] {
            fs::write(&p, body).unwrap();
            assert!(load_config_from(&p).apps.is_empty(), "body {body:?}");
        }
        // Invalid UTF-8 bytes
        fs::write(&p, [0xff, 0xfe, b'{', 0x80]).unwrap();
        assert!(load_config_from(&p).apps.is_empty());
        // Unknown keys are ignored, known ones survive
        fs::write(&p, "{\"apps\": {\"x\": {\"title\": \"X\", \"bogus\": [1]}}, \"more\": 1}").unwrap();
        assert_eq!(load_config_from(&p).apps["x"].title.as_deref(), Some("X"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_save_config_creates_dirs_round_trips_and_cleans_tmp_on_failure() {
        let d = scratch_dir("save");
        let p = d.join("deep").join("nested").join("config.json");
        let mut cfg = TrayConfig::default();
        cfg.apps.insert(
            "\u{0456}d-\u{0457}".into(),
            AppRecord {
                title: Some("\u{0422}\u{0435}\u{0441}\u{0442} \"q\"".into()),
                ..Default::default()
            },
        );
        save_config_to(&p, &cfg).unwrap();
        let back = load_config_from(&p);
        assert_eq!(back.apps.len(), 1);
        // Target path is a directory -> rename fails -> no tmp file may be left behind
        let blocked = d.join("blocked.json");
        fs::create_dir_all(&blocked).unwrap();
        assert!(save_config_to(&blocked, &cfg).is_err());
        let leftovers: Vec<_> = fs::read_dir(&d)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "tmp file left: {leftovers:?}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_chaos_taskbar_status_malformed_json() {
        assert!(parse_taskbar_status_json(&json!(null)).is_err());
        assert!(parse_taskbar_status_json(&json!({"tray": 3})).is_err());
        assert!(parse_taskbar_status_json(&json!({"tray": {}})).is_err());
        // Wrong element types are skipped, never panic
        let st = parse_taskbar_status_json(&json!({
            "items": [1, null, "clock", {"x": 1}],
            "available": "nope",
            "tray": {
                "cfg_order": [1, "a", null],
                "cfg_shown": "a",
                "shown": {"a": 1},
                "hidden": [true],
                "new_icons": 5,
                "xembed": {"icons": [{"title": "no id"}, {"id": 3}, {"id": "ok"}]}
            }
        }))
        .unwrap();
        assert_eq!(st.known, vec!["a"]);
        assert!(st.shown.is_empty());
        assert_eq!(st.hidden, vec!["a"]);
        assert!(!st.hide_new);
        assert_eq!(st.extra, vec!["bar:clock"]);
        assert_eq!(st.xembed.get("ok").map(String::as_str), Some("ok"));
        assert_eq!(st.available.len(), TASKBAR_ORDER.len());
        // collect() on this half-broken state with an empty config stays well-formed
        let (apps, sysi) = collect(Some(&st), &HashMap::new(), &TrayConfig::default());
        assert!(apps.iter().any(|a| a.id == "a"));
        assert_eq!(sysi.len(), TASKBAR_SYSTEM_ICONS.len());
        let (apps0, sysi0) = collect(None, &HashMap::new(), &TrayConfig::default());
        assert!(apps0.is_empty());
        assert!(sysi0.iter().all(|s| s.choice == Choice::Auto));
    }

    #[test]
    fn test_hostile_sni_pixmaps_rejected() {
        // Negative / zero / oversized / truncated buffers -> None, never panic or huge allocs
        assert!(best_sni_pixmap(&[], 64).is_none());
        assert!(best_sni_pixmap(&[(-1, 4, vec![0; 64])], 64).is_none());
        assert!(best_sni_pixmap(&[(0, 0, vec![])], 64).is_none());
        assert!(best_sni_pixmap(&[(4, 4, vec![0; 10])], 64).is_none());
        assert!(best_sni_pixmap(&[(i32::MAX, i32::MAX, vec![0; 16])], 64).is_none());
        assert!(best_sni_pixmap(&[(MAX_SNI_PIXMAP_SIDE + 1, 1, vec![0; 8 * 1024])], 64).is_none());
        // Extreme `want` must not overflow the score
        let ok = best_sni_pixmap(&[(2, 2, vec![255; 16])], i32::MIN).unwrap();
        assert_eq!((ok.w, ok.h), (2, 2));
        // Longer-than-needed buffer is trimmed to w*h*4
        let ok2 = best_sni_pixmap(&[(1, 1, vec![9; 40])], 1).unwrap();
        assert_eq!(ok2.rgba.len(), 4);
    }

    #[test]
    fn test_thread_name_never_panics_on_hostile_keys() {
        assert_eq!(thread_name_for("state"), "tray-state");
        assert_eq!(thread_name_for(":1.42/StatusNotifierItem"), "tray-:1.42/Stat");
        // Multi-byte char straddling the old 10-byte cut + interior NUL
        let hostile = "\u{0491}\u{0491}\u{0491}\u{0491}\u{0491}x\0y\u{1F600}";
        let n = thread_name_for(hostile);
        assert!(n.is_ascii() && !n.contains('\0'));
        assert!(thread::Builder::new().name(n).spawn(|| ()).unwrap().join().is_ok());
        assert_eq!(thread_name_for(""), "tray-");
    }

    #[test]
    fn test_next_plugin_id_overflow_safe() {
        let mut m = HashMap::new();
        assert_eq!(next_plugin_id(&m), Some(1));
        m.insert(-5, "x".into());
        assert_eq!(next_plugin_id(&m), Some(1));
        m.insert(41, "systray".into());
        assert_eq!(next_plugin_id(&m), Some(42));
        m.insert(i32::MAX, "corrupt".into());
        assert_eq!(next_plugin_id(&m), None);
    }

    #[test]
    fn test_chaos_systemd_unescape_cgroup_and_desktop_parsing() {
        // Truncated / invalid escapes are kept literally
        assert_eq!(unescape_systemd("a\\x"), "a\\x");
        assert_eq!(unescape_systemd("a\\x2"), "a\\x2");
        assert_eq!(unescape_systemd("a\\xzz"), "a\\xzz");
        assert_eq!(unescape_systemd("\\xff"), "\u{FFFD}");
        assert_eq!(parse_cgroup_app_id(""), None);
        assert_eq!(parse_cgroup_app_id("garbage\n0::/\n0::/app-.service"), None);
        assert_eq!(parse_cgroup_app_id("0::/app-x-.scope"), None);
        assert!(!safe_id(""));
        assert!(!safe_id(".hidden"));
        assert!(!safe_id("\u{0491}"));
        assert!(!safe_id(&"a".repeat(201)));
        assert!(find_desktop("../../etc/passwd").is_none());
        assert!(desktop_icon_for("a/b").is_none());

        let d = scratch_dir("desk");
        let p = d.join("x.desktop");
        fs::write(&p, b"[Desktop Entry]\nName=Ok\nExec=\xff\xfe\n").unwrap();
        assert!(read_desktop(&p).is_empty(), "invalid UTF-8 file reads as empty");
        fs::write(
            &p,
            "junk=1\n[Desktop Entry]\nName = A\nName=B\nIcon=\nnoequals\n[Desktop Action x]\nName=C\n",
        )
        .unwrap();
        let de = read_desktop(&p);
        assert_eq!(de.get("Name").map(String::as_str), Some("A"));
        assert_eq!(de.get("Icon").map(String::as_str), Some(""));
        assert!(!de.contains_key("junk"));
        assert!(read_desktop(&d.join("missing.desktop")).is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn test_set_choice_and_optimistic_apply_edge_cases() {
        let st = parse_taskbar_status_json(&json!({
            "items": [], "tray": {"cfg_order": [], "cfg_shown": []}
        }))
        .unwrap();
        // Unknown id -> Auto is a no-op request
        assert!(set_choice(&st, "nobody", Choice::Auto, false).is_empty());
        assert!(set_choice(&st, "bar:volume", Choice::Off, true).is_empty());
        let req = set_choice(&st, "new", Choice::Show, false);
        let mut st2 = st.clone();
        apply_optimistic(&mut st2, &req);
        assert_eq!(st2.shown, vec!["new"]);
        // Empty items list -> system icon inserted at position 0, no panic
        let items = build_taskbar_items_set(&st, &["bar:clock".into()]).unwrap();
        assert_eq!(items, vec!["clock"]);
        assert!(build_taskbar_tray_set(&st, &TrayWriteReq::default()).is_none());
    }

    #[test]
    fn test_cgroup_parsing_and_safe_id() {
        assert_eq!(
            parse_cgroup_app_id("0::/user.slice/app-org.foo\\x2dbar@123.service\n").as_deref(),
            Some("org.foo-bar")
        );
        assert_eq!(
            parse_cgroup_app_id("0::/user.slice/app-firefox-abcdef12.scope\n").as_deref(),
            Some("firefox")
        );
        assert!(safe_id("nfua-eventviewer"));
        assert!(!safe_id("../etc/passwd"));
        assert!(!safe_id("has space"));
    }
}
