//! Fast native library discovery (< 20 ms cold scan!) for Steam (VDF/ACF/appinfo/shortcuts),
//! local Games folder (`~/Games`), `.desktop` menu entries, `games.json`, the Epic Games
//! Launcher, and Heroic / Lutris (native and Flatpak).
//! Also provides launch-option composition, R23 pending Steam setup detection & byte-preserving
//! `localconfig.vdf` apply/undo, and `links` snapshot probing (`nfua-gamemode`, `nfua-presets`,
//! `nfua-overlay`).

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use nfua_common_rs::config;
use serde_json::{json, Value};

use crate::store::{
    self, GameProfile, Settings, SteamOptionRecord, APP,
};
use crate::vdf::{self, AppInfoEntry, VdfNode};

const ACCOUNT_BASE: i64 = 76_561_197_960_265_728;

const STEAM_TOOL_IDS: &[&str] = &[
    "228980", "1070560", "1391110", "1628350", "4183110", "1493710", "4628710", "3086180",
    "1826330", "1580130", "1887720", "2180100", "2348590", "2805730", "961940", "1054830",
    "1113280", "1245040", "1420170", "858280", "930400", "996510", "250820", "1161040",
];

const STEAM_ROOTS: &[&str] = &[
    ".steam/steam",
    ".steam/root",
    ".steam/debian-installation",
    ".local/share/Steam",
    ".var/app/com.valvesoftware.Steam/.local/share/Steam",
];

#[derive(Debug, Clone, Default)]
pub struct Covers {
    pub portrait: Option<PathBuf>,
    pub header: Option<PathBuf>,
    pub hero: Option<PathBuf>,
    pub logo: Option<PathBuf>,
    pub icon: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct Game {
    pub id: String,
    pub source: String, // "steam" | "shortcut" | "local" | "epic" | "heroic" | "lutris"
    pub appid: String,
    pub name: String,
    pub sort_name: String,
    pub folder: String,
    pub library: String,
    pub library_label: String,
    pub available: bool,
    pub installed: bool,
    pub installing: bool,
    pub progress: Option<f32>,
    pub updating: bool,
    pub size: u64,
    pub updated: i64,
    pub playtime: u32,
    pub playtime_2wks: u32,
    pub last_played: i64,
    pub launch_options: String,
    pub tool: String,
    pub tool_why: String,
    pub tool_internal: String,
    pub tool_last: String,
    pub tool_last_version: String,
    pub compat: String,
    pub prefix: String,
    pub covers: Covers,
    pub launch: Vec<String>,
    pub sandboxed: bool,
    pub fixes: Vec<String>,
    pub launcher: String,
    pub desktop: String,
    pub exe: String,
    pub own: bool,
    pub favourite: bool,
    pub hidden: bool,
    pub running: bool,
    pub needs_setup: bool,
    pub arch: Option<String>,
}

impl Game {
    #[cfg(test)]
    pub fn for_tests(source: &str, launch: Vec<String>) -> Self {
        let mut g = launcher_game(format!("{source}:test"), source, "", "Test Game", String::new());
        g.launch = launch;
        g
    }

    pub fn is_installed(&self) -> bool {
        self.installed || self.installing
    }

    pub fn source_badge(&self) -> &'static str {
        match self.source.as_str() {
            "steam" | "shortcut" => "STEAM",
            "epic" => "EPIC",
            "heroic" => "HEROIC",
            "lutris" => "LUTRIS",
            "local" => "OTHER",
            _ => "",
        }
    }

