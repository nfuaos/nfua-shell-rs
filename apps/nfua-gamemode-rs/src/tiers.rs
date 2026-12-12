//! Per-app tiers (Freeze / Lower priority / Leave alone), `.desktop` metadata,
//! and systemd user unit cgroup freezer / `CPUWeight=idle` helpers (1:1 port of `tiers.py`).

use nfua_common_rs::i18n;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use crate::sys;

pub const FREEZE: &str = "freeze";
pub const LOWER: &str = "lower";
pub const LEAVE: &str = "leave";
pub const TIERS: &[&str] = &[FREEZE, LOWER, LEAVE];

fn leave_category(cat: &str) -> Option<&'static str> {
    match cat {
        "InstantMessaging" | "Chat" => Some("voice chat / messages"),
        "Telephony" | "VideoConference" => Some("calls"),
        "Audio" | "Music" => Some("sound / music"),
        "Player" => Some("media player"),
        "Recorder" => Some("recording"),
        "FileTransfer" | "P2P" => Some("downloads"),
        _ => None,
    }
}

fn leave_name(name: &str) -> Option<&'static str> {
    match name {
        "discord" | "vesktop" | "webcord" | "teamspeak" | "ts3client" | "mumble"
        | "telegram-desktop" | "signal-desktop" => Some("voice chat / messages"),
        "zoom" | "skypeforlinux" => Some("calls"),
        "spotify" | "rhythmbox" | "strawberry" | "audacious" | "clementine" | "lollypop" => {
            Some("sound / music")
        }
        "vlc" | "mpv" | "smplayer" | "celluloid" => Some("media player"),
        "obs" | "com.obsproject.studio" | "simplescreenrecorder" => Some("recording"),
        "qbittorrent" | "transmission-gtk" | "transmission-qt" | "deluge" | "ktorrent"
        | "fragments" => Some("downloads"),
        _ => None,
    }
}

#[derive(Debug, Clone, Default)]
pub struct AppMeta {
    pub name: String,
    pub icon: String,
    pub desktop_id: String,
}

#[derive(Debug, Clone)]
struct DesktopInfo {
    name: String,
    icon: String,
    desktop_id: String,
    prio: (u8, u8),
}

#[derive(Debug, Clone, Default)]
pub struct DesktopIndex {
    cat_map: HashMap<String, BTreeSet<String>>,
    meta_map: HashMap<String, DesktopInfo>,
}

static DESKTOP_CACHE: Mutex<Option<(Vec<PathBuf>, DesktopIndex)>> = Mutex::new(None);

pub fn desktop_index_cached() -> DesktopIndex {
    let dirs = app_dirs();
    // A panic during an earlier build only poisons the cache, never this caller.
    let mut guard = DESKTOP_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((ref cached_dirs, ref idx)) = *guard {
        if *cached_dirs == dirs {
            return idx.clone();
        }
    }
    let idx = DesktopIndex::build();
    *guard = Some((dirs, idx.clone()));
    idx
}

fn app_dirs() -> Vec<PathBuf> {
    let home = env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(sys::passwd_home);
    let data_home = env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("share"));
    let mut dirs = vec![data_home.join("applications")];
    let data_dirs = env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for d in data_dirs.split(':') {
        if !d.is_empty() {
            dirs.push(PathBuf::from(d).join("applications"));
        }
    }
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    dirs.push(home.join(".local/share/flatpak/exports/share/applications"));
    dirs
}

struct DesktopKeys {
    categories: String,
    startupwmclass: String,
    exec: String,
    name: String,
    icon: String,
    nodisplay: String,
    hidden: String,
}

