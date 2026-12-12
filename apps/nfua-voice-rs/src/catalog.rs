//! Application catalog: `.desktop` entries, Steam manifests, built-in & shell aliases,
//! user `aliases.conf`, Settings pages, and exact `difflib`-compatible fuzzy matching
//! mirroring `nfua-voice/catalog.py`.

use crate::wire;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const GENERIC_EXEC: &[&str] = &[
    "python",
    "python3",
    "sh",
    "bash",
    "env",
    "java",
    "wine",
    "steam",
    "xdg-open",
    "exo-open",
    "gio",
    "gtk-launch",
    "flatpak",
    "snap",
    "nohup",
    "setsid",
    "systemd-run",
    "dbus-launch",
    "electron",
    "node",
    "perl",
    "ruby",
    "mono",
    "pkexec",
    "sudo",
];

fn number_word_digit(w: &str) -> Option<&'static str> {
    match w {
        "zero" => Some("0"),
        "one" => Some("1"),
        "two" => Some("2"),
        "three" => Some("3"),
        "four" => Some("4"),
        "five" => Some("5"),
        "six" => Some("6"),
        "seven" => Some("7"),
        "eight" => Some("8"),
        "nine" => Some("9"),
        "ten" => Some("10"),
        "eleven" => Some("11"),
        "twelve" => Some("12"),
        _ => None,
    }
}

pub const BUILTIN_ALIASES: &[(&str, &str)] = &[
    ("chrome", "google-chrome"),
    ("google chrome", "google-chrome"),
    ("browser", "google-chrome"),
    ("web browser", "google-chrome"),
    ("internet", "google-chrome"),
    ("terminal", "nfua-terminal"),
    ("console", "nfua-terminal"),
    ("command prompt", "nfua-terminal"),
    ("cmd", "nfua-terminal"),
    ("shell", "nfua-terminal"),
    ("steam", "steam"),
    ("torrent", "org.qbittorrent.qBittorrent"),
    ("torrents", "org.qbittorrent.qBittorrent"),
    ("q bittorrent", "org.qbittorrent.qBittorrent"),
    ("qbittorrent", "org.qbittorrent.qBittorrent"),
    ("parsec", "parsecd"),
    ("davinci", "com.blackmagicdesign.resolve"),
    ("resolve", "com.blackmagicdesign.resolve"),
    ("davinci resolve", "com.blackmagicdesign.resolve"),
];

pub const SHELL_ALIASES: &[(&str, &str)] = &[
    ("paint", "nfua-paint"),
    ("explorer", "nfua-explorer"),
    ("file explorer", "nfua-explorer"),
    ("files", "nfua-explorer"),
    ("file manager", "nfua-explorer"),
    ("this pc", "nfua-explorer:this-pc"),
    ("my computer", "nfua-explorer:this-pc"),
    ("task manager", "nfua-taskmgr"),
    ("settings", "nfua-settings"),
    ("control panel", "nfua-settings"),
    ("calculator", "nfua-calc"),
    ("calc", "nfua-calc"),
    ("notepad", "nfua-notepad"),
    ("text editor", "nfua-notepad"),
    ("commander", "nfua-commander"),
    ("nfua commander", "nfua-commander"),
    ("run", "nfua-run"),
    ("run box", "nfua-run"),
    ("run dialog", "nfua-run"),
    ("snipping tool", "snip"),
    ("snip", "snip"),
    ("notification center", "nfua-actioncenter"),
    ("notifications", "nfua-actioncenter"),
    ("clipboard", "nfua-clipboard"),
    ("clipboard history", "nfua-clipboard"),
    ("start menu", "nfua-startmenu"),
    ("start", "nfua-startmenu"),
    ("photos", "nfua-photoviewer"),
    ("photo viewer", "nfua-photoviewer"),
    ("regedit", "nfua-regedit"),
    ("registry", "nfua-regedit"),
    ("registry editor", "nfua-regedit"),
    ("services", "nfua-services"),
    ("event viewer", "nfua-eventviewer"),
    ("device manager", "nfua-devmgr"),
    ("disk management", "nfua-diskmgmt"),
    ("computer management", "nfua-compmgmt"),
    ("task scheduler", "nfua-tasksched"),
    ("sound", "nfua-sound"),
    ("sound settings", "nfua-sound"),
    ("installed programs", "nfua-programs"),
    ("fonts", "nfua-fontmgr"),
    ("firewall", "nfua-firewall"),
    ("system information", "nfua-msinfo"),
    ("power options", "nfua-power"),
    ("user accounts", "nfua-accounts"),
    ("system properties", "nfua-sysprop"),
    ("search", "nfua-search"),
];