    pub fn source_list_label(&self) -> &'static str {
        match self.source.as_str() {
            "steam" => "Steam",
            "shortcut" => "Steam (added)",
            "epic" => "Epic Games",
            "heroic" => "Heroic",
            "lutris" => "Lutris",
            _ => {
                if self.own {
                    "Added here"
                } else if self.id.starts_with("desktop:") {
                    "Menu entry"
                } else {
                    "Games folder"
                }
            }
        }
    }

    pub fn state_list_label(&self) -> &'static str {
        if self.running {
            "Running"
        } else if self.installing {
            "Installing"
        } else if !self.installed {
            "Not installed"
        } else if !self.available {
            "Drive not connected"
        } else {
            "Installed"
        }
    }

    pub fn last_played_subtitle(&self, now: i64) -> String {
        if self.running {
            return "Playing now".into();
        }
        if self.installing {
            return match self.progress {
                Some(p) => format!("Installing {} %", (p * 100.0) as i32),
                None => "Installing".into(),
            };
        }
        if !self.installed {
            return "Not installed".into();
        }
        if self.needs_setup {
            return "Needs setting up".into();
        }
        if self.last_played <= 0 {
            return "Never played".into();
        }
        let days = (now - self.last_played) / 86400;
        if days <= 0 {
            "Played today".into()
        } else if days == 1 {
            "Played yesterday".into()
        } else if days < 14 {
            format!("Played {days} days ago")
        } else {
            format!("Played {}", store::fmt_date(self.last_played))
        }
    }

    pub fn to_json(&self) -> Value {
        let mut cov = serde_json::Map::new();
        if let Some(ref p) = self.covers.portrait {
            cov.insert("portrait".into(), json!(p.to_string_lossy()));
        }
        if let Some(ref p) = self.covers.header {
            cov.insert("header".into(), json!(p.to_string_lossy()));
        }
        if let Some(ref p) = self.covers.hero {
            cov.insert("hero".into(), json!(p.to_string_lossy()));
        }
        if let Some(ref p) = self.covers.logo {
            cov.insert("logo".into(), json!(p.to_string_lossy()));
        }
        if let Some(ref p) = self.covers.icon {
            cov.insert("icon".into(), json!(p.to_string_lossy()));
        }
        json!({
            "id": self.id,
            "source": self.source,
            "appid": self.appid,
            "name": self.name,
            "sort_name": self.sort_name,
            "folder": self.folder,
            "library": self.library,
            "library_label": self.library_label,
            "available": self.available,
            "installed": self.installed,
            "installing": self.installing,
            "progress": self.progress,
            "updating": self.updating,
            "size": self.size,
            "updated": self.updated,
            "playtime": self.playtime,
            "playtime_2wks": self.playtime_2wks,
            "last_played": self.last_played,
            "launch_options": self.launch_options,
            "tool": self.tool,
            "tool_why": self.tool_why,
            "tool_internal": self.tool_internal,
            "tool_last": self.tool_last,
            "tool_last_version": self.tool_last_version,
            "compat": self.compat,
            "prefix": self.prefix,
            "covers": Value::Object(cov),
            "launch": self.launch,
            "sandboxed": self.sandboxed,
            "fixes": self.fixes,
            "launcher": self.launcher,
            "desktop": self.desktop,
            "exe": self.exe,
            "favourite": self.favourite,
            "hidden": self.hidden,
            "running": self.running,
            "needs_setup": self.needs_setup,
            "arch": self.arch,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct SteamLibraryFolder {
    pub path: PathBuf,
    pub label: String,
    pub available: bool,
    pub apps: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SteamInfo {
    pub root: Option<PathBuf>,
    pub running: bool,
    pub libraries: Vec<SteamLibraryFolder>,
    pub tools: Vec<String>,
    /// The `steam` program is installed (package / PATH), even without a per-user library.
    pub program_installed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct LibraryCounts {
    pub all: usize,
    pub steam: usize,
    pub local: usize,
    pub favourites: usize,
    pub hidden: usize,
    pub running: usize,
    pub not_installed: usize,
}

#[derive(Debug, Clone, Default)]
pub struct LibraryScan {
    pub games: Vec<Game>,
    pub steam: SteamInfo,
    pub counts: LibraryCounts,
    pub games_dir: PathBuf,
    pub scan_ms: u64,
}

impl LibraryScan {
    pub fn find(&self, query: &str) -> Option<&Game> {
        if let Some(g) = self.games.iter().find(|g| g.id == query) {
            return Some(g);
        }
        let qlow = query.to_lowercase();
        self.games
            .iter()
            .find(|g| g.appid == query || g.name == query || g.name.to_lowercase() == qlow)
    }

    pub fn to_json(&self, show: &str) -> Value {
        let games: Vec<Value> = self
            .games
            .iter()
            .filter(|g| show == "all" || (show == "installed") == g.is_installed())
            .map(Game::to_json)
            .collect();
        let libs: Vec<Value> = self
            .steam
            .libraries
            .iter()
            .map(|l| json!({"path": l.path.to_string_lossy(), "label": l.label, "available": l.available}))
            .collect();
        json!({
            "games": games,
            "steam": {
                "root": self.steam.root.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                "running": self.steam.running,
                "libraries": libs,
                "tools": self.steam.tools,
            },
            "counts": {
                "all": self.counts.all,
                "steam": self.counts.steam,
                "local": self.counts.local,
                "favourites": self.counts.favourites,
                "hidden": self.counts.hidden,
                "running": self.counts.running,
                "not_installed": self.counts.not_installed,
            },
            "games_dir": self.games_dir.to_string_lossy(),
            "scan_ms": self.scan_ms,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct PresetItem {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default)]
pub struct LinksSnapshot {
    pub has_gamemode: bool,
    pub has_presets: bool,
    pub has_overlay: bool,
    pub gamemode_on: bool,
    pub cpu_mode: Option<String>,
    pub hud: Option<String>,
    pub presets: Vec<PresetItem>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn home_dir() -> PathBuf {
    env::var_os("NFUA_GAMES_HOME")
        .or_else(|| env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn games_dir() -> PathBuf {
    env::var_os("NFUA_GAMES_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join("Games"))
}

fn desktop_dirs() -> Vec<PathBuf> {
    if let Some(given) = env::var_os("NFUA_GAMES_DESKTOP_DIRS") {
        return env::split_paths(&given)
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
    }
    let home = home_dir();
    let data = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    vec![data.join("applications"), home.join("Desktop")]
}

pub fn sort_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|&c| !matches!(c, '®' | '™' | '©' | '℠'))
        .collect::<String>()
        .trim()
        .to_lowercase();
    for pref in ["the ", "a ", "an "] {
        if let Some(rest) = cleaned.strip_prefix(pref) {
            return rest.to_string();
        }
    }
    cleaned
}

fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let s = out.trim_matches('-').to_string();
    if s.is_empty() {
        "game".into()
    } else {
        s
    }
}

fn is_steam_tool(appid: &str, name: &str) -> bool {
    if STEAM_TOOL_IDS.contains(&appid) {
        return true;
    }
    let low = name.to_ascii_lowercase();
    low.starts_with("proton ")
        || low == "proton"
        || low.starts_with("proton-")
        || low.starts_with("steam linux runtime")
        || low.starts_with("steamworks common")
        || low.starts_with("steamvr")
        || low.starts_with("steam audio")
}

pub fn find_steam_root() -> Option<PathBuf> {
    if let Some(given) = env::var_os("NFUA_GAMES_STEAM_ROOT") {
        for p in env::split_paths(&given) {
            if p.is_dir() {
                return Some(fs::canonicalize(&p).unwrap_or(p));
            }
        }
        return None;
    }
    let home = home_dir();
    for rel in STEAM_ROOTS {
        let d = home.join(rel);
        if d.join("steamapps/libraryfolders.vdf").is_file() || d.join("steamapps").is_dir() {
            return Some(fs::canonicalize(&d).unwrap_or(d));
        }
    }
    None
}

fn steam_libraries(sroot: &Path) -> Vec<SteamLibraryFolder> {
    let data = vdf::load_vdf(&sroot.join("steamapps/libraryfolders.vdf"));
    let mut out = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    if let Some(lf) = data.get_path(&["libraryfolders"]).and_then(VdfNode::as_map) {
        let mut entries: Vec<(&str, &VdfNode)> = lf
            .iter()
            .filter(|(_, v)| v.as_map().is_some())
            .map(|(k, v)| (k.as_str(), v))
            .collect();
        entries.sort_by_key(|(k, _)| {
            (
                !k.chars().all(|c| c.is_ascii_digit()),
                k.parse::<u64>().unwrap_or(0),
            )
        });
        for (_, e) in entries {
            let Some(p_str) = e.get_str("path") else {
                continue;
            };
            let p = PathBuf::from(p_str);
            let rp = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
            if !seen.insert(rp) {
                continue;
            }
            let label = e.get_str("label").unwrap_or("").to_string();
            let available = p.join("steamapps").is_dir();
            let mut apps: Vec<String> = e
                .get_path(&["apps"])
                .and_then(VdfNode::as_map)
                .map(|m| m.iter().map(|(k, _)| k.clone()).collect())
                .unwrap_or_default();
            apps.sort_by_key(|a| a.parse::<u64>().unwrap_or(0));
            out.push(SteamLibraryFolder {
                path: p,
                label,
                available,
                apps,
            });
        }
    }
    let rs = fs::canonicalize(sroot).unwrap_or_else(|_| sroot.to_path_buf());
    if !seen.contains(&rs) {
        out.insert(
            0,
            SteamLibraryFolder {
                path: sroot.to_path_buf(),
                label: String::new(),
                available: true,
                apps: Vec::new(),
            },
        );
    }
    out
}

fn current_steam_user(sroot: &Path) -> Option<PathBuf> {
    let ud = sroot.join("userdata");
    let login = vdf::load_vdf(&sroot.join("config/loginusers.vdf"));
    let mut best: Option<((bool, i64), PathBuf)> = None;
    if let Some(users) = login.get_path(&["users"]).and_then(VdfNode::as_map) {
        for (sid, info) in users {
            let Ok(sid_num) = sid.parse::<i64>() else {
                continue;
            };
            let acc = (sid_num - ACCOUNT_BASE).to_string();
            let acc_dir = ud.join(&acc);
            if !acc_dir.is_dir() {
                continue;
            }
            let most_recent = info.get_str("MostRecent") == Some("1");
            let ts = info.get_i64("Timestamp").unwrap_or(0);
            let rank = (most_recent, ts);
            if best.as_ref().is_none_or(|(b, _)| rank > *b) {
                best = Some((rank, acc_dir));
            }
        }
    }
    if let Some((_, dir)) = best {
        return Some(dir);
    }
    let rd = fs::read_dir(&ud).ok()?;
    let mut best_mtime = None;
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if name == "0" || !name.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let lc = ent.path().join("config/localconfig.vdf");
        if let Ok(meta) = fs::metadata(&lc) {
            if let Ok(mt) = meta.modified() {
                if best_mtime.as_ref().is_none_or(|(bm, _)| mt > *bm) {
                    best_mtime = Some((mt, ent.path()));
                }
            }
        }
    }
    best_mtime.map(|(_, d)| d)
}

#[derive(Debug, Clone, Default)]
struct UserAppMeta {
    playtime: u32,
    playtime_2wks: u32,
    last_played: i64,
    launch_options: String,
}

fn read_user_apps(userdir: Option<&Path>) -> HashMap<String, UserAppMeta> {
    let Some(ud) = userdir else {
        return HashMap::new();
    };
    let data = vdf::load_vdf(&ud.join("config/localconfig.vdf"));
    let mut out = HashMap::new();
    if let Some(apps) = data
        .get_path(&["UserLocalConfigStore", "Software", "Valve", "Steam", "apps"])
        .and_then(VdfNode::as_map)
    {
        for (aid, a) in apps {
            if a.as_map().is_none() {
                continue;
            }
            out.insert(
                aid.clone(),
                UserAppMeta {
                    playtime: a.get_i64("Playtime").unwrap_or(0).max(0) as u32,
                    playtime_2wks: a.get_i64("Playtime2wks").unwrap_or(0).max(0) as u32,
                    last_played: a.get_i64("LastPlayed").unwrap_or(0).max(0),
                    launch_options: a.get_str("LaunchOptions").unwrap_or("").to_string(),
                },
            );
        }
    }
    out
}

fn read_compat_mapping(sroot: &Path) -> HashMap<String, String> {
    let data = vdf::load_vdf(&sroot.join("config/config.vdf"));
    let mut out = HashMap::new();
    if let Some(m) = data
        .get_path(&["InstallConfigStore", "Software", "Valve", "Steam", "CompatToolMapping"])
        .and_then(VdfNode::as_map)
    {
        for (aid, e) in m {
            if let Some(name) = e.get_str("name") {
                if !name.is_empty() {
                    out.insert(aid.clone(), name.to_string());
                }
            }
        }
    }
    out
}

fn steam_tool_id(folder_name: &str) -> String {
    let low = folder_name.to_ascii_lowercase();
    if low.contains("experimental") {
        return "proton_experimental".into();
    }
    if let Some(rest) = low.strip_prefix("proton ") {
        let mut parts = rest.split('.');
        if let Some(maj_s) = parts.next() {
            let maj_digits: String = maj_s.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(maj) = maj_digits.parse::<u32>() {
                let min = parts
                    .next()
                    .and_then(|s| s.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<u32>().ok())
                    .unwrap_or(0);
                if maj >= 7 || min == 0 {
                    return format!("proton_{maj}");
                }
                return format!("proton_{maj}{min}");
            }
        }
    }
    low.replace(' ', "_")
}

#[derive(Debug, Clone)]
struct CompatToolInfo {
    name: String,
    _path: PathBuf,
}

fn read_compat_tools(sroot: &Path, libs: &[SteamLibraryFolder]) -> HashMap<String, CompatToolInfo> {
    let mut out = HashMap::new();
    let custom_dir = sroot.join("compatibilitytools.d");
    if let Ok(rd) = fs::read_dir(&custom_dir) {
        let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for dir in dirs {
            let vdf_path = dir.join("compatibilitytool.vdf");
            if !vdf_path.is_file() {
                continue;
            }
            let data = vdf::load_vdf(&vdf_path);
            if let Some(ct) = data
                .get_path(&["compatibilitytools", "compat_tools"])
                .and_then(VdfNode::as_map)
            {
                for (internal, e) in ct {
                    let shown = e.get_str("display_name").unwrap_or(internal);
                    let clean = shown.strip_suffix("-x86_64").unwrap_or(shown).to_string();
                    out.insert(
                        internal.clone(),
                        CompatToolInfo {
                            name: clean,
                            _path: dir.clone(),
                        },
                    );
                }
            }
        }
    }
    for lib in libs {
        let common = lib.path.join("steamapps/common");
        if let Ok(rd) = fs::read_dir(&common) {
            let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            dirs.sort();
            for p in dirs {
                let fname = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                if fname.starts_with("Proton") && p.join("proton").is_file() {
                    let internal = steam_tool_id(&fname);
                    out.entry(internal).or_insert_with(|| CompatToolInfo {
                        name: fname,
                        _path: p,
                    });
                }
            }
        }
    }
    out
}

fn last_tool_from_compat(compat_dir: &Path) -> Option<(String, String)> {
    let raw = fs::read_to_string(compat_dir.join("config_info")).ok()?;
    let mut lines = raw.lines();
    let version = lines.next().unwrap_or("").trim().to_string();
    let mut folder = String::new();
    for line in lines {
        for marker in ["/compatibilitytools.d/", "/common/"] {
            if let Some(idx) = line.find(marker) {
                let rest = &line[idx + marker.len()..];
                if let Some((name, tail)) = rest.split_once('/') {
                    if tail.starts_with("files/") || tail.contains("/files/") {
                        folder = name.to_string();
                        break;
                    }
                }
            }
        }
        if !folder.is_empty() {
            break;
        }
    }
    Some((folder, version))
}

fn find_steam_covers(sroot: &Path, appid: &str, userdir: Option<&Path>) -> Covers {
    let mut cov = Covers::default();
    if let Some(ud) = userdir {
        let grid = ud.join("config/grid");
        if grid.is_dir() {
            let exts = ["png", "jpg", "jpeg", "webp"];
            for ext in exts {
                if cov.portrait.is_none() {
                    let p = grid.join(format!("{appid}p.{ext}"));
                    if p.is_file() {
                        cov.portrait = Some(p);
                    }
                }
                if cov.header.is_none() {
                    let p = grid.join(format!("{appid}.{ext}"));
                    if p.is_file() {
                        cov.header = Some(p);
                    }
                }
                if cov.hero.is_none() {
                    let p = grid.join(format!("{appid}_hero.{ext}"));
                    if p.is_file() {
                        cov.hero = Some(p);
                    }
                }
                if cov.logo.is_none() {
                    let p = grid.join(format!("{appid}_logo.{ext}"));
                    if p.is_file() {
                        cov.logo = Some(p);
                    }
                }
            }
        }
    }

    let cache = sroot.join("appcache/librarycache");
    let app_dir = cache.join(appid);
    let mut found: HashMap<String, PathBuf> = HashMap::new();
    let mut direct_icons: Vec<PathBuf> = Vec::new();
    if app_dir.is_dir() {
        if let Ok(rd) = fs::read_dir(&app_dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                let fname = ent.file_name().to_string_lossy().into_owned();
                if p.is_file() {
                    if fname.len() == 44
                        && fname.ends_with(".jpg")
                        && fname[..40].chars().all(|c| c.is_ascii_hexdigit())
                    {
                        direct_icons.push(p.clone());
                    }
                    found.entry(fname).or_insert(p);
                } else if p.is_dir() {
                    if let Ok(sub) = fs::read_dir(&p) {
                        for se in sub.flatten() {
                            let sp = se.path();
                            if sp.is_file() {
                                let sf = se.file_name().to_string_lossy().into_owned();
                                found.entry(sf).or_insert(sp);
                            }
                        }
                    }
                }
            }
        }
    }

    let lookup = |names: &[&str]| -> Option<PathBuf> {
        for &n in names {
            if let Some(p) = found.get(n) {
                return Some(p.clone());
            }
            let flat = cache.join(format!("{appid}_{n}"));
            if flat.is_file() {
                return Some(flat);
            }
        }
        None
    };

    if cov.portrait.is_none() {
        cov.portrait = lookup(&[
            "library_600x900_2x.jpg",
            "library_600x900.jpg",
            "library_capsule_2x.jpg",
            "library_capsule.jpg",
        ]);
    }
    if cov.header.is_none() {
        cov.header = lookup(&["library_header_2x.jpg", "library_header.jpg", "header.jpg"]);
    }
    if cov.hero.is_none() {
        cov.hero = lookup(&["library_hero_2x.jpg", "library_hero.jpg"]);
    }
    if cov.logo.is_none() {
        cov.logo = lookup(&["logo_2x.png", "logo.png"]);
    }
    if cov.icon.is_none() {
        direct_icons.sort();
        if let Some(ic) = direct_icons.into_iter().next() {
            cov.icon = Some(ic);
        } else {
            let flat = cache.join(format!("{appid}_icon.jpg"));
            if flat.is_file() {
                cov.icon = Some(flat);
            }
        }
    }
    cov
}

fn pe_arch(path: &Path) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let mut head = [0u8; 64];
    f.read_exact(&mut head).ok()?;
    if &head[0..2] != b"MZ" {
        return None;
    }
    let off = u32::from_le_bytes([head[0x3c], head[0x3d], head[0x3e], head[0x3f]]) as u64;
    if off > 1024 * 1024 {
        return None;
    }
    use std::io::{Seek, SeekFrom};
    f.seek(SeekFrom::Start(off)).ok()?;
    let mut sig = [0u8; 6];
    f.read_exact(&mut sig).ok()?;
    if &sig[0..4] != b"PE\0\0" {
        return None;
    }
    let machine = u16::from_le_bytes([sig[4], sig[5]]);
    match machine {
        0x014c => Some("32-bit".into()),
        0x8664 | 0xaa64 => Some("64-bit".into()),
        _ => None,
    }
}

pub fn steam_running() -> bool {
    !steam_pids().is_empty()
}

pub fn steam_pids() -> Vec<u32> {
    let want = env::var("NFUA_GAMES_STEAM_COMM").unwrap_or_else(|_| "steam".into());
    let uid = unsafe { libc::getuid() };
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/proc") else {
        return out;
    };
    for ent in rd.flatten() {
        let fname = ent.file_name();
        let Some(s) = fname.to_str() else { continue };
        let Ok(pid) = s.parse::<u32>() else { continue };
        let p = ent.path();
        if let Ok(meta) = fs::metadata(&p) {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != uid {
                continue;
            }
        } else {
            continue;
        }
        if let Ok(comm) = fs::read_to_string(p.join("comm")) {
            if comm.trim() != want {
                continue;
            }
        } else {
            continue;
        }
        if let Ok(stat) = fs::read_to_string(p.join("stat")) {
            if let Some((_, rest)) = stat.rsplit_once(')') {
                let st = rest.split_whitespace().next().unwrap_or("");
                if matches!(st, "Z" | "X") {
                    continue;
                }
            }
        }
        out.push(pid);
    }
    out
}

pub fn running_steam_appids() -> HashSet<String> {
    let uid = unsafe { libc::getuid() };
    let marker = env::var("NFUA_GAMES_APPID_MARKER").unwrap_or_default();
    let mut out = HashSet::new();
    let Ok(rd) = fs::read_dir("/proc") else {
        return out;
    };
    for ent in rd.flatten() {
        let fname = ent.file_name();
        let Some(s) = fname.to_str() else { continue };
        if !s.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let p = ent.path();
        if let Ok(meta) = fs::metadata(&p) {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != uid {
                continue;
            }
        } else {
            continue;
        }
        let Ok(cmd) = fs::read(p.join("cmdline")) else {
            continue;
        };
        let cmd_str = String::from_utf8_lossy(&cmd);
        if !cmd_str.contains("AppId=") {
            continue;
        }
        if !marker.is_empty() && !cmd_str.contains(&marker) {
            continue;
        }
        for part in cmd.split(|&b| b == 0) {
            if let Some(rest) = part.strip_prefix(b"AppId=") {
                if let Ok(v) = std::str::from_utf8(rest) {
                    if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) {
                        out.insert(v.to_string());
                    }
                }
            }
        }
    }
    out
}

fn read_own_running() -> HashSet<String> {
    let raw = config::read(&store::running_path());
    let mut out = HashSet::new();
    for (gid, v) in raw {
        if let Some(pid) = v.get("pid").and_then(Value::as_i64) {
            if pid > 0 && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
                out.insert(gid);
            }
        }
    }
    out
}

fn read_own_playtime() -> HashMap<String, (u32, i64)> {
    let raw = config::read(&store::playtime_path());
    let mut out = HashMap::new();
    for (gid, v) in raw {
        let secs = v.get("seconds").and_then(Value::as_u64).unwrap_or(0) as u32;
        let last = v.get("last").and_then(Value::as_i64).unwrap_or(0);
        out.insert(gid, (secs / 60, last));
    }
    out
}

fn scan_steam(with_running: bool) -> (Vec<Game>, SteamInfo) {
    let Some(sroot) = find_steam_root() else {
        let info = SteamInfo {
            program_installed: steam_program_installed(),
            ..SteamInfo::default()
        };
        return (Vec::new(), info);
    };
    let libs = steam_libraries(&sroot);
    let userdir = current_steam_user(&sroot);
    let uapps = read_user_apps(userdir.as_deref());
    let mapping = read_compat_mapping(&sroot);
    let tools = read_compat_tools(&sroot, &libs);
    let appinfo = vdf::load_appinfo(&sroot.join("appcache/appinfo.vdf"));

    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for lib in &libs {
        if !lib.available {
            for aid in &lib.apps {
                if seen.contains(aid) || STEAM_TOOL_IDS.contains(&aid.as_str()) {
                    continue;
                }
                seen.insert(aid.clone());
                let u = uapps.get(aid).cloned().unwrap_or_default();
                let mut g = make_steam_game(
                    &sroot,
                    userdir.as_deref(),
                    lib,
                    aid,
                    "",
                    "",
                    4,
                    0,
                    0,
                    0,
                    0,
                    0,
                    &u,
                    &mapping,
                    &tools,
                    true,
                );
                if let Some(ai) = appinfo.get(aid) {
                    if g.name.starts_with("Steam game ") && !ai.name.is_empty() {
                        g.name = ai.name.clone();
                        g.sort_name = sort_name(&g.name);
                    }
                }
                out.push(g);
            }
            continue;
        }
        let sa = lib.path.join("steamapps");
        if let Ok(rd) = fs::read_dir(&sa) {
            let mut acfs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.starts_with("appmanifest_") && n.ends_with(".acf"))
                })
                .collect();
            acfs.sort();
            for acf in acfs {
                let node = vdf::load_vdf(&acf);
                let Some(st) = node.get_path(&["AppState"]) else {
                    continue;
                };
                let Some(aid) = st.get_str("appid").filter(|s| !s.is_empty()) else {
                    continue;
                };
                let name = st.get_str("name").unwrap_or("");
                if seen.contains(aid) || is_steam_tool(aid, name) {
                    continue;
                }
                seen.insert(aid.to_string());
                let installdir = st.get_str("installdir").unwrap_or("");
                let flags = st.get_i64("StateFlags").unwrap_or(0);
                let size = st.get_i64("SizeOnDisk").unwrap_or(0).max(0) as u64;
                let updated = st.get_i64("LastUpdated").unwrap_or(0).max(0);
                let last_acf = st.get_i64("LastPlayed").unwrap_or(0).max(0);
                let b_tot = st.get_i64("BytesToDownload").unwrap_or(0).max(0) as u64;
                let b_done = st.get_i64("BytesDownloaded").unwrap_or(0).max(0) as u64;
                let u = uapps.get(aid).cloned().unwrap_or_default();
                let mut g = make_steam_game(
                    &sroot,
                    userdir.as_deref(),
                    lib,
                    aid,
                    name,
                    installdir,
                    flags,
                    size,
                    updated,
                    last_acf,
                    b_tot,
                    b_done,
                    &u,
                    &mapping,
                    &tools,
                    false,
                );
                if let Some(ai) = appinfo.get(aid) {
                    if g.name.starts_with("Steam game ") && !ai.name.is_empty() {
                        g.name = ai.name.clone();
                        g.sort_name = sort_name(&g.name);
                    }
                    if g.installed && g.available && g.tool_why != "native" {
                        g.arch = detect_steam_arch(&g.folder, ai);
                    }
                }
                out.push(g);
            }
        }
    }

    // Non-Steam shortcuts (`shortcuts.vdf`)
    if let Some(ud) = userdir.as_deref() {
        let sc_data = vdf::load_binary_vdf(&ud.join("config/shortcuts.vdf"));
        if let Some(sc) = sc_data.get_path(&["shortcuts"]).and_then(VdfNode::as_map) {
            for (_, e) in sc {
                let name = e
                    .get_str("AppName")
                    .or_else(|| e.get_str("appname"))
                    .unwrap_or("")
                    .to_string();
                let exe = e
                    .get_str("Exe")
                    .unwrap_or("")
                    .trim_matches('"')
                    .to_string();
                if name.is_empty() || exe.is_empty() {
                    continue;
                }
                let aid = e
                    .get_i64("appid")
                    .map(|n| ((n as u64) & 0xffff_ffff).to_string())
                    .unwrap_or_default();
                let start = e
                    .get_str("StartDir")
                    .unwrap_or("")
                    .trim_matches('"')
                    .to_string();
                let mut cov = if !aid.is_empty() {
                    find_steam_covers(&sroot, &aid, Some(ud))
                } else {
                    Covers::default()
                };
                if let Some(icon) = e.get_str("icon") {
                    let p = PathBuf::from(icon.trim_matches('"'));
                    if p.is_file() && cov.icon.is_none() {
                        cov.icon = Some(p);
                    }
                }
                let launch_cmd = if let Ok(aid_u) = aid.parse::<u64>() {
                    let rid = ((aid_u & 0xffff_ffff) << 32) | 0x0200_0000;
                    vec!["steam".into(), format!("steam://rungameid/{rid}")]
                } else {
                    vec![exe.clone()]
                };
                out.push(Game {
                    id: format!(
                        "shortcut:{}",
                        if aid.is_empty() { slug(&name) } else { aid.clone() }
                    ),
                    source: "shortcut".into(),
                    appid: aid,
                    sort_name: sort_name(&name),
                    name,
                    folder: start,
                    library: String::new(),
                    library_label: String::new(),
                    available: Path::new(&exe).exists(),
                    installed: true,
                    installing: false,
                    progress: None,
                    updating: false,
                    size: 0,
                    updated: 0,
                    playtime: 0,
                    playtime_2wks: 0,
                    last_played: e.get_i64("LastPlayTime").unwrap_or(0).max(0),
                    launch_options: e.get_str("LaunchOptions").unwrap_or("").to_string(),
                    tool: String::new(),
                    tool_why: String::new(),
                    tool_internal: String::new(),
                    tool_last: String::new(),
                    tool_last_version: String::new(),
                    compat: String::new(),
                    prefix: String::new(),
                    covers: cov,
                    launch: launch_cmd,
                    sandboxed: false,
                    fixes: Vec::new(),
                    launcher: String::new(),
                    desktop: String::new(),
                    exe,
                    own: false,
                    favourite: false,
                    hidden: false,
                    running: false,
                    needs_setup: false,
                    arch: None,
                });
            }
        }
    }

    // Owned not-installed games from localconfig.vdf + appinfo.vdf
    let mut u_keys: Vec<&String> = uapps.keys().collect();
    u_keys.sort();
    for aid in u_keys {
        if seen.contains(aid) {
            continue;
        }
        let Some(ai) = appinfo.get(aid) else {
            continue;
        };
        if ai.app_type != "game" || ai.name.is_empty() || is_steam_tool(aid, &ai.name) {
            continue;
        }
        seen.insert(aid.clone());
        let u = &uapps[aid];
        let chosen = mapping.get(aid).cloned().unwrap_or_default();
        let tool_lbl = if chosen.is_empty() {
            String::new()
        } else {
            tools.get(&chosen).map(|t| t.name.clone()).unwrap_or_else(|| chosen.clone())
        };
        let mut cov = find_steam_covers(&sroot, aid, userdir.as_deref());
        if cov.portrait.is_none() {
            let cached = store::cache_dir().join("covers").join(format!("{aid}.jpg"));
            if cached.is_file() {
                cov.portrait = Some(cached);
            }
        }
        out.push(Game {
            id: format!("steam:{aid}"),
            source: "steam".into(),
            appid: aid.clone(),
            sort_name: sort_name(&ai.name),
            name: ai.name.clone(),
            folder: String::new(),
            library: String::new(),
            library_label: String::new(),
            available: false,
            installed: false,
            installing: false,
            progress: None,
            updating: false,
            size: 0,
            updated: 0,
            playtime: u.playtime,
            playtime_2wks: u.playtime_2wks,
            last_played: u.last_played,
            launch_options: u.launch_options.clone(),
            tool: tool_lbl,
            tool_why: if chosen.is_empty() { String::new() } else { "chosen for this game".into() },
            tool_internal: chosen,
            tool_last: String::new(),
            tool_last_version: String::new(),
            compat: String::new(),
            prefix: String::new(),
            covers: cov,
            launch: vec!["steam".into(), format!("steam://rungameid/{aid}")],
            sandboxed: false,
            fixes: Vec::new(),
            launcher: String::new(),
            desktop: String::new(),
            exe: String::new(),
            own: false,
            favourite: false,
            hidden: false,
            running: false,
            needs_setup: false,
            arch: None,
        });
    }

    let mut tool_names: Vec<String> = tools.values().map(|t| t.name.clone()).collect();
    tool_names.sort();
    tool_names.dedup();
    let info = SteamInfo {
        root: Some(sroot),
        running: with_running && steam_running(),
        libraries: libs,
        tools: tool_names,
        program_installed: true,
    };
    (out, info)
}