fn parse_desktop(text: &str) -> DesktopKeys {
    let mut keys = DesktopKeys {
        categories: String::new(),
        startupwmclass: String::new(),
        exec: String::new(),
        name: String::new(),
        icon: String::new(),
        nodisplay: String::new(),
        hidden: String::new(),
    };
    let mut in_main = false;
    for line in text.lines() {
        if line.starts_with('[') {
            in_main = line.trim() == "[Desktop Entry]";
            continue;
        }
        if !in_main {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match kl.as_str() {
                "categories" if keys.categories.is_empty() => keys.categories = val.to_string(),
                "startupwmclass" if keys.startupwmclass.is_empty() => {
                    keys.startupwmclass = val.to_string()
                }
                "exec" if keys.exec.is_empty() => keys.exec = val.to_string(),
                "name" if keys.name.is_empty() => keys.name = val.to_string(),
                "icon" if keys.icon.is_empty() => keys.icon = val.to_string(),
                "nodisplay" if keys.nodisplay.is_empty() => keys.nodisplay = val.to_string(),
                "hidden" if keys.hidden.is_empty() => keys.hidden = val.to_string(),
                _ => {}
            }
        }
    }
    keys
}

impl DesktopIndex {
    pub fn build() -> Self {
        let mut idx = Self::default();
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
                let Ok(bytes) = fs::read(dir.join(&n)) else {
                    continue;
                };
                let text = String::from_utf8_lossy(&bytes);
                let keys = parse_desktop(&text);
                if keys.hidden.eq_ignore_ascii_case("true") {
                    continue;
                }
                let cats: BTreeSet<String> = keys
                    .categories
                    .split(';')
                    .filter(|c| !c.is_empty())
                    .map(|c| c.to_string())
                    .collect();
                let stem_raw = &n[..n.len() - 8];
                let stem = stem_raw.to_ascii_lowercase();
                let mut ids = vec![stem.clone()];
                if !keys.startupwmclass.is_empty() {
                    ids.push(keys.startupwmclass.to_ascii_lowercase());
                }
                if let Some(prog) = keys.exec.split_whitespace().next() {
                    if !prog.contains('=') {
                        let bn = Path::new(prog)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .trim_matches('"')
                            .to_ascii_lowercase();
                        if !bn.is_empty()
                            && !matches!(
                                bn.as_str(),
                                "env" | "sh" | "bash" | "python" | "python3" | "flatpak"
                            )
                        {
                            ids.push(bn);
                        }
                    }
                }
                if !cats.is_empty() {
                    for id in &ids {
                        idx.cat_map.entry(id.clone()).or_default().extend(cats.iter().cloned());
                    }
                }
                let no_disp = keys.nodisplay.eq_ignore_ascii_case("true");
                let is_local_alias = stem.starts_with("net.local.");
                let score = (if !no_disp { 0 } else { 2 }) + (if is_local_alias { 1 } else { 0 });
                if !keys.name.is_empty() || !keys.icon.is_empty() {
                    for (pos, id) in ids.iter().enumerate() {
                        let prio = (score, if pos < 2 { 0 } else { 1 });
                        let replace = idx
                            .meta_map
                            .get(id)
                            .map(|prev| prio < prev.prio)
                            .unwrap_or(true);
                        if replace {
                            idx.meta_map.insert(
                                id.clone(),
                                DesktopInfo {
                                    name: keys.name.clone(),
                                    icon: keys.icon.clone(),
                                    desktop_id: stem_raw.to_string(),
                                    prio,
                                },
                            );
                        }
                    }
                }
            }
        }
        idx
    }

    pub fn app_meta(&self, names: &[String]) -> AppMeta {
        for n in names {
            if n.is_empty() {
                continue;
            }
            if let Some(m) = self.meta_map.get(&n.to_ascii_lowercase()) {
                return AppMeta {
                    name: m.name.clone(),
                    icon: m.icon.clone(),
                    desktop_id: m.desktop_id.clone(),
                };
            }
        }
        AppMeta::default()
    }

    pub fn category(&self, names: &[String]) -> String {
        let lowers: Vec<String> = names
            .iter()
            .filter(|n| !n.is_empty())
            .map(|n| n.to_ascii_lowercase())
            .collect();
        for n in &lowers {
            if let Some(why) = leave_name(n) {
                return i18n::tr(why).to_string();
            }
        }
        for n in &lowers {
            if let Some(cats) = self.cat_map.get(n) {
                for c in cats {
                    if let Some(why) = leave_category(c) {
                        return i18n::tr(why).to_string();
                    }
                }
            }
        }
        String::new()
    }
}