/// Returns true if `haystack` contains a blocked dangerous desktop entry token
/// (matches `catalog.BLOCK` in Python, with whole-word guards for `halt`/`kill`/`rm`/`format`).
pub fn is_blocked(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    const SUBSTRINGS: &[&str] = &[
        "shutdown",
        "shut down",
        "poweroff",
        "power off",
        "reboot",
        "restart-pc",
        "logout",
        "log out",
        "logoff",
        "log off",
        "signout",
        "sign out",
        "suspend",
        "hibernate",
        "uninstall",
        "screen-off",
        "paste-rotation",
        "brightness-toggle",
        "display-fix",
        "install.py",
    ];
    if SUBSTRINGS.iter().any(|s| low.contains(s)) {
        return true;
    }
    const WHOLE_WORDS: &[&str] = &[
        "halt", "kill", "xkill", "killall", "xkillall", "rm", "format", "sleep", "restart",
    ];
    // Split on non-word ASCII characters (Python `\b` checks `[a-z0-9_]`)
    for token in low.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if WHOLE_WORDS.contains(&token) {
            return true;
        }
    }
    false
}

/// Normalize spoken/display name: lower-case, strip marks/quotes, `&` -> `and`,
/// split letter/digit boundaries (`cs2` -> `cs 2`), number words -> digits.
pub fn norm(s: &str) -> String {
    let mut pre = String::with_capacity(s.len() + 8);
    for ch in s.to_lowercase().chars() {
        match ch {
            '®' | '™' | '©' | '\'' | '’' => {}
            '&' => pre.push_str(" and "),
            c if c.is_ascii_alphanumeric() => pre.push(c),
            _ => pre.push(' '),
        }
    }
    // Split letter<->digit boundaries
    let mut split_ld = String::with_capacity(pre.len() + 8);
    let mut prev: Option<char> = None;
    for ch in pre.chars() {
        if let Some(p) = prev {
            let boundary = (p.is_ascii_alphabetic() && ch.is_ascii_digit())
                || (p.is_ascii_digit() && ch.is_ascii_alphabetic());
            if boundary {
                split_ld.push(' ');
            }
        }
        split_ld.push(ch);
        prev = Some(ch);
    }
    split_ld
        .split_whitespace()
        .map(|w| number_word_digit(w).unwrap_or(w))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn squash(s: &str) -> String {
    s.chars().filter(|&c| c != ' ').collect()
}

/// Exact equivalent of Python's `difflib.SequenceMatcher(None, a, b).ratio()`.
pub fn sequence_matcher_ratio(a_str: &str, b_str: &str) -> f64 {
    let a: Vec<char> = a_str.chars().collect();
    let b: Vec<char> = b_str.chars().collect();
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }

    fn find_longest_match(
        a: &[char],
        b: &[char],
        alo: usize,
        ahi: usize,
        blo: usize,
        bhi: usize,
    ) -> (usize, usize, usize) {
        let mut best_i = alo;
        let mut best_j = blo;
        let mut best_size = 0usize;
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for (i, &ca) in a.iter().enumerate().take(ahi).skip(alo) {
            let mut new_j2len: HashMap<usize, usize> = HashMap::new();
            for (j, &cb) in b.iter().enumerate().take(bhi).skip(blo) {
                if ca == cb {
                    let k = j2len.get(&j.wrapping_sub(1)).copied().unwrap_or(0) + 1;
                    new_j2len.insert(j, k);
                    if k > best_size {
                        best_i = i + 1 - k;
                        best_j = j + 1 - k;
                        best_size = k;
                    }
                }
            }
            j2len = new_j2len;
        }
        (best_i, best_j, best_size)
    }

    let mut queue = vec![(0usize, a.len(), 0usize, b.len())];
    let mut matches = 0usize;
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = find_longest_match(&a, &b, alo, ahi, blo, bhi);
        if k > 0 {
            matches += k;
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    (2.0 * matches as f64) / (total as f64)
}

#[derive(Debug, Clone)]
pub struct App {
    pub id: String,
    pub name: String,
    pub exec_argv: Vec<String>,
    pub path: String,
    pub generic: String,
    pub keywords: Vec<String>,
    pub wm_class: String,
    pub hidden: bool,
    pub steam_id: String,
    pub aliases: Vec<String>,
}

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        exec_argv: Vec<String>,
        path: impl Into<String>,
        generic: impl Into<String>,
        keywords: Vec<String>,
        wm_class: impl Into<String>,
        hidden: bool,
        steam_id: impl Into<String>,
    ) -> Self {
        let cleaned = name
            .into()
            .replace(['®', '™'], "")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        Self {
            id: id.into(),
            name: cleaned,
            exec_argv,
            path: path.into(),
            generic: generic.into(),
            keywords,
            wm_class: wm_class.into(),
            hidden,
            steam_id: steam_id.into(),
            aliases: Vec::new(),
        }
    }

    pub fn launch_argv(&self) -> Vec<String> {
        if !self.path.is_empty() {
            vec!["gio".into(), "launch".into(), self.path.clone()]
        } else {
            self.exec_argv.clone()
        }
    }

    pub fn spoken_names(&self) -> Vec<(String, i32)> {
        let mut out = Vec::new();
        for a in &self.aliases {
            let n = norm(a);
            if !n.is_empty() {
                out.push((n, 101));
            }
        }
        let n = norm(&self.name);
        if !n.is_empty() {
            out.push((n, 100));
        }
        if !self.generic.is_empty() {
            let g = norm(&self.generic);
            if !g.is_empty() {
                out.push((g, 80));
            }
        }
        for k in &self.keywords {
            let kn = norm(k);
            if !kn.is_empty() {
                out.push((kn, 70));
            }
        }
        out
    }

    /// Clean display label: strip `(...)`, leading `open/launch/toggle/start `, trailing ` app`.
    pub fn label(&self) -> String {
        // Strip parenthesized segments
        let mut no_paren = String::with_capacity(self.name.len());
        let mut depth = 0u32;
        for ch in self.name.chars() {
            if ch == '(' {
                depth += 1;
            } else if ch == ')' && depth > 0 {
                depth -= 1;
            } else if depth == 0 {
                no_paren.push(ch);
            }
        }
        let mut t = no_paren.split_whitespace().collect::<Vec<_>>().join(" ");
        let low = t.to_ascii_lowercase();
        for prefix in &["open ", "launch ", "toggle ", "start "] {
            if low.starts_with(prefix) {
                t = t[prefix.len()..].trim().to_string();
                break;
            }
        }
        if t.to_ascii_lowercase().ends_with(" app") {
            let new_len = t.len() - 4;
            t = t[..new_len].trim().to_string();
        }
        if t.is_empty() {
            self.name.clone()
        } else {
            t
        }
    }

    pub fn wm_keys(&self) -> HashSet<String> {
        let mut keys = HashSet::new();
        if !self.wm_class.is_empty() {
            keys.insert(self.wm_class.to_ascii_lowercase());
        }
        if !self.steam_id.is_empty() {
            keys.insert(format!("steam_app_{}", self.steam_id));
            return keys;
        }
        let web_app: Vec<&String> = self
            .exec_argv
            .iter()
            .filter(|a| a.starts_with("--app-id=") || a.starts_with("--app="))
            .collect();
        if !web_app.is_empty() {
            for a in web_app {
                if let Some(id) = a.strip_prefix("--app-id=") {
                    keys.insert(format!("crx_{}", id.to_ascii_lowercase()));
                }
            }
            return keys.into_iter().filter(|k| k.len() >= 3).collect();
        }
        if !self.wm_class.is_empty() {
            return keys.into_iter().filter(|k| k.len() >= 3).collect();
        }
        let stem = self.id.to_ascii_lowercase();
        if let Some((_, tail)) = stem.rsplit_once('.') {
            keys.insert(tail.to_string());
        }
        keys.insert(stem);
        if let Some(first) = self.exec_argv.first() {
            let prog = Path::new(first)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !GENERIC_EXEC.contains(&prog.as_str()) && !prog.starts_with("python") {
                keys.insert(prog);
            } else if prog.starts_with("python") {
                if let Some(arg1) = self.exec_argv.get(1) {
                    if arg1.ends_with(".py") {
                        if let Some(dir) = Path::new(arg1)
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|s| s.to_str())
                        {
                            keys.insert(dir.to_ascii_lowercase());
                        }
                    }
                }
            }
        }
        keys.into_iter().filter(|k| k.len() >= 3).collect()
    }
}