#[allow(clippy::too_many_arguments)]
fn make_steam_game(
    sroot: &Path,
    userdir: Option<&Path>,
    lib: &SteamLibraryFolder,
    aid: &str,
    raw_name: &str,
    installdir: &str,
    flags: i64,
    size: u64,
    updated: i64,
    last_acf: i64,
    b_tot: u64,
    b_done: u64,
    u: &UserAppMeta,
    mapping: &HashMap<String, String>,
    tools: &HashMap<String, CompatToolInfo>,
    offline: bool,
) -> Game {
    let compat_p = lib.path.join("steamapps/compatdata").join(aid);
    let pfx_p = compat_p.join("pfx");
    let has_pfx = pfx_p.is_dir();
    let chosen = mapping.get(aid).cloned();
    let last = if has_pfx {
        last_tool_from_compat(&compat_p)
    } else {
        None
    };
    let tool_label = |internal: &str| -> String {
        tools
            .get(internal)
            .map(|t| t.name.clone())
            .unwrap_or_else(|| internal.to_string())
    };
    let (tool, tool_why) = if let Some(ref ch) = chosen {
        (tool_label(ch), "chosen for this game".to_string())
    } else if has_pfx {
        if let Some(def) = mapping.get("0") {
            (tool_label(def), "Steam's default for other titles".to_string())
        } else {
            ("Proton".to_string(), "Steam's default".to_string())
        }
    } else if compat_p.is_dir() {
        (String::new(), "native".to_string())
    } else {
        (String::new(), "not started yet".to_string())
    };
    let name = if raw_name.is_empty() {
        format!("Steam game {aid}")
    } else {
        raw_name.to_string()
    };
    let install_path = if installdir.is_empty() {
        String::new()
    } else {
        lib.path
            .join("steamapps/common")
            .join(installdir)
            .to_string_lossy()
            .into_owned()
    };
    let available = !offline && !install_path.is_empty() && Path::new(&install_path).is_dir();
    let installed = (flags & 4) == 4 || offline;
    let installing = !offline && (flags & 4) != 4 && b_tot > 0;
    let progress = if installing && b_tot > 0 {
        Some((b_done as f32 / b_tot as f32).min(1.0))
    } else {
        None
    };
    let updating = !offline && (flags & (2 | 1024 | 1_048_576)) != 0;
    let (tool_last, tool_last_version) = last.unwrap_or_default();
    let tool_internal = chosen
        .or_else(|| if has_pfx { mapping.get("0").cloned() } else { None })
        .unwrap_or_default();

    Game {
        id: format!("steam:{aid}"),
        source: "steam".into(),
        appid: aid.to_string(),
        sort_name: sort_name(&name),
        name,
        folder: install_path,
        library: lib.path.to_string_lossy().into_owned(),
        library_label: lib.label.clone(),
        available,
        installed,
        installing,
        progress,
        updating,
        size,
        updated,
        playtime: u.playtime,
        playtime_2wks: u.playtime_2wks,
        last_played: if u.last_played > 0 { u.last_played } else { last_acf },
        launch_options: u.launch_options.clone(),
        tool,
        tool_why,
        tool_internal,
        tool_last,
        tool_last_version,
        compat: if compat_p.is_dir() {
            compat_p.to_string_lossy().into_owned()
        } else {
            String::new()
        },
        prefix: if has_pfx {
            pfx_p.to_string_lossy().into_owned()
        } else {
            String::new()
        },
        covers: find_steam_covers(sroot, aid, userdir),
        launch: vec!["steam".into(), format!("steam://rungameid/{aid}")],
        sandboxed: false,
        fixes: Vec::new(),
        launcher: String::new(),
        desktop: String::new(),
        exe: String::new(),
        own: false,
        favourite: false,
        hidden: false,
        running: false,
        needs_setup: false,
        arch: None,
    }
}