#[cfg(test)]
pub fn default_tier_with(idx: &DesktopIndex, names: &[String]) -> &'static str {
    if !idx.category(names).is_empty() {
        LEAVE
    } else {
        LOWER
    }
}

pub fn chosen_tier<'a>(app_key: &str, default_tier: &'a str, settings: &'a Value) -> &'a str {
    if let Some(t) = settings
        .get("tiers")
        .and_then(|v| v.get(app_key))
        .and_then(Value::as_str)
    {
        if TIERS.contains(&t) {
            return t;
        }
    }
    default_tier
}

// ------------------------------------------------------------------ units (cgroups)

fn fake_cgroups() -> Option<BTreeMap<u32, String>> {
    if env::var("NFUA_GAMEMODE_TEST_ROOT")
        .map(|v| v.is_empty())
        .unwrap_or(true)
    {
        return None;
    }
    let path = env::var("NFUA_GAMEMODE_FAKE_CGROUPS").unwrap_or_default();
    if path.is_empty() {
        return Some(BTreeMap::new());
    }
    let Ok(raw) = fs::read_to_string(&path) else {
        return Some(BTreeMap::new());
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
        return Some(BTreeMap::new());
    };
    let mut out = BTreeMap::new();
    for (k, v) in map {
        if let (Ok(pid), Some(s)) = (k.parse::<u32>(), v.as_str()) {
            out.insert(pid, s.to_string());
        }
    }
    Some(out)
}

pub fn cgroup_of(pid: u32) -> String {
    if let Some(fake) = fake_cgroups() {
        return fake.get(&pid).cloned().unwrap_or_default();
    }
    if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/cgroup")) {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("0::") {
                return rest.trim().to_string();
            }
        }
    }
    String::new()
}

pub fn unit_of(pid: u32, uid: Option<u32>) -> String {
    let uid = uid.unwrap_or_else(sys::real_uid);
    let cg = cgroup_of(pid);
    let mark = format!("/user@{uid}.service/");
    if !cg.contains(&mark) {
        return String::new();
    }
    let last = cg.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if (!last.ends_with(".scope") && !last.ends_with(".service")) || last == "init.scope" {
        return String::new();
    }
    if !cg.contains("/app.slice/") && !cg.contains("/background.slice/") {
        return String::new();
    }
    last.to_string()
}

pub fn own_unit(app_pids: &BTreeSet<u32>, all_pids: &[u32]) -> String {
    let mut units = BTreeSet::new();
    for &p in app_pids {
        units.insert(unit_of(p, None));
    }
    if units.len() != 1 {
        return String::new();
    }
    let unit = units.into_iter().next().unwrap_or_default();
    if unit.is_empty() {
        return String::new();
    }
    for &p in all_pids {
        if !app_pids.contains(&p) && unit_of(p, None) == unit {
            return String::new();
        }
    }
    unit
}

fn systemctl(args: &[&str]) -> (i32, String) {
    let out = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    match out {
        Ok(o) => (
            o.status.code().unwrap_or(1),
            String::from_utf8_lossy(&o.stdout).trim().to_string(),
        ),
        Err(e) => (1, e.to_string()),
    }
}

pub fn freeze_unit(unit: &str) -> bool {
    systemctl(&["freeze", unit]).0 == 0
}

pub fn thaw_unit(unit: &str) -> usize {
    usize::from(systemctl(&["thaw", unit]).0 == 0)
}

pub fn weight_of(unit: &str) -> Option<String> {
    let (rc, out) = systemctl(&["show", "-p", "CPUWeight", "--value", unit]);
    if rc == 0 { Some(out) } else { None }
}

pub fn set_weight(unit: &str, value: &str) -> bool {
    let prop = format!("CPUWeight={value}");
    systemctl(&["set-property", "--runtime", unit, &prop]).0 == 0
}