/// Split a desktop `Exec=` string per Desktop Entry spec, removing `%f/%U/...` field codes.
pub fn unescape_exec(value: &str) -> Vec<String> {
    let mut argv = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut esc = false;
    let mut have = false;
    for ch in value.chars() {
        if esc {
            cur.push(ch);
            esc = false;
        } else if ch == '\\' {
            esc = true;
        } else if ch == '"' {
            quoted = !quoted;
            have = true;
        } else if ch.is_whitespace() && !quoted {
            if !cur.is_empty() || have {
                argv.push(std::mem::take(&mut cur));
            }
            have = false;
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() || have {
        argv.push(cur);
    }
    argv.into_iter()
        .filter(|a| !(a.len() == 2 && a.starts_with('%') && a.as_bytes()[1].is_ascii_alphabetic()))
        .map(|a| a.replace("%%", "%"))
        .collect()
}

pub fn read_desktop_file(path: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(raw) = fs::read_to_string(path) else {
        return out;
    };
    let mut inside = false;
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]";
            continue;
        }
        if inside {
            if let Some((k, v)) = line.split_once('=') {
                let k = k.trim();
                if !k.contains('[') {
                    out.insert(k.to_string(), v.trim().to_string());
                }
            }
        }
    }
    out
}

fn shown_in_xfce(d: &HashMap<String, String>) -> bool {
    let only: Vec<&str> = d
        .get("OnlyShowIn")
        .map(|s| s.split(';').filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();
    let nots: Vec<&str> = d
        .get("NotShowIn")
        .map(|s| s.split(';').filter(|x| !x.is_empty()).collect())
        .unwrap_or_default();
    if !only.is_empty() && !only.contains(&"XFCE") {
        return false;
    }
    !nots.contains(&"XFCE")
}

fn extract_steam_rungameid(exec: &str) -> String {
    let needle = "steam://rungameid/";
    let Some(idx) = exec.find(needle) else {
        return String::new();
    };
    exec[idx + needle.len()..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect()
}

fn app_from_desktop(path: &Path, did: &str) -> Option<App> {
    let d = read_desktop_file(path);
    let typ = d.get("Type").map(String::as_str).unwrap_or("Application");
    if typ != "Application"
        || d.get("Hidden")
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    {
        return None;
    }
    let name = d.get("Name").filter(|s| !s.is_empty())?;
    let exec = d.get("Exec").filter(|s| !s.is_empty())?;
    if !shown_in_xfce(&d) {
        return None;
    }
    if is_blocked(did) || is_blocked(name) || is_blocked(exec) {
        return None;
    }
    let argv = unescape_exec(exec);
    if argv.is_empty() {
        return None;
    }
    let steam_id = extract_steam_rungameid(exec);
    let keywords = d
        .get("Keywords")
        .map(|s| {
            s.split(';')
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let hidden = d
        .get("NoDisplay")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    Some(App::new(
        did,
        name.clone(),
        argv,
        path.to_string_lossy().into_owned(),
        d.get("GenericName").cloned().unwrap_or_default(),
        keywords,
        d.get("StartupWMClass").cloned().unwrap_or_default(),
        hidden,
        steam_id,
    ))
}

fn data_dirs() -> Vec<PathBuf> {
    if let Some(env_dirs) = wire::env_var("DATA_DIRS") {
        return env_dirs
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
    }
    let home = wire::home_dir();
    let home_data = env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let mut dirs = vec![home_data];
    let xdg_dirs =
        env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for d in xdg_dirs.split(':').filter(|s| !s.is_empty()) {
        dirs.push(PathBuf::from(d));
    }
    dirs.push(home.join(".local/share/flatpak/exports/share"));
    dirs.push(PathBuf::from("/var/lib/flatpak/exports/share"));
    dirs.push(PathBuf::from("/var/lib/snapd/desktop"));

    let mut out = Vec::new();
    for d in dirs {
        if !out.contains(&d) {
            out.push(d);
        }
    }
    out
}

fn walk_desktop_files(_root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() {
            walk_desktop_files(_root, &p, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some("desktop") {
            out.push(p);
        }
    }
}

fn steam_libraries() -> Vec<PathBuf> {
    if let Some(env_libs) = wire::env_var("STEAM_LIBS") {
        return env_libs
            .split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect();
    }
    let home = wire::home_dir();
    let mut out = Vec::new();
    for vdf in &[
        home.join(".steam/steam/steamapps/libraryfolders.vdf"),
        home.join(".local/share/Steam/steamapps/libraryfolders.vdf"),
    ] {
        if let Ok(text) = fs::read_to_string(vdf) {
            for line in text.lines() {
                if let Some(val) = vdf_field_value(line, "path") {
                    let p = PathBuf::from(val);
                    if !out.contains(&p) {
                        out.push(p);
                    }
                }
            }
        }
    }
    out
}

fn vdf_field_value(line: &str, key: &str) -> Option<String> {
    let mut parts = Vec::new();
    let mut in_q = false;
    let mut cur = String::new();
    for ch in line.chars() {
        if ch == '"' {
            if in_q {
                parts.push(std::mem::take(&mut cur));
                in_q = false;
            } else {
                in_q = true;
            }
        } else if in_q {
            cur.push(ch);
        }
    }
    if parts.len() >= 2 && parts[0].eq_ignore_ascii_case(key) {
        Some(parts[1].clone())
    } else {
        None
    }
}

fn is_steam_tool(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    ["proton", "steam linux runtime", "steamworks", "redistributable", "steamvr"]
        .iter()
        .any(|k| low.contains(k))
}

fn steam_games() -> BTreeMap<String, String> {
    let mut games = BTreeMap::new();
    for lib in steam_libraries() {
        let dir = lib.join("steamapps");
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let fname = ent.file_name();
            let fstr = fname.to_string_lossy();
            if !(fstr.starts_with("appmanifest_") && fstr.ends_with(".acf")) {
                continue;
            }
            let Ok(text) = fs::read_to_string(ent.path()) else {
                continue;
            };
            let mut appid = None;
            let mut name = None;
            for line in text.lines() {
                if appid.is_none() {
                    if let Some(v) = vdf_field_value(line, "appid") {
                        if !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()) {
                            appid = Some(v);
                        }
                    }
                }
                if name.is_none() {
                    if let Some(v) = vdf_field_value(line, "name") {
                        if !v.is_empty() {
                            name = Some(v);
                        }
                    }
                }
            }
            if let (Some(aid), Some(nm)) = (appid, name) {
                if !is_steam_tool(&nm) {
                    games.insert(aid, nm);
                }
            }
        }
    }
    games
}

pub fn read_aliases(path: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(raw) = fs::read_to_string(path) else {
        return out;
    };
    for line in raw.lines() {
        let body = line.split('#').next().unwrap_or("").trim();
        if let Some((k, v)) = body.split_once('=') {
            let kn = norm(k);
            let vt = v.trim();
            if !kn.is_empty() && !vt.is_empty() {
                out.insert(kn, vt.to_string());
            }
        }
    }
    out
}

fn exec_names(app: &App) -> HashSet<String> {
    let mut set = HashSet::new();
    let Some(first) = app.exec_argv.first() else {
        return set;
    };
    let prog = Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if prog.starts_with("python") {
        if let Some(arg1) = app.exec_argv.get(1) {
            if arg1.ends_with(".py") {
                if let Some(dir) = Path::new(arg1)
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                {
                    set.insert(dir.to_string());
                    return set;
                }
            }
        }
    }
    if !prog.is_empty() {
        set.insert(prog.to_string());
    }
    set
}

/// Find the shell app for a `SHELL_ALIASES` target (`"nfua-paint"` or `"nfua-explorer:this-pc"`).
pub fn shell_entry<'a>(
    target: &str,
    by_id: &HashMap<String, usize>,
    apps: &'a [App],
) -> Option<&'a App> {
    let (new, entry) = match target.split_once(':') {
        Some((a, b)) => (a, Some(b)),
        None => (target, None),
    };
    let mut found: Vec<&App> = Vec::new();
    let stem = match entry {
        Some(e) => format!("{new}-{e}"),
        None => new.to_string(),
    };
    for did in [stem.clone(), format!("net.local.{stem}")] {
        if let Some(&idx) = by_id.get(&did) {
            found.push(&apps[idx]);
        }
    }
    if found.is_empty() && entry.is_none() {
        for a in apps {
            if exec_names(a).contains(new) {
                found.push(a);
            }
        }
    }
    if let Some(shown) = found.iter().copied().find(|a| !a.hidden) {
        return Some(shown);
    }
    found.first().copied()
}

#[derive(Debug, Clone)]
pub struct SettingsPage {
    pub name: String,
    pub title: String,
    pub aliases: Vec<String>,
}

pub fn read_settings_pages() -> Vec<SettingsPage> {
    let raw = if let Some(given) = wire::env_var("SETTINGS_PAGES").filter(|s| !s.is_empty()) {
        fs::read_to_string(given).ok()
    } else if let Some(cmd) = wire::find_command("nfua-settings") {
        Command::new(cmd)
            .args(["--list-pages", "--json"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    } else {
        None
    };
    let Some(raw) = raw else {
        return Vec::new();
    };
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(name) = obj.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            continue;
        };
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let aliases = obj
            .get("aliases")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        out.push(SettingsPage {
            name: name.to_string(),
            title,
            aliases,
        });
    }
    out
}

#[derive(Debug, Clone)]
pub struct Catalog {
    pub apps: Vec<App>,
    pub by_id: HashMap<String, usize>,
    pub targets: HashMap<String, String>,
    pages: Option<Vec<SettingsPage>>,
}

impl Catalog {
    pub fn from_apps(apps: Vec<App>, aliases: &BTreeMap<String, String>) -> Self {
        let mut by_id = HashMap::new();
        for (i, a) in apps.iter().enumerate() {
            by_id.insert(a.id.clone(), i);
        }
        let mut cat = Self {
            apps,
            by_id,
            targets: HashMap::new(),
            pages: None,
        };
        cat.add_aliases(aliases);
        cat
    }

    pub fn add_aliases(&mut self, aliases: &BTreeMap<String, String>) {
        for (spoken_raw, target) in aliases {
            let spoken = norm(spoken_raw);
            if spoken.is_empty() {
                continue;
            }
            if target.starts_with("url:") || target.starts_with("folder:") {
                self.targets.insert(spoken, target.clone());
            } else {
                let id = target.strip_suffix(".desktop").unwrap_or(target);
                if let Some(&idx) = self.by_id.get(id) {
                    if !self.apps[idx].aliases.contains(&spoken) {
                        self.apps[idx].aliases.push(spoken);
                    }
                }
            }
        }
    }

    pub fn load(alias_file: Option<&Path>) -> Self {
        let mut apps = Vec::new();
        let mut seen = HashSet::new();
        for base in data_dirs() {
            let root = base.join("applications");
            if !root.is_dir() {
                continue;
            }
            let mut files = Vec::new();
            walk_desktop_files(&root, &root, &mut files);
            files.sort();
            for path in files {
                let Ok(rel) = path.strip_prefix(&root) else {
                    continue;
                };
                let rel_s = rel.to_string_lossy();
                let Some(stem) = rel_s.strip_suffix(".desktop") else {
                    continue;
                };
                let did = stem.replace('/', "-");
                if !seen.insert(did.clone()) {
                    continue;
                }
                if let Some(app) = app_from_desktop(&path, &did) {
                    apps.push(app);
                }
            }
        }
        let have_steam: HashSet<String> = apps
            .iter()
            .filter(|a| !a.steam_id.is_empty())
            .map(|a| a.steam_id.clone())
            .collect();
        for (aid, name) in steam_games() {
            if !have_steam.contains(&aid) {
                apps.push(App::new(
                    format!("steam:{aid}"),
                    name,
                    vec!["steam".into(), format!("steam://rungameid/{aid}")],
                    "",
                    "",
                    Vec::new(),
                    "",
                    false,
                    aid,
                ));
            }
        }
        let mut cat = Self::from_apps(apps, &BTreeMap::new());
        let mut aliases = BTreeMap::new();
        for &(k, v) in BUILTIN_ALIASES {
            aliases.insert(norm(k), v.to_string());
        }
        for &(spoken, target) in SHELL_ALIASES {
            if let Some(app) = shell_entry(target, &cat.by_id, &cat.apps) {
                aliases.insert(norm(spoken), app.id.clone());
            }
        }
        let default_alias = wire::config_dir().join("aliases.conf");
        let afile = alias_file.unwrap_or(&default_alias);
        for (spoken, target) in read_aliases(afile) {
            if target.starts_with("url:") || target.starts_with("folder:") {
                cat.targets.insert(spoken, target);
            } else {
                aliases.insert(spoken, target);
            }
        }
        cat.add_aliases(&aliases);
        cat
    }

    pub fn app_by_id(&self, id: &str) -> Option<&App> {
        self.by_id.get(id).map(|&i| &self.apps[i])
    }

    /// Score how well `spoken` fits `name` (0..=100), exact 1:1 with `Catalog.score`.
    pub fn score(spoken: &str, name: &str) -> i32 {
        if spoken.is_empty() || name.is_empty() {
            return 0;
        }
        if spoken == name {
            return 100;
        }
        let sq_s = squash(spoken);
        let sq_n = squash(name);
        if sq_s == sq_n {
            return 97;
        }
        let sw: Vec<&str> = spoken.split_whitespace().collect();
        let nw: Vec<&str> = name.split_whitespace().collect();
        if nw.len() >= sw.len() && nw[..sw.len()] == sw[..] {
            return if sw.len() * 2 >= nw.len() { 90 } else { 84 };
        }
        let nw_set: HashSet<&str> = nw.iter().copied().collect();
        if sw.iter().all(|w| nw_set.contains(w)) {
            return if sw.len() * 2 >= nw.len() { 86 } else { 80 };
        }
        let r = sequence_matcher_ratio(&sq_s, &sq_n);
        if r >= 0.8 {
            (r * 88.0) as i32
        } else {
            0
        }
    }

    pub fn find(&self, spoken_raw: &str, minimum: i32) -> (Option<&App>, i32) {
        let spoken = norm(spoken_raw);
        let mut best: Option<&App> = None;
        let mut best_score = 0i32;
        for app in &self.apps {
            let mut s = 0i32;
            for (name, weight) in app.spoken_names() {
                let cand = Self::score(&spoken, &name) * weight / 100;
                if cand > s {
                    s = cand;
                }
            }
            if s > 0 && app.hidden && app.aliases.is_empty() {
                s -= 2;
            }
            if s > best_score {
                best = Some(app);
                best_score = s;
            }
        }
        if best_score < minimum {
            (None, 0)
        } else {
            (best, best_score)
        }
    }

    pub fn settings_page(&mut self, spoken_raw: &str) -> Option<SettingsPage> {
        if self.pages.is_none() {
            self.pages = Some(read_settings_pages());
        }
        let spoken = norm(spoken_raw);
        let pages = self.pages.as_ref()?;
        for p in pages {
            let mut names = vec![p.title.as_str(), p.name.as_str()];
            for a in &p.aliases {
                names.push(a.as_str());
            }
            if names.iter().any(|n| norm(n) == spoken) {
                return Some(p.clone());
            }
        }
        None
    }

    pub fn target(&self, spoken_raw: &str) -> Option<&str> {
        self.targets.get(&norm(spoken_raw)).map(String::as_str)
    }

    #[allow(dead_code)]
    pub fn vocabulary(&self, limit: usize) -> Vec<String> {
        let mut words = Vec::new();
        for app in &self.apps {
            if !app.steam_id.is_empty() && !app.hidden {
                words.push(app.name.clone());
            }
        }
        for app in &self.apps {
            for a in &app.aliases {
                if a.len() > 4 && a.split_whitespace().all(|x| x.len() > 1) {
                    words.push(title_case(a));
                }
            }
        }
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for w in words {
            let key = squash(&norm(&w));
            if seen.insert(key) {
                out.push(w);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }
}

pub fn title_case(s: &str) -> String {
    s.split_whitespace()
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => {
                    let mut out = String::new();
                    for c in first.to_uppercase() {
                        out.push(c);
                    }
                    out.push_str(chars.as_str());
                    out
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_norm_and_unescape() {
        assert_eq!(norm("Counter-Strike 2"), "counter strike 2");
        assert_eq!(norm("Dota two"), "dota 2");
        assert_eq!(norm("CS2"), "cs 2");
        assert_eq!(
            unescape_exec("\"/opt/my app/run\" --x \"a b\" %U"),
            vec!["/opt/my app/run", "--x", "a b"]
        );
    }

    #[test]
    fn test_block_filter() {
        assert!(is_blocked("net.local.shutdown-now"));
        assert!(is_blocked("xkill"));
        assert!(is_blocked("format-disk"));
        assert!(is_blocked("Log Off"));
        assert!(is_blocked("logoff"));
        assert!(is_blocked("Sleep"));
        assert!(is_blocked("Restart PC"));
        assert!(!is_blocked("Sleeping Dogs"));
        assert!(!is_blocked("Power Options"));
        assert!(!is_blocked("System Information"));
        assert!(!is_blocked("nfua-msinfo"));
    }

    #[test]
    fn test_sequence_matcher_ratio() {
        assert!((sequence_matcher_ratio("chrome", "chrome") - 1.0).abs() < 1e-6);
        assert!(sequence_matcher_ratio("crome", "chrome") >= 0.8);
        assert!(sequence_matcher_ratio("steem", "steam") >= 0.8);
    }
}