fn detect_steam_arch(folder: &str, ai: &AppInfoEntry) -> Option<String> {
    if folder.is_empty() {
        return None;
    }
    let base = Path::new(folder);
    for exe in &ai.exes {
        let p = base.join(exe.replace('\\', "/"));
        if p.is_file() {
            if let Some(a) = pe_arch(&p) {
                return Some(a);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Local Games folder + .desktop + games.json + Heroic + Lutris
// ---------------------------------------------------------------------------

fn find_folder_prefix(folder: &Path) -> (String, String) {
    for name in ["prefix", "pfx", "compatdata", "proton-prefix", "wineprefix"] {
        let d = folder.join(name);
        if d.join("pfx/drive_c").is_dir() || d.join("pfx").is_dir() {
            return (
                d.to_string_lossy().into_owned(),
                d.join("pfx").to_string_lossy().into_owned(),
            );
        }
        if d.join("drive_c").is_dir() {
            if name == "pfx" && folder.join("version").is_file() {
                return (
                    folder.to_string_lossy().into_owned(),
                    d.to_string_lossy().into_owned(),
                );
            }
            return (String::new(), d.to_string_lossy().into_owned());
        }
    }
    (String::new(), String::new())
}

fn is_executable_regular_file(p: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(p) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    (meta.permissions().mode() & 0o111) != 0
}

fn find_folder_launcher(folder: &Path, root: &Path) -> String {
    let fname = folder.file_name().and_then(|s| s.to_str()).unwrap_or("");
    for cand in [
        root.join(format!("{fname}.sh")),
        folder.join("launch.sh"),
        folder.join("run.sh"),
        folder.join("start.sh"),
    ] {
        if is_executable_regular_file(&cand) {
            return cand.to_string_lossy().into_owned();
        }
    }
    if let Ok(rd) = fs::read_dir(folder) {
        let mut shs: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension().and_then(|s| s.to_str()) == Some("sh")
                    && is_executable_regular_file(p)
            })
            .collect();
        shs.sort();
        if let Some(first) = shs.into_iter().next() {
            return first.to_string_lossy().into_owned();
        }
    }
    String::new()
}

fn is_skipped_exe(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    for bad in [
        "unins", "setup", "install", "vcredist", "dxsetup", "dotnet", "crash", "report", "redist",
        "ue4prereq", "launcherpatcher",
    ] {
        if low.contains(bad) {
            return true;
        }
    }
    false
}

fn find_folder_exes(folder: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let skip_dirs = [
        "prefix", "pfx", "compatdata", "drive_c", "_commonredist", "redist", "directx", "support",
    ];
    let mut stack = vec![(folder.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for ent in rd.flatten() {
            let p = ent.path();
            let name = ent.file_name().to_string_lossy().into_owned();
            if p.is_dir() {
                if depth < 2 && !skip_dirs.contains(&name.to_ascii_lowercase().as_str()) {
                    stack.push((p, depth + 1));
                }
            } else if name.to_ascii_lowercase().ends_with(".exe") && !is_skipped_exe(&name) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn find_folder_fixes(folder: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let skip_ext = [".ini", ".cfg", ".txt", ".log", ".json", ".md", ".bak"];
    for sub in ["", "scripts", "plugins", "update", "bin", "system"] {
        let d = if sub.is_empty() {
            folder.to_path_buf()
        } else {
            folder.join(sub)
        };
        let Ok(rd) = fs::read_dir(&d) else { continue };
        let mut names: Vec<String> = rd
            .flatten()
            .filter(|e| e.path().is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for n in names {
            let low = n.to_ascii_lowercase();
            if skip_ext.iter().any(|ext| low.ends_with(ext)) {
                continue;
            }
            if low.ends_with(".asi")
                || low.contains("widescreen")
                || low.contains("fusionfix")
                || low.contains("ultrawide")
            {
                out.push(if sub.is_empty() {
                    n
                } else {
                    format!("{sub}/{n}")
                });
            }
        }
    }
    out.truncate(20);
    out
}

fn find_folder_covers(folder: &Path) -> Covers {
    let mut cov = Covers::default();
    let exts = ["png", "jpg", "jpeg", "webp"];
    for nm in ["cover", "poster", "grid", "capsule"] {
        for ext in exts {
            let p = folder.join(format!("{nm}.{ext}"));
            if p.is_file() && cov.portrait.is_none() {
                cov.portrait = Some(p);
            }
        }
    }
    for nm in ["hero", "background"] {
        for ext in exts {
            let p = folder.join(format!("{nm}.{ext}"));
            if p.is_file() && cov.hero.is_none() {
                cov.hero = Some(p);
            }
        }
    }
    for ext in exts {
        let p = folder.join(format!("icon.{ext}"));
        if p.is_file() && cov.icon.is_none() {
            cov.icon = Some(p);
        }
        let lp = folder.join(format!("logo.{ext}"));
        if lp.is_file() && cov.logo.is_none() {
            cov.logo = Some(lp);
        }
    }
    cov
}

fn parse_script_facts(text: &str) -> (String, bool, String) {
    let mut active = String::new();
    for line in text.lines() {
        if !line.trim_start().starts_with('#') {
            active.push_str(line);
            active.push('\n');
        }
    }
    let sandboxed = active.contains("bwrap");
    let mut tool = String::new();
    if active.contains("GE-Proton*") {
        tool = "GE-Proton (newest)".into();
    } else if let Some(idx) = active.find("GE-Proton") {
        let rest = &active[idx..];
        let tok: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
            .collect();
        if !tok.is_empty() {
            tool = tok;
        }
    } else if active.contains("proton") {
        tool = "Proton".into();
    }
    let mut steam_appid = String::new();
    for marker in ["rungameid/", "-applaunch ", "APP_ID="] {
        if let Some(idx) = active.find(marker) {
            let rest = active[idx + marker.len()..].trim_start_matches(['"', '\'', ' ']);
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.len() >= 2 {
                steam_appid = digits;
                break;
            }
        }
    }
    (tool, sandboxed, steam_appid)
}

fn scan_local() -> (Vec<Game>, HashMap<String, String>) {
    let mut out = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();
    let mut steam_links: HashMap<String, String> = HashMap::new();

    // 1. Own entries (`~/.config/nfua/games/games.json`)
    let own_raw = config::read(&store::own_games_path());
    if let Some(arr) = own_raw.get("games").and_then(Value::as_array) {
        for e in arr {
            let Some(id) = e.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(name) = e.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let exe = e.get("exe").and_then(Value::as_str).unwrap_or("").to_string();
            let folder = e
                .get("folder")
                .and_then(Value::as_str)
                .map(String::from)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    Path::new(&exe)
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default()
                });
            let compat = e.get("compat").and_then(Value::as_str).unwrap_or("").to_string();
            let pfx_p = if !compat.is_empty() {
                Path::new(&compat).join("pfx")
            } else {
                PathBuf::new()
            };
            let prefix = if pfx_p.is_dir() {
                pfx_p.to_string_lossy().into_owned()
            } else {
                String::new()
            };
            let tool = e.get("tool").and_then(Value::as_str).unwrap_or("").to_string();
            let fp = Path::new(&folder);
            let g = Game {
                id: id.to_string(),
                source: "local".into(),
                appid: String::new(),
                sort_name: sort_name(name),
                name: name.to_string(),
                library: String::new(),
                library_label: String::new(),
                available: !folder.is_empty() && fp.is_dir(),
                installed: true,
                installing: false,
                progress: None,
                updating: false,
                size: 0,
                updated: 0,
                playtime: 0,
                playtime_2wks: 0,
                last_played: 0,
                launch_options: e.get("args").and_then(Value::as_str).unwrap_or("").to_string(),
                tool_why: if tool.is_empty() { String::new() } else { "chosen in the Game Library".into() },
                tool,
                tool_internal: String::new(),
                tool_last: String::new(),
                tool_last_version: String::new(),
                compat,
                prefix,
                covers: if !folder.is_empty() { find_folder_covers(fp) } else { Covers::default() },
                launch: Vec::new(),
                sandboxed: e.get("sandbox").and_then(Value::as_bool).unwrap_or(false),
                fixes: if !folder.is_empty() { find_folder_fixes(fp) } else { Vec::new() },
                launcher: String::new(),
                desktop: String::new(),
                exe,
                folder: folder.clone(),
                own: true,
                favourite: false,
                hidden: false,
                running: false,
                needs_setup: false,
                arch: None,
            };
            seen_ids.insert(g.id.clone());
            if !folder.is_empty() {
                if let Ok(rp) = fs::canonicalize(&folder) {
                    seen_dirs.insert(rp);
                }
            }
            out.push(g);
        }
    }

    // 1b. Epic Games Launcher (native `com.epicgames.eglv2` + legacy `.item` manifests).
    // Before the Games folder: Epic installs to `~/Games/<Title>` by default.
    let mut epic_keys: HashMap<String, usize> = HashMap::new();
    for g in scan_epic(&LauncherRoots::from_env()) {
        if !seen_ids.insert(g.id.clone()) {
            continue;
        }
        if !g.folder.is_empty() {
            if let Ok(rp) = fs::canonicalize(&g.folder) {
                seen_dirs.insert(rp);
            }
        }
        epic_keys.insert(g.appid.clone(), out.len());
        out.push(g);
    }

    // 2. ~/Games folders
    let gdir = games_dir();
    if let Ok(rd) = fs::read_dir(&gdir) {
        let mut names: Vec<String> = rd
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        for n in names {
            if n.starts_with('.') {
                continue;
            }
            let folder = gdir.join(&n);
            // Skip unfinished installs
            let rec_p = folder.join(".nfua-install.json");
            if rec_p.is_file() {
                let rec = config::read(&rec_p);
                if rec.get("state").and_then(Value::as_str) != Some("done") {
                    continue;
                }
            }
            let (compat, pfx) = find_folder_prefix(&folder);
            let launcher = find_folder_launcher(&folder, &gdir);
            let exes = if launcher.is_empty() {
                find_folder_exes(&folder)
            } else {
                Vec::new()
            };
            if pfx.is_empty() && launcher.is_empty() && exes.is_empty() {
                continue;
            }
            let gid = format!("local:{}", slug(&n));
            let rp = fs::canonicalize(&folder).unwrap_or_else(|_| folder.clone());
            if seen_ids.contains(&gid) || seen_dirs.contains(&rp) {
                continue;
            }
            seen_ids.insert(gid.clone());
            seen_dirs.insert(rp);

            let (tool, sandboxed, launch_cmd, tool_why) = if !launcher.is_empty() {
                let txt = fs::read_to_string(&launcher).unwrap_or_default();
                let (t, sb, _) = parse_script_facts(&txt);
                let why = if t.is_empty() { String::new() } else { "from the launcher".into() };
                (t, sb, vec![launcher.clone()], why)
            } else {
                (String::new(), false, Vec::new(), String::new())
            };
            let exe = exes
                .first()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let arch = if !exe.is_empty() {
                pe_arch(Path::new(&exe))
            } else {
                find_folder_exes(&folder).first().and_then(|p| pe_arch(p))
            };
            out.push(Game {
                id: gid,
                source: "local".into(),
                appid: String::new(),
                sort_name: sort_name(&n),
                name: n,
                folder: folder.to_string_lossy().into_owned(),
                library: String::new(),
                library_label: String::new(),
                available: true,
                installed: true,
                installing: false,
                progress: None,
                updating: false,
                size: 0,
                updated: 0,
                playtime: 0,
                playtime_2wks: 0,
                last_played: 0,
                launch_options: String::new(),
                tool,
                tool_why,
                tool_internal: String::new(),
                tool_last: String::new(),
                tool_last_version: String::new(),
                compat,
                prefix: pfx,
                covers: find_folder_covers(&folder),
                launch: launch_cmd,
                sandboxed,
                fixes: find_folder_fixes(&folder),
                launcher,
                desktop: String::new(),
                exe,
                own: false,
                favourite: false,
                hidden: false,
                running: false,
                needs_setup: false,
                arch,
            });
        }
    }

    // 3. Desktop entries (`Categories=Game`)
    let not_game_cats = [
        "Utility", "System", "Network", "Settings", "AudioVideo", "Development", "Office",
        "Recorder",
    ];
    let user_desktop_dir = nfua_common_rs::paths::home_dir().join("Desktop");
    for dir in desktop_dirs() {
        let is_user_desktop = dir == user_desktop_dir;
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("desktop"))
            .collect();
        files.sort();
        for path in files {
            if path.file_name().and_then(|s| s.to_str()) == Some("nfua-games.desktop") {
                continue;
            }
            // Untrusted `.desktop` files dropped onto ~/Desktop require explicit +x approval.
            if is_user_desktop && !is_executable_regular_file(&path) {
                continue;
            }
            let Ok(txt) = fs::read_to_string(&path) else {
                continue;
            };
            let entry = parse_desktop_entry(&txt);
            if entry.get("Type").map(String::as_str).unwrap_or("Application") != "Application" {
                continue;
            }
            if entry.get("NoDisplay").is_some_and(|v| v.eq_ignore_ascii_case("true"))
                || entry.get("Hidden").is_some_and(|v| v.eq_ignore_ascii_case("true"))
            {
                continue;
            }
            let cats: Vec<&str> = entry
                .get("Categories")
                .map(|s| s.split(';').filter(|c| !c.is_empty()).collect())
                .unwrap_or_default();
            if !cats.contains(&"Game") || cats.iter().any(|c| not_game_cats.contains(c)) {
                continue;
            }
            let exec_raw = entry.get("Exec").cloned().unwrap_or_default();
            let argv: Vec<String> = store::shell_split(&exec_raw)
                .unwrap_or_default()
                .into_iter()
                .filter(|p| !(p.len() == 2 && p.starts_with('%')))
                .collect();
            let Some(prog) = argv.first() else { continue };
            let prog_base = Path::new(prog).file_name().and_then(|s| s.to_str()).unwrap_or("");
            if is_bare_launcher_entry(&argv) {
                continue; // the store app itself, not a game
            }
            if let Some(&idx) = epic_uri_key(&exec_raw).and_then(|k| epic_keys.get(&k)) {
                // Epic's own "Create desktop shortcut": same game, keep one tile.
                let eg = &mut out[idx];
                if eg.desktop.is_empty() {
                    eg.desktop = path.to_string_lossy().into_owned();
                }
                if eg.covers.icon.is_none() {
                    if let Some(ic) = entry.get("Icon").filter(|i| i.starts_with('/')) {
                        if Path::new(ic).is_file() {
                            eg.covers.icon = Some(PathBuf::from(ic));
                        }
                    }
                }
                continue;
            }
            if prog_base.starts_with("nfua-") {
                continue;
            }
            let mut probe = exec_raw.clone();
            if Path::new(prog).is_file() && !prog.to_ascii_lowercase().ends_with(".exe") {
                if let Ok(ptxt) = fs::read_to_string(prog) {
                    probe.push('\n');
                    probe.push_str(&ptxt);
                }
            }
            let (tool, sandboxed, mut sid) = parse_script_facts(&probe);
            if sid.is_empty() {
                if let Some(wmc) = entry.get("StartupWMClass") {
                    if let Some(rest) = wmc.strip_prefix("steam_app_") {
                        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                            sid = rest.to_string();
                        }
                    }
                }
            }
            if !sid.is_empty() || prog_base == "steam" {
                if !sid.is_empty() {
                    steam_links
                        .entry(sid)
                        .or_insert_with(|| path.to_string_lossy().into_owned());
                }
                continue;
            }
            let name = entry
                .get("Name")
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    path.file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Game")
                        .to_string()
                });
            let folder = entry
                .get("Path")
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if prog.starts_with('/') {
                        Path::new(prog)
                            .parent()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    } else {
                        String::new()
                    }
                });
            let gid = format!("desktop:{}", slug(&name));
            let rp = if !folder.is_empty() {
                fs::canonicalize(&folder).ok()
            } else {
                None
            };
            if seen_ids.contains(&gid) || rp.as_ref().is_some_and(|r| seen_dirs.contains(r)) {
                continue;
            }
            seen_ids.insert(gid.clone());
            if let Some(r) = rp {
                seen_dirs.insert(r);
            }
            let (compat, pfx) = if !folder.is_empty() {
                find_folder_prefix(Path::new(&folder))
            } else {
                (String::new(), String::new())
            };
            let mut covers = if !folder.is_empty() {
                find_folder_covers(Path::new(&folder))
            } else {
                Covers::default()
            };
            if let Some(ic) = entry.get("Icon") {
                let ip = PathBuf::from(ic);
                if ip.is_absolute() && ip.is_file() && covers.icon.is_none() {
                    covers.icon = Some(ip);
                }
            }
            let launcher = if Path::new(prog).is_file() && prog.ends_with(".sh") {
                prog.clone()
            } else {
                String::new()
            };
            out.push(Game {
                id: gid,
                source: "local".into(),
                appid: String::new(),
                sort_name: sort_name(&name),
                name,
                library: String::new(),
                library_label: String::new(),
                available: folder.is_empty() || Path::new(&folder).is_dir(),
                installed: true,
                installing: false,
                progress: None,
                updating: false,
                size: 0,
                updated: 0,
                playtime: 0,
                playtime_2wks: 0,
                last_played: 0,
                launch_options: String::new(),
                tool_why: if tool.is_empty() { String::new() } else { "from the launcher".into() },
                tool,
                tool_internal: String::new(),
                tool_last: String::new(),
                tool_last_version: String::new(),
                compat,
                prefix: pfx,
                covers,
                launch: argv,
                sandboxed,
                fixes: if !folder.is_empty() {
                    find_folder_fixes(Path::new(&folder))
                } else {
                    Vec::new()
                },
                launcher,
                desktop: path.to_string_lossy().into_owned(),
                exe: String::new(),
                folder,
                own: false,
                favourite: false,
                hidden: false,
                running: false,
                needs_setup: false,
                arch: None,
            });
        }
    }

    // 4. Heroic Games Launcher, native + Flatpak (`legendary/installed.json`)
    let roots = LauncherRoots::from_env();
    for g in scan_heroic(&roots) {
        if seen_ids.insert(g.id.clone()) {
            out.push(g);
        }
    }

    // 5. Lutris, native + Flatpak (`pga.db`, legacy `games.json`)
    for g in scan_lutris(&roots) {
        if seen_ids.insert(g.id.clone()) {
            out.push(g);
        }
    }

    (out, steam_links)
}

// ---------------------------------------------------------------------------
// Other launchers: Epic Games Launcher, Heroic, Lutris (native + Flatpak)
// ---------------------------------------------------------------------------

pub const HEROIC_FLATPAK: &str = "com.heroicgameslauncher.hgl";
pub const LUTRIS_FLATPAK: &str = "net.lutris.Lutris";
const EPIC_DATA_DIR: &str = "com.epicgames.eglv2";
const EPIC_URI_PREFIX: &str = "com.epicgames.launcher://apps/";

/// Base folders the launcher scanners read (all overridable for tests).
#[derive(Debug, Clone)]
pub struct LauncherRoots {
    pub home: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
}

impl LauncherRoots {
    pub fn from_env() -> Self {
        let home = home_dir();
        let config = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let data = env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"));
        Self { home, config, data }
    }

    /// `~/.var/app/<id>` (a Flatpak app's private home).
    fn flatpak_home(&self, app_id: &str) -> PathBuf {
        self.home.join(".var/app").join(app_id)
    }
}

/// Any JSON file (object or array); `Null` when missing or broken.
fn read_json(path: &Path) -> Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null)
}

/// A plain launcher-owned game; callers fill in what they know.
fn launcher_game(id: String, source: &str, appid: &str, name: &str, folder: String) -> Game {
    Game {
        id,
        source: source.into(),
        appid: appid.to_string(),
        sort_name: sort_name(name),
        name: name.to_string(),
        library: String::new(),
        library_label: String::new(),
        available: folder.is_empty() || Path::new(&folder).is_dir(),
        installed: true,
        installing: false,
        progress: None,
        updating: false,
        size: 0,
        updated: 0,
        playtime: 0,
        playtime_2wks: 0,
        last_played: 0,
        launch_options: String::new(),
        tool: String::new(),
        tool_why: String::new(),
        tool_internal: String::new(),
        tool_last: String::new(),
        tool_last_version: String::new(),
        compat: String::new(),
        prefix: String::new(),
        covers: if folder.is_empty() {
            Covers::default()
        } else {
            find_folder_covers(Path::new(&folder))
        },
        launch: Vec::new(),
        sandboxed: false,
        fixes: Vec::new(),
        launcher: String::new(),
        desktop: String::new(),
        exe: String::new(),
        folder,
        own: false,
        favourite: false,
        hidden: false,
        running: false,
        needs_setup: false,
        arch: None,
    }
}

/// Launch argv for a launcher URI: native binary, or `flatpak run <id> <uri>`.
pub fn launcher_argv(native_bin: &str, flatpak: Option<&str>, uri: &str) -> Vec<String> {
    match flatpak {
        Some(id) => vec!["flatpak".into(), "run".into(), id.into(), uri.into()],
        None => vec![native_bin.into(), uri.into()],
    }
}

/// Seconds since the epoch for `YYYY-MM-DDTHH:MM:SS…` (UTC); `0` when unreadable.
fn iso8601_to_unix(s: &str) -> i64 {
    let b = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> { s.get(r)?.parse().ok() };
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || b[13] != b':' {
        return 0;
    }
    let (Some(y), Some(m), Some(d), Some(hh), Some(mm), Some(ss)) =
        (num(0..4), num(5..7), num(8..10), num(11..13), num(14..16), num(17..19))
    else {
        return 0;
    };
    // Days from civil (H. Hinnant).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = if y2 >= 0 { y2 } else { y2 - 399 } / 400;
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + hh * 3600 + mm * 60 + ss
}

/// One installed Epic game, from either manifest format.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EpicInstall {
    pub namespace: String,
    pub item_id: String,
    pub app_name: String,
    pub title: String,
    pub dir: String,
    pub exe: String,
    pub complete: bool,
    pub size: u64,
}

impl EpicInstall {
    /// `namespace:catalogItemId:appName`, the key the launcher's URIs and caches use.
    pub fn key(&self) -> String {
        format!("{}:{}:{}", self.namespace, self.item_id, self.app_name)
    }
}

/// `com.epicgames.launcher://apps/<ns>:<item>:<app>?action=launch` (the form the launcher
/// itself writes into its desktop shortcuts).
pub fn epic_launch_uri(key: &str) -> String {
    format!("{EPIC_URI_PREFIX}{key}?action=launch")
}

/// The `ns:item:app` key inside an Exec line that opens an Epic launch URI.
fn epic_uri_key(exec: &str) -> Option<String> {
    let at = exec.find(EPIC_URI_PREFIX)? + EPIC_URI_PREFIX.len();
    let rest = &exec[at..];
    let end = rest.find(|c: char| c == '?' || c == '"' || c == '\'' || c.is_whitespace()).unwrap_or(rest.len());
    let key = rest[..end].replace("%3A", ":").replace("%3a", ":");
    (key.split(':').count() == 3).then_some(key)
}

/// Parses the native launcher's `installations.jsonl`: a header line, then one record per
/// state change; the last record of each `installationId` wins.
pub fn parse_egl_installations(text: &str) -> Vec<EpicInstall> {
    let mut order: Vec<String> = Vec::new();
    let mut latest: HashMap<String, Option<EpicInstall>> = HashMap::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let Some(iid) = v.get("installationId").and_then(Value::as_str) else {
            continue; // header
        };
        let gone = ["removed", "deleted", "uninstalled"]
            .iter()
            .any(|k| v.get(*k).and_then(Value::as_bool) == Some(true))
            || v.get("state").and_then(Value::as_str) == Some("uninstalled");
        let st = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let rec = EpicInstall {
            namespace: st("namespace"),
            item_id: st("itemId"),
            app_name: st("artifactId"),
            title: String::new(),
            dir: st("dir"),
            exe: st("launchExecutable"),
            complete: v.get("complete").and_then(Value::as_bool).unwrap_or(true),
            size: v.get("installSize").and_then(Value::as_u64).unwrap_or(0),
        };
        let ok = !gone && !rec.namespace.is_empty() && !rec.item_id.is_empty() && !rec.app_name.is_empty();
        if !latest.contains_key(iid) {
            order.push(iid.to_string());
        }
        latest.insert(iid.to_string(), ok.then_some(rec));
    }
    order.into_iter().filter_map(|k| latest.remove(&k).flatten()).collect()
}

/// Parses one legacy launcher manifest (`Manifests/*.item`).
pub fn parse_egl_item(text: &str) -> Option<EpicInstall> {
    let v: Value = serde_json::from_str(text).ok()?;
    let st = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let rec = EpicInstall {
        namespace: st("CatalogNamespace"),
        item_id: st("CatalogItemId"),
        app_name: st("AppName"),
        title: st("DisplayName"),
        dir: st("InstallLocation"),
        exe: st("LaunchExecutable"),
        complete: v.get("bIsIncompleteInstall").and_then(Value::as_bool) != Some(true),
        size: v.get("InstallSize").and_then(Value::as_u64).unwrap_or(0),
    };
    (!rec.namespace.is_empty() && !rec.item_id.is_empty() && !rec.app_name.is_empty()).then_some(rec)
}

/// The launcher command: the user's own `epic-games-launcher.desktop` Exec when there is one
/// (it may carry GPU environment fixes), else the plain binary.
fn epic_launcher_cmd(roots: &LauncherRoots) -> Vec<String> {
    let p = roots.data.join("applications/epic-games-launcher.desktop");
    if let Ok(txt) = fs::read_to_string(&p) {
        if let Some(exec) = parse_desktop_entry(&txt).get("Exec") {
            let argv: Vec<String> = store::shell_split(exec)
                .unwrap_or_default()
                .into_iter()
                .filter(|w| !(w.len() == 2 && w.starts_with('%')))
                .collect();
            if !argv.is_empty() {
                return argv;
            }
        }
    }
    vec!["EpicGamesLauncher".into()]
}

/// Installed games of the Epic Games Launcher (read-only).
pub fn scan_epic(roots: &LauncherRoots) -> Vec<Game> {
    let eglv2 = roots.data.join(EPIC_DATA_DIR);
    let mut installs = fs::read_to_string(eglv2.join("installations.jsonl"))
        .map(|t| parse_egl_installations(&t))
        .unwrap_or_default();
    for mdir in [
        roots.config.join("Epic/EpicGamesLauncher/Data/Manifests"),
        eglv2.join("Manifests"),
    ] {
        let Ok(rd) = fs::read_dir(&mdir) else { continue };
        let mut files: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("item"))
            .collect();
        files.sort();
        for f in files {
            if let Some(rec) = fs::read_to_string(&f).ok().and_then(|t| parse_egl_item(&t)) {
                if !installs.iter().any(|i| i.key() == rec.key()) {
                    installs.push(rec);
                }
            }
        }
    }
    if installs.is_empty() {
        return Vec::new();
    }

    // Titles from the launcher's catalog cache; last played per account.
    let catalog = read_json(&eglv2.join("cache/prod/catalog-cache.json"));
    let played = read_json(&eglv2.join("last-played.json"));
    let mut last_played: HashMap<String, i64> = HashMap::new();
    if let Some(accts) = played.as_object() {
        for per in accts.values() {
            for (k, t) in per.as_object().into_iter().flatten() {
                let ts = t.as_str().map(iso8601_to_unix).unwrap_or(0);
                let e = last_played.entry(k.clone()).or_insert(0);
                *e = (*e).max(ts);
            }
        }
    }
    let cmd = epic_launcher_cmd(roots);

    installs
        .into_iter()
        .map(|rec| {
            let key = rec.key();
            let title = if !rec.title.is_empty() {
                rec.title.clone()
            } else {
                catalog
                    .pointer(&format!("/items/{}/item/title", rec.item_id))
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty())
                    .unwrap_or(&rec.app_name)
                    .to_string()
            };
            let mut g = launcher_game(format!("epic:{}", rec.app_name), "epic", &key, &title, rec.dir.clone());
            g.installed = rec.complete;
            g.installing = !rec.complete;
            g.size = rec.size;
            g.last_played = last_played.get(&key).copied().unwrap_or(0);
            g.tool = "Epic Games Launcher".into();
            g.tool_why = "Epic Games Launcher".into();
            g.exe = rec.exe;
            g.launcher = "epic".into();
            let mut argv = cmd.clone();
            argv.push(epic_launch_uri(&key));
            g.launch = argv;
            g
        })
        .collect()
}

/// Heroic (Epic / legendary) games from the native and the Flatpak config folders.
pub fn scan_heroic(roots: &LauncherRoots) -> Vec<Game> {
    let mut out = Vec::new();
    let homes = [
        (roots.config.join("heroic"), None),
        (roots.flatpak_home(HEROIC_FLATPAK).join("config/heroic"), Some(HEROIC_FLATPAK)),
    ];
    for (dir, flatpak) in homes {
        let raw = read_json(&dir.join("legendaryConfig/legendary/installed.json"));
        let Some(map) = raw.as_object() else { continue };
        for (k, v) in map {
            let title = v.get("title").and_then(Value::as_str).unwrap_or(k);
            let install_path = v.get("install_path").and_then(Value::as_str).unwrap_or("").to_string();
            let mut g = launcher_game(format!("heroic:{k}"), "heroic", k, title, install_path);
            g.size = v.get("install_size").and_then(Value::as_u64).unwrap_or(0);
            g.tool = "Heroic / Wine".into();
            g.tool_why = if flatpak.is_some() { "Heroic Launcher (Flatpak)" } else { "Heroic Launcher" }.into();
            g.exe = v.get("executable").and_then(Value::as_str).unwrap_or("").to_string();
            g.launcher = "heroic".into();
            g.launch = launcher_argv("heroic", flatpak, &format!("heroic://launch/legendary/{k}"));
            out.push(g);
        }
    }
    out
}

/// Lutris games: `pga.db` (the real library) and the legacy `games.json`, native + Flatpak.
pub fn scan_lutris(roots: &LauncherRoots) -> Vec<Game> {
    let mut out = Vec::new();
    let fp = roots.flatpak_home(LUTRIS_FLATPAK);
    let homes = [
        (roots.data.join("lutris"), roots.config.join("lutris"), None),
        (fp.join("data/lutris"), fp.join("config/lutris"), Some(LUTRIS_FLATPAK)),
    ];
    for (data, cfg, flatpak) in homes {
        let why = if flatpak.is_some() { "Lutris (Flatpak)" } else { "Lutris" };
        for row in crate::pgadb::read_table(&data.join("pga.db"), "games") {
            let txt = |k: &str| row.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let name = txt("name");
            let slug = txt("slug");
            let id = row.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
            if name.is_empty() || slug.is_empty() || row.get("installed").and_then(|v| v.as_i64()) != Some(1) {
                continue;
            }
            let mut g = launcher_game(format!("lutris:{slug}"), "lutris", &slug, &name, txt("directory"));
            g.last_played = row.get("lastplayed").and_then(|v| v.as_i64()).unwrap_or(0);
            let hours = row.get("playtime").and_then(|v| v.as_f64()).unwrap_or(0.0);
            g.playtime = (hours.max(0.0) * 60.0).round() as u32;
            g.tool = match txt("runner") {
                r if r.is_empty() => "Lutris".into(),
                r => r,
            };
            g.tool_why = why.into();
            g.exe = txt("executable");
            g.launcher = "lutris".into();
            for (sub, slot) in [("coverart", 0), ("banners", 1)] {
                let p = data.join(sub).join(format!("{slug}.jpg"));
                if p.is_file() {
                    match slot {
                        0 => g.covers.portrait = g.covers.portrait.take().or(Some(p)),
                        _ => g.covers.header = g.covers.header.take().or(Some(p)),
                    }
                }
            }
            let uri = if id > 0 { format!("lutris:rungameid/{id}") } else { format!("lutris:rungame/{slug}") };
            g.launch = launcher_argv("lutris", flatpak, &uri);
            out.push(g);
        }
        let raw = read_json(&cfg.join("games.json"));
        for v in raw.as_array().into_iter().flatten() {
            let Some(name) = v.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let sl = v.get("slug").and_then(Value::as_str).unwrap_or(name);
            let installed = v.get("installed").and_then(Value::as_bool).unwrap_or(true);
            let folder = v.get("directory").and_then(Value::as_str).unwrap_or("").to_string();
            let mut g = launcher_game(format!("lutris:{sl}"), "lutris", sl, name, folder);
            g.installed = installed;
            g.available = installed && g.available;
            g.size = v.get("size").and_then(Value::as_u64).unwrap_or(0);
            g.playtime = v.get("playtime").and_then(Value::as_u64).unwrap_or(0) as u32;
            g.last_played = v.get("lastplayed").and_then(Value::as_i64).unwrap_or(0);
            g.tool = v.get("runner").and_then(Value::as_str).unwrap_or("Lutris").to_string();
            g.tool_why = why.into();
            g.launcher = "lutris".into();
            g.launch = launcher_argv("lutris", flatpak, &format!("lutris:rungame/{sl}"));
            out.push(g);
        }
    }
    out
}

/// A menu entry that only opens a game launcher (Epic / Heroic / Lutris), native or Flatpak,
/// possibly behind `env VAR=…`: not a game itself.
pub fn is_bare_launcher_entry(argv: &[String]) -> bool {
    const BINS: &[&str] = &["EpicGamesLauncher", "heroic", "lutris"];
    let words: Vec<&str> = argv
        .iter()
        .map(String::as_str)
        .skip_while(|w| *w == "env" || (w.contains('=') && !w.starts_with('-')))
        .collect();
    match words.as_slice() {
        [bin] => BINS.contains(&Path::new(bin).file_name().and_then(|s| s.to_str()).unwrap_or("")),
        ["flatpak", "run", rest @ ..] => {
            let ids: Vec<&&str> = rest.iter().filter(|w| !w.starts_with('-')).collect();
            ids.len() == 1 && [HEROIC_FLATPAK, LUTRIS_FLATPAK].contains(ids[0])
        }
        _ => false,
    }
}

/// `steam` is installed as a program (package / PATH) even if no per-user Steam folder exists.
fn steam_program_installed() -> bool {
    if let Some(given) = env::var_os("NFUA_GAMES_STEAM_BIN") {
        return !given.is_empty() && Path::new(&given).is_file();
    }
    crate::setup::find_exe("steam").is_some()
        || ["/usr/games/steam", "/usr/bin/steam"].iter().any(|p| Path::new(p).is_file())
}

/// One-line Steam state for the side panel.
pub fn steam_summary_text(info: &SteamInfo) -> String {
    if info.root.is_some() {
        let libs = &info.libraries;
        let off = libs.iter().filter(|l| !l.available).count();
        let mut t = format!(
            "Steam {} · {} librar{}",
            if info.running { "running" } else { "not running" },
            libs.len(),
            if libs.len() == 1 { "y" } else { "ies" }
        );
        if off > 0 {
            t.push_str(&format!(" ({off} not connected)"));
        }
        t
    } else if info.program_installed {
        "Steam is installed — start it once to finish setup".into()
    } else {
        "Steam is not installed".into()
    }
}

/// Empty-library message for the "All games" view.
pub fn empty_library_text(info: &SteamInfo, games_dir: &Path) -> String {
    let steam = if info.root.is_none() && info.program_installed {
        "Steam is installed — start it once to finish setup, then its games appear here"
    } else {
        "Steam games appear here when Steam is installed"
    };
    format!(
        "No games found. {steam}; also Epic, Heroic and Lutris games, games from {}, from game menu entries, or added here.",
        games_dir.to_string_lossy()
    )
}

fn parse_desktop_entry(txt: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut in_section = false;
    for line in txt.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') {
            in_section = t == "[Desktop Entry]";
            continue;
        }
        if in_section {
            if let Some((k, v)) = t.split_once('=') {
                out.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
    }
    out
}

pub fn scan(with_running: bool) -> LibraryScan {
    let t0 = Instant::now();
    let (mut sgames, steam_info) = scan_steam(with_running);
    let (lgames, steam_links) = scan_local();
    let own_pt = read_own_playtime();
    let profs = store::load_all_profiles();
    let run_steam = if with_running {
        running_steam_appids()
    } else {
        HashSet::new()
    };
    let run_own = if with_running {
        read_own_running()
    } else {
        HashSet::new()
    };

    for g in &mut sgames {
        if g.source == "steam" {
            if let Some(desk) = steam_links.get(&g.appid) {
                g.desktop = desk.clone();
            }
        }
    }

    let mut all = Vec::with_capacity(sgames.len() + lgames.len());
    all.extend(sgames);
    all.extend(lgames);

    for g in &mut all {
        if g.source != "steam" {
            if let Some(&(mins, last)) = own_pt.get(&g.id) {
                g.playtime = g.playtime.max(mins);
                g.last_played = g.last_played.max(last);
            }
        }
        if let Some(p) = profs.get(&g.id) {
            g.favourite = p.favourite;
            g.hidden = p.hidden;
            if !p.cover.is_empty() && Path::new(&p.cover).is_file() {
                g.covers.portrait = Some(PathBuf::from(&p.cover));
            }
        }
        g.running = (g.source == "steam" && run_steam.contains(&g.appid)) || run_own.contains(&g.id);
        g.needs_setup = g.source == "local" && g.launch.is_empty() && (g.exe.is_empty() || g.tool.is_empty());
    }

    all.sort_by(|a, b| b.last_played.cmp(&a.last_played).then_with(|| a.sort_name.cmp(&b.sort_name)));

    let mut counts = LibraryCounts::default();
    for g in &all {
        if g.hidden {
            counts.hidden += 1;
        }
        if g.running {
            counts.running += 1;
        }
        if g.is_installed() {
            if !g.hidden {
                counts.all += 1;
                if g.source == "steam" || g.source == "shortcut" {
                    counts.steam += 1;
                } else {
                    counts.local += 1;
                }
                if g.favourite {
                    counts.favourites += 1;
                }
            }
        } else if !g.hidden {
            counts.not_installed += 1;
        }
    }

    LibraryScan {
        games: all,
        steam: steam_info,
        counts,
        games_dir: games_dir(),
        scan_ms: t0.elapsed().as_millis() as u64,
    }
}

pub fn matches_filter(g: &Game, view: &str, search: &str, show: &str) -> bool {
    if show == "installed" && !g.is_installed() {
        return false;
    }
    if show == "not_installed" && g.is_installed() {
        return false;
    }
    let ok = if view == "hidden" {
        g.hidden
    } else {
        !g.hidden
            && match view {
                "all" => true,
                "steam" => g.source == "steam" || g.source == "shortcut",
                "local" => g.source != "steam" && g.source != "shortcut",
                "favourites" => g.favourite,
                "recent" => g.last_played > 0,
                "running" => g.running,
                _ => true,
            }
    };
    if !ok {
        return false;
    }
    let q = search.trim().to_lowercase();
    if q.is_empty() {
        return true;
    }
    g.name.to_lowercase().contains(&q) || g.appid == q
}

// ---------------------------------------------------------------------------
// Launch options, R23 pending Steam setup, Plan, Safety gates, Links probe
// ---------------------------------------------------------------------------

pub fn has_wrapper(g: &Game) -> bool {
    has_wrapper_str(&g.launch_options)
}

pub fn has_wrapper_str(lo: &str) -> bool {
    for (i, _) in lo.match_indices("nfua-games") {
        let prev_ok = i == 0
            || lo.as_bytes()[i - 1].is_ascii_whitespace()
            || lo.as_bytes()[i - 1] == b'/';
        if !prev_ok {
            continue;
        }
        let rest = &lo[i + "nfua-games".len()..];
        let trimmed = rest.trim_start();
        if let Some(after) = trimmed.strip_prefix("--run") {
            if after.is_empty() || after.as_bytes()[0].is_ascii_whitespace() {
                return true;
            }
        }
    }
    false
}

fn is_env_word(w: &str) -> bool {
    let Some((k, _)) = w.split_once('=') else {
        return false;
    };
    let mut cs = k.chars();
    let Some(f) = cs.next() else { return false };
    (f.is_ascii_alphabetic() || f == '_') && cs.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b'=' | b':' | b'%' | b'+'))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub fn compose_launch_option(game: Option<&Game>) -> String {
    let me = format!("{APP} --run");
    let lo = game.map(|g| g.launch_options.trim()).unwrap_or("");
    if lo.is_empty() || has_wrapper_str(lo) {
        return format!("{me} %command%");
    }
    if lo.bytes().any(|b| matches!(b, b'\n' | b'\r' | b'\0')) {
        return format!("{me} %command%");
    }
    let Ok(words) = store::shell_split(lo) else {
        return format!("{me} %command%");
    };
    let Some(pos) = words.iter().position(|w| w == "%command%") else {
        let mut parts = vec![me, "%command%".into()];
        parts.extend(words.iter().map(|w| sh_quote(w)));
        return parts.join(" ");
    };
    let mut pre = words[..pos].to_vec();
    let post = &words[pos + 1..];
    let mut env_parts = Vec::new();
    while !pre.is_empty() && is_env_word(&pre[0]) {
        env_parts.push(pre.remove(0));
    }
    let mut parts: Vec<String> = env_parts.iter().map(|w| sh_quote(w)).collect();
    parts.push(me);
    if !pre.is_empty() {
        parts.push("--".into());
        parts.extend(pre.iter().map(|w| sh_quote(w)));
    }
    parts.push("%command%".into());
    parts.extend(post.iter().map(|w| sh_quote(w)));
    parts.join(" ")
}

pub fn strip_ours_from_lo(text: &str) -> String {
    let Ok(words) = store::shell_split(text) else {
        return text.trim().to_string();
    };
    let mut out = Vec::new();
    let mut i = 0;
    let mut removed = false;
    while i < words.len() {
        if !removed
            && (words[i] == "nfua-games" || words[i].ends_with("/nfua-games"))
            && words.get(i + 1).map(String::as_str) == Some("--run")
        {
            removed = true;
            i += 2;
            if words.get(i).map(String::as_str) == Some("--game") {
                i += 2;
            }
            if words.get(i).map(String::as_str) == Some("--") {
                i += 1;
            }
            continue;
        }
        out.push(sh_quote(&words[i]));
        i += 1;
    }
    out.join(" ")
}

pub fn automation_gate() -> Option<String> {
    if nfua_common_rs::agent_gate::current_env_is_agent()
        || !nfua_common_rs::agent_gate::agent_env_keys().is_empty()
    {
        return Some(
            "This is an automation session: the Game Library only lists and plans here. Starting a game, a prefix tool or changing a setting of another program is refused."
                .into(),
        );
    }
    if env::var("NFUA_GAMES_READONLY").is_ok_and(|v| !v.is_empty()) {
        return Some("Read-only mode ($NFUA_GAMES_READONLY): nothing is started or changed.".into());
    }
    None
}

pub fn pending_steam_appids(
    games: &[Game],
    settings: &Settings,
    profs: &HashMap<String, GameProfile>,
) -> HashSet<String> {
    let mut pending = HashSet::new();
    for g in games {
        if g.source != "steam" || g.appid.is_empty() || !g.installed || g.installing {
            continue;
        }
        let choice = profs
            .get(&g.id)
            .map(|p| p.steam_option.as_str())
            .unwrap_or("default");
        let want = choice == "on" || (choice == "default" && settings.steam_options_all);
        if want && !has_wrapper(g) {
            pending.insert(g.appid.clone());
        }
    }
    pending
}

#[derive(Debug, Clone, Default)]
pub struct LaunchPlan {
    pub notes: Vec<String>,
    pub launch_option: Option<String>,
    pub wow64_set: bool,
    pub wow64_why: String,
    pub refused: Option<String>,
}

pub fn build_plan(g: &Game, prof: &GameProfile, snap: &LinksSnapshot) -> LaunchPlan {
    let mut pl = LaunchPlan::default();
    let is_steam = (g.source == "steam" || g.source == "shortcut")
        && g.launch.first().map(String::as_str) == Some("steam");
    if is_steam {
        pl.launch_option = Some(compose_launch_option(Some(g)));
        let mango_in = g.launch_options.contains("MANGOHUD=1")
            || g.launch_options.contains("mangohud")
            || g.launch_options.contains("nfua-gamemode --run");
        if g.arch.as_deref() == Some("32-bit") {
            match prof.wow64.as_str() {
                "off" => {
                    pl.wow64_set = false;
                    pl.wow64_why = "switched off for this game".into();
                }
                "on" | "auto" => {
                    pl.wow64_set = prof.hud != "off";
                    pl.wow64_why = if pl.wow64_set {
                        "runs in 64-bit mode so the overlay works".into()
                    } else {
                        "overlay is off".into()
                    };
                }
                _ => {}
            }
        }
        let needs_env = prof.fps_cap != 0
            || prof.vsync != "default"
            || !prof.preset.is_empty()
            || prof.cpu_mode != "default"
            || prof.hud == "off"
            || prof.game_mode == "on"
            || !prof.env.is_empty()
            || pl.wow64_set
            || (prof.hud != "off" && !mango_in);
        if needs_env && !has_wrapper(g) {
            pl.notes.push(
                "Steam starts this game: switch on “Use Game Library settings for this game” so the overlay (Alt+R), Game Mode and its settings reach it."
                    .into(),
            );
        }
    } else if g.launch.is_empty() && (g.exe.is_empty() || g.tool.is_empty()) {
        pl.refused = Some("This game needs setting up: choose its program and Proton build first.".into());
    }
    if prof.cpu_mode != "default" && !snap.has_gamemode {
        pl.notes.push("Game Mode is not installed: the CPU choice is skipped.".into());
    }
    if !prof.preset.is_empty() && !snap.has_presets {
        pl.notes.push("Performance Presets is not installed: the preset is skipped.".into());
    }
    pl
}

/// Apply pending Steam launch options to `userdata/<acc>/config/localconfig.vdf` using our
/// byte-preserving VDF editor + backup. Safe and gated!
pub fn apply_steam_options_to_disk(
    scan: &LibraryScan,
    settings: &Settings,
    profs: &HashMap<String, GameProfile>,
    allow_if_steam_running: bool,
) -> Result<usize, String> {
    if let Some(why) = automation_gate() {
        return Err(why);
    }
    let Some(ref sroot) = scan.steam.root else {
        return Ok(0);
    };
    if !allow_if_steam_running && steam_running() {
        return Err("Steam is running: it saves its settings when it closes and would drop the change.".into());
    }
    let ud = sroot.join("userdata");
    let Ok(rd) = fs::read_dir(&ud) else {
        return Ok(0);
    };
    let mut recs = store::load_steam_records();
    let mut total_written = 0usize;

    for ent in rd.flatten() {
        let acc = ent.file_name().to_string_lossy().into_owned();
        if acc == "0" || !acc.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let lc = ent.path().join("config/localconfig.vdf");
        if !lc.is_file() {
            continue;
        }
        let Ok(mut raw) = fs::read(&lc) else { continue };
        let orig = raw.clone();
        let mut changed_acc = false;

        for g in &scan.games {
            if g.source != "steam" || g.appid.is_empty() || !g.is_installed() {
                continue;
            }
            let choice = profs
                .get(&g.id)
                .map(|p| p.steam_option.as_str())
                .unwrap_or("default");
            let want = if choice == "off" {
                Some(false)
            } else if choice == "on" || (choice == "default" && settings.steam_options_all) {
                Some(true)
            } else {
                None
            };
            let rk = format!("{acc}:{}", g.appid);
            let cur_opt = {
                let parsed = vdf::parse_vdf(&String::from_utf8_lossy(&raw));
                parsed
                    .get_path(&[
                        "UserLocalConfigStore",
                        "Software",
                        "Valve",
                        "Steam",
                        "apps",
                        &g.appid,
                        "LaunchOptions",
                    ])
                    .and_then(VdfNode::as_str)
                    .map(String::from)
            };

            if want == Some(true) {
                let cur_str = cur_opt.as_deref().unwrap_or("");
                if !has_wrapper_str(cur_str) {
                    let mut tmp_g = g.clone();
                    tmp_g.launch_options = cur_str.to_string();
                    let new_lo = compose_launch_option(Some(&tmp_g));
                    if let Some(updated) = vdf::edit_vdf_set_value(
                        &raw,
                        &["UserLocalConfigStore", "Software", "Valve", "Steam", "apps", &g.appid],
                        "LaunchOptions",
                        Some(&new_lo),
                    ) {
                        raw = updated;
                        recs.insert(
                            rk,
                            SteamOptionRecord {
                                old: cur_opt,
                                new: new_lo,
                            },
                        );
                        changed_acc = true;
                        total_written += 1;
                    }
                }
            } else if want == Some(false) || recs.contains_key(&rk) {
                if let Some(cur_str) = cur_opt {
                    let target = if let Some(rec) = recs.get(&rk) {
                        if cur_str == rec.new {
                            rec.old.clone()
                        } else if has_wrapper_str(&cur_str) {
                            let stripped = strip_ours_from_lo(&cur_str);
                            if stripped.is_empty() { None } else { Some(stripped) }
                        } else {
                            recs.remove(&rk);
                            continue;
                        }
                    } else if want == Some(false) && has_wrapper_str(&cur_str) {
                        let stripped = strip_ours_from_lo(&cur_str);
                        if stripped.is_empty() { None } else { Some(stripped) }
                    } else {
                        continue;
                    };
                    if let Some(updated) = vdf::edit_vdf_set_value(
                        &raw,
                        &["UserLocalConfigStore", "Software", "Valve", "Steam", "apps", &g.appid],
                        "LaunchOptions",
                        target.as_deref(),
                    ) {
                        raw = updated;
                        recs.remove(&rk);
                        changed_acc = true;
                        total_written += 1;
                    }
                } else {
                    recs.remove(&rk);
                }
            }
        }

        if changed_acc && raw != orig {
            let bdir = store::steam_backups_dir();
            let _ = fs::create_dir_all(&bdir);
            let orig_bak = bdir.join(format!("{acc}-localconfig.original.vdf"));
            if !orig_bak.exists() {
                let _ = fs::write(&orig_bak, &orig);
            }
            let tmp = lc.with_extension("vdf.nfua-games-tmp");
            fs::write(&tmp, &raw).map_err(|e| e.to_string())?;
            fs::rename(&tmp, &lc).map_err(|e| e.to_string())?;
        }
    }
    let _ = store::save_steam_records(&recs);
    Ok(total_written)
}

/// Read Steam shader pre-caching state from `config/config.vdf`.
pub fn shader_precaching_status() -> Value {
    let Some(sroot) = find_steam_root() else {
        return json!({"available": false, "enabled": null, "steam_running": false});
    };
    let cfg = sroot.join("config/config.vdf");
    if !cfg.is_file() {
        return json!({"available": false, "config_path": cfg.to_string_lossy(), "enabled": null, "steam_running": steam_running()});
    }
    let data = vdf::load_vdf(&cfg);
    let Some(steam_blk) = data.get_path(&["InstallConfigStore", "Software", "Valve", "Steam"]) else {
        return json!({"available": false, "config_path": cfg.to_string_lossy(), "enabled": null, "steam_running": steam_running()});
    };
    let mgr = steam_blk.get_path(&["ShaderCacheManager"]);
    let dsc = mgr.and_then(|m| m.get_str("DisableShaderCache"));
    let ebp = mgr.and_then(|m| m.get_str("EnableShaderBackgroundProcessing"));
    let enabled = dsc.map(|s| s.trim() != "1").unwrap_or(true);
    json!({
        "available": true,
        "config_path": cfg.to_string_lossy(),
        "enabled": enabled,
        "disable_shader_cache": dsc,
        "enable_background_processing": ebp,
        "steam_running": steam_running(),
    })
}

/// Probe `nfua-gamemode`, `nfua-presets`, `nfua-overlay` quickly on a background thread.
pub fn probe_links_snapshot() -> LinksSnapshot {
    let run_cmd = |bin: &str, args: &[&str]| -> Option<String> {
        let out = Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if out.status.success() {
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            None
        }
    };

    let has_bin = |bin: &str| -> bool {
        env::var_os("PATH")
            .map(|p| env::split_paths(&p).any(|d| d.join(bin).is_file()))
            .unwrap_or(false)
    };

    let mut snap = LinksSnapshot {
        has_gamemode: has_bin("nfua-gamemode"),
        has_presets: has_bin("nfua-presets"),
        has_overlay: has_bin("nfua-overlay"),
        ..Default::default()
    };

    if snap.has_gamemode {
        if let Some(txt) = run_cmd("nfua-gamemode", &["--status"]) {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                snap.gamemode_on = v.get("on").and_then(Value::as_bool).unwrap_or(false);
            }
        }
        if let Some(txt) = run_cmd("nfua-gamemode", &["--get", "cpu_mode"]) {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                snap.cpu_mode = v
                    .as_str()
                    .or_else(|| {
                        v.get("cpu_mode")
                            .or_else(|| v.get("value"))
                            .and_then(Value::as_str)
                    })
                    .filter(|s| !s.is_empty())
                    .map(String::from);
            }
        }
    }
    if snap.has_presets {
        if let Some(txt) = run_cmd("nfua-presets", &["--list", "--json"]) {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                let arr = v.as_array().or_else(|| v.get("presets").and_then(Value::as_array));
                if let Some(list) = arr {
                    for p in list {
                        if let Some(id) = p.get("id").or_else(|| p.get("name")).and_then(Value::as_str) {
                            let name = p.get("name").and_then(Value::as_str).unwrap_or(id);
                            snap.presets.push(PresetItem {
                                id: id.to_string(),
                                name: name.to_string(),
                            });
                        }
                    }
                }
            }
        }
    }
    if snap.has_overlay {
        if let Some(txt) = run_cmd("nfua-overlay", &["--get", "hud_preset"]) {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                snap.hud = v
                    .as_str()
                    .or_else(|| {
                        v.get("hud_preset")
                            .or_else(|| v.get("value"))
                            .and_then(Value::as_str)
                    })
                    .filter(|s| !s.is_empty())
                    .map(String::from);
            }
        }
    }
    snap
}

#[cfg(test)]
mod launcher_tests {
    use super::*;

    /// A private temp folder per test (never the real HOME).
    fn tmp_roots(tag: &str) -> LauncherRoots {
        let base = env::temp_dir().join(format!("nfua-games-launchers-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        LauncherRoots {
            home: base.clone(),
            config: base.join(".config"),
            data: base.join(".local/share"),
        }
    }

    fn cleanup(r: &LauncherRoots) {
        let _ = fs::remove_dir_all(&r.home);
    }

    /// Shape of the native launcher's `installations.jsonl` (header + state records).
    fn journal(dir: &Path) -> String {
        let d = dir.to_string_lossy();
        [
            r#"{"version":1,"writtenAt":"2026-12-02T23:54:22Z","entries":3}"#.to_string(),
            format!(r#"{{"installationId":"AAA","complete":false,"dir":"{d}","namespace":"fn","itemId":"item1","artifactId":"Fortnite","launchExecutable":"Game/Bin/Boot.exe"}}"#),
            format!(r#"{{"installationId":"AAA","complete":true,"dir":"{d}","namespace":"fn","itemId":"item1","artifactId":"Fortnite","launchExecutable":"Game/Bin/Boot.exe"}}"#),
            r#"{"installationId":"BBB","complete":true,"dir":"/nowhere","namespace":"ns2","itemId":"item2","artifactId":"Gone"}"#.to_string(),
            r#"{"installationId":"BBB","removed":true,"namespace":"ns2","itemId":"item2","artifactId":"Gone"}"#.to_string(),
        ]
        .join("\n")
    }

    #[test]
    fn egl_journal_last_record_wins_and_removed_drops() {
        let v = parse_egl_installations(&journal(Path::new("/g/Fortnite")));
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].key(), "fn:item1:Fortnite");
        assert!(v[0].complete);
        assert_eq!(v[0].dir, "/g/Fortnite");
    }

    #[test]
    fn native_epic_detected_with_title_last_played_and_uri() {
        let r = tmp_roots("epic");
        let egl = r.data.join(EPIC_DATA_DIR);
        let game_dir = r.home.join("Games/Fortnite");
        fs::create_dir_all(egl.join("cache/prod")).unwrap();
        fs::create_dir_all(&game_dir).unwrap();
        fs::write(egl.join("installations.jsonl"), journal(&game_dir)).unwrap();
        fs::write(
            egl.join("cache/prod/catalog-cache.json"),
            r#"{"items":{"item1":{"item":{"id":"item1","title":"Fortnite Test"}}}}"#,
        )
        .unwrap();
        fs::write(
            egl.join("last-played.json"),
            r#"{"acct":{"fn:item1:Fortnite":"2026-12-03T11:26:20.455286167+00:00"}}"#,
        )
        .unwrap();

        let games = scan_epic(&r);
        assert_eq!(games.len(), 1);
        let g = &games[0];
        assert_eq!(g.id, "epic:Fortnite");
        assert_eq!(g.source, "epic");
        assert_eq!(g.source_badge(), "EPIC");
        assert_eq!(g.name, "Fortnite Test");
        assert!(g.installed && g.available && !g.installing);
        assert_eq!(g.last_played, 1_796_297_180);
        assert_eq!(
            g.launch,
            vec![
                "EpicGamesLauncher".to_string(),
                "com.epicgames.launcher://apps/fn:item1:Fortnite?action=launch".to_string()
            ]
        );

        // The user's launcher entry (GPU environment fix) is honoured for launches.
        fs::create_dir_all(r.data.join("applications")).unwrap();
        fs::write(
            r.data.join("applications/epic-games-launcher.desktop"),
            "[Desktop Entry]\nType=Application\nExec=env EGL_LINUX_GL=gpu GDK_GL=gles /usr/bin/EpicGamesLauncher %u\n",
        )
        .unwrap();
        let g = scan_epic(&r).remove(0);
        assert_eq!(
            g.launch,
            vec![
                "env",
                "EGL_LINUX_GL=gpu",
                "GDK_GL=gles",
                "/usr/bin/EpicGamesLauncher",
                "com.epicgames.launcher://apps/fn:item1:Fortnite?action=launch"
            ]
        );
        cleanup(&r);
    }

    #[test]
    fn legacy_epic_item_manifest_detected() {
        let r = tmp_roots("epic-item");
        let m = r.config.join("Epic/EpicGamesLauncher/Data/Manifests");
        fs::create_dir_all(&m).unwrap();
        fs::write(
            m.join("ABC.item"),
            r#"{"DisplayName":"Item Game","AppName":"ItemApp","CatalogNamespace":"ns","CatalogItemId":"cid","InstallLocation":"/nowhere/ItemGame","LaunchExecutable":"Item.exe","InstallSize":42,"bIsIncompleteInstall":false}"#,
        )
        .unwrap();
        let games = scan_epic(&r);
        assert_eq!(games.len(), 1);
        assert_eq!(games[0].name, "Item Game");
        assert_eq!(games[0].appid, "ns:cid:ItemApp");
        assert_eq!(games[0].size, 42);
        assert!(!games[0].available);
        cleanup(&r);
    }

    #[test]
    fn epic_shortcut_exec_maps_to_its_game() {
        let exec = r#""/usr/bin/EpicGamesLauncher" "com.epicgames.launcher://apps/fn:item1:Fortnite?action=launch""#;
        assert_eq!(epic_uri_key(exec).as_deref(), Some("fn:item1:Fortnite"));
        assert_eq!(
            epic_uri_key("EpicGamesLauncher com.epicgames.launcher://apps/fn%3Aitem1%3AFortnite?action=launch&silent=true").as_deref(),
            Some("fn:item1:Fortnite")
        );
        assert_eq!(epic_uri_key("steam steam://rungameid/10"), None);
    }

    #[test]
    fn flatpak_heroic_detected_and_launched_through_flatpak() {
        let r = tmp_roots("heroic");
        let fp = r.home.join(".var/app/com.heroicgameslauncher.hgl/config/heroic/legendaryConfig/legendary");
        fs::create_dir_all(&fp).unwrap();
        fs::write(fp.join("installed.json"), r#"{"abc":{"title":"Flatpak Hero","install_size":7}}"#).unwrap();
        let games = scan_heroic(&r);
        assert_eq!(games.len(), 1);
        assert_eq!(games[0].id, "heroic:abc");
        assert_eq!(games[0].tool_why, "Heroic Launcher (Flatpak)");
        assert_eq!(
            games[0].launch,
            vec!["flatpak", "run", "com.heroicgameslauncher.hgl", "heroic://launch/legendary/abc"]
        );

        // Native comes first, so the same game installed natively keeps the native launch.
        let nat = r.config.join("heroic/legendaryConfig/legendary");
        fs::create_dir_all(&nat).unwrap();
        fs::write(nat.join("installed.json"), r#"{"abc":{"title":"Native Hero"}}"#).unwrap();
        let games = scan_heroic(&r);
        assert_eq!(games.len(), 2);
        assert_eq!(games[0].launch, vec!["heroic", "heroic://launch/legendary/abc"]);
        cleanup(&r);
    }

    #[test]
    fn flatpak_lutris_pga_db_detected_and_launched_through_flatpak() {
        let r = tmp_roots("lutris");
        let data = r.home.join(".var/app/net.lutris.Lutris/data/lutris");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("pga.db"), include_bytes!("../tests/fixtures/lutris-pga.db")).unwrap();
        let games = scan_lutris(&r);
        // 120 rows, row 2 is not installed.
        assert_eq!(games.len(), 119);
        let g = games.iter().find(|g| g.id == "lutris:test-game-1").unwrap();
        assert_eq!(g.name, "Test Game 1");
        assert_eq!(g.tool, "wine");
        assert_eq!(g.tool_why, "Lutris (Flatpak)");
        assert_eq!(g.playtime, 90);
        assert_eq!(g.last_played, 1_700_000_001);
        assert!(!g.available);
        assert_eq!(g.launch, vec!["flatpak", "run", "net.lutris.Lutris", "lutris:rungameid/1"]);
        assert!(!games.iter().any(|g| g.id == "lutris:test-game-2"));
        cleanup(&r);
    }

    #[test]
    fn native_lutris_pga_db_launches_natively() {
        let r = tmp_roots("lutris-native");
        let data = r.data.join("lutris");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("pga.db"), include_bytes!("../tests/fixtures/lutris-pga.db")).unwrap();
        let g = scan_lutris(&r).into_iter().find(|g| g.id == "lutris:test-game-3").unwrap();
        assert_eq!(g.launch, vec!["lutris", "lutris:rungameid/3"]);
        assert_eq!(g.tool_why, "Lutris");
        cleanup(&r);
    }

    #[test]
    fn steam_installed_but_not_started_wording() {
        let mut info = SteamInfo::default();
        assert_eq!(steam_summary_text(&info), "Steam is not installed");
        assert!(empty_library_text(&info, Path::new("/g")).contains("when Steam is installed"));
        info.program_installed = true;
        assert_eq!(steam_summary_text(&info), "Steam is installed — start it once to finish setup");
        let e = empty_library_text(&info, Path::new("/g"));
        assert!(e.contains("Steam is installed — start it once to finish setup"));
        assert!(!e.contains("not installed"));
        info.root = Some(PathBuf::from("/s"));
        assert!(steam_summary_text(&info).starts_with("Steam not running · 0 libraries"));
    }

    #[test]
    fn bare_launcher_menu_entries_are_not_games() {
        let v = |s: &[&str]| s.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert!(is_bare_launcher_entry(&v(&["/usr/bin/EpicGamesLauncher"])));
        assert!(is_bare_launcher_entry(&v(&["env", "EGL_LINUX_GL=gpu", "GDK_GL=gles", "/usr/bin/EpicGamesLauncher"])));
        assert!(is_bare_launcher_entry(&v(&["flatpak", "run", "--branch=stable", "com.heroicgameslauncher.hgl"])));
        assert!(is_bare_launcher_entry(&v(&["lutris"])));
        assert!(!is_bare_launcher_entry(&v(&["/usr/bin/EpicGamesLauncher", "com.epicgames.launcher://apps/a:b:c?action=launch"])));
        assert!(!is_bare_launcher_entry(&v(&["flatpak", "run", "net.lutris.Lutris", "lutris:rungameid/3"])));
        assert!(!is_bare_launcher_entry(&v(&["/opt/game/run.sh"])));
    }

    #[test]
    fn iso8601_parses_utc_seconds() {
        assert_eq!(iso8601_to_unix("1970-01-01T00:00:00Z"), 0);
        assert_eq!(iso8601_to_unix("2026-12-03T11:26:20Z"), 1_796_297_180);
        assert_eq!(iso8601_to_unix("garbage"), 0);
    }
}
