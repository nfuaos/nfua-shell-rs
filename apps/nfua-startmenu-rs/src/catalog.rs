//! App catalog (.desktop scanner), R17 inotify watcher, icon cache, searchd client,
//! local recent files/usage, Control Panel items, and arbitrary file/folder pin creator.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::ffi::CString;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use nfua_common_rs::icon_loader::{self, IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Value};

use crate::settings::{home_dir, pins_dir, searchd_socket_path, usage_path};

pub type Rgb = (u8, u8, u8);

// ---------------------------------------------------------------------------
// Multi-Directory Non-Blocking inotify Watcher (R17 Zero-Delay App/Icon Reload)
// ---------------------------------------------------------------------------

pub struct InotifyDirSet {
    fd: i32,
    watches: HashMap<i32, PathBuf>,
}

impl InotifyDirSet {
    pub fn new() -> Option<Self> {
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        Some(Self {
            fd,
            watches: HashMap::new(),
        })
    }

    pub fn add_dir(&mut self, dir: &Path) {
        if !dir.is_dir() || self.watches.values().any(|p| p == dir) {
            return;
        }
        if let Ok(c) = CString::new(dir.as_os_str().as_encoded_bytes()) {
            let mask = libc::IN_CLOSE_WRITE
                | libc::IN_MOVED_TO
                | libc::IN_MOVED_FROM
                | libc::IN_CREATE
                | libc::IN_DELETE
                | libc::IN_ATTRIB;
            let wd = unsafe { libc::inotify_add_watch(self.fd, c.as_ptr(), mask) };
            if wd >= 0 {
                self.watches.insert(wd, dir.to_path_buf());
            }
        }
    }

    pub fn add_tree_shallow(&mut self, root: &Path, max_depth: usize) {
        self.add_dir(root);
        if max_depth == 0 {
            return;
        }
        if let Ok(rd) = fs::read_dir(root) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    self.add_tree_shallow(&p, max_depth - 1);
                }
            }
        }
    }

    pub fn raw_fd(&self) -> i32 {
        self.fd
    }

    pub fn drain_changed_dirs(&mut self) -> Vec<PathBuf> {
        let mut buf = [0u8; 4096];
        let mut changed = Vec::new();
        loop {
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut _, buf.len()) };
            if n <= 0 {
                break;
            }
            let mut off = 0usize;
            while off + std::mem::size_of::<libc::inotify_event>() <= n as usize {
                let ev = unsafe {
                    std::ptr::read_unaligned(buf.as_ptr().add(off) as *const libc::inotify_event)
                };
                if let Some(dir) = self.watches.get(&ev.wd).cloned() {
                    if !changed.contains(&dir) {
                        changed.push(dir.clone());
                    }
                    if (ev.mask & libc::IN_ISDIR) != 0 && (ev.mask & libc::IN_CREATE) != 0 {
                        let name_off = off + std::mem::size_of::<libc::inotify_event>();
                        let name_len = (ev.len as usize).min((n as usize).saturating_sub(name_off));
                        let name_slice = &buf[name_off..name_off + name_len];
                        let nul = name_slice
                            .iter()
                            .position(|&b| b == 0)
                            .unwrap_or(name_slice.len());
                        if let Ok(s) = std::str::from_utf8(&name_slice[..nul]) {
                            let sub = dir.join(s);
                            if sub.is_dir() {
                                self.add_tree_shallow(&sub, 2);
                            }
                        }
                    }
                }
                off += std::mem::size_of::<libc::inotify_event>() + ev.len as usize;
            }
        }
        changed
    }
}

impl Drop for InotifyDirSet {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Desktop App Catalog & NFUA OS Links
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DesktopAction {
    pub name: String,
    pub exec: String,
    pub icon: String,
}

#[derive(Debug, Clone)]
pub struct DesktopApp {
    pub id: String,
    pub name: String,
    pub generic: String,
    pub exec: String,
    pub icon: String,
    pub category: String,
    pub categories: Vec<String>,
    pub comment: String,
    pub keywords: String,
    pub path: PathBuf,
    pub workdir: String,
    pub terminal: bool,
    pub actions: Vec<DesktopAction>,
}

#[derive(Debug, Clone)]
pub struct NfuaOsLink {
    pub label: &'static str,
    pub url: &'static str,
    pub icon: &'static str,
}

/// Exact 1:1 match with `nfua-startmenu/menus/startmenu.menu` & `menus/applications/nfua-link-*.desktop`.
pub const NFUA_OS_LINKS: &[NfuaOsLink] = &[
    NfuaOsLink {
        label: "NFUA OS Website",
        url: "https://nfuaos.org",
        icon: "web-browser",
    },
    NfuaOsLink {
        label: "Patch Notes",
        url: "https://nfuaos.org/patches",
        icon: "nfua-link-patches",
    },
    NfuaOsLink {
        label: "Leaderboard",
        url: "https://nfuaos.org/leaderboard",
        icon: "applications-games",
    },
    NfuaOsLink {
        label: "GitHub",
        url: "https://github.com/nfuaos",
        icon: "applications-development",
    },
    NfuaOsLink {
        label: "Discord",
        url: "https://nfuaos.org/discord",
        icon: "nfua-link-discord",
    },
    NfuaOsLink {
        label: "Report a Bug",
        url: "https://github.com/nfuaos/nfua-os/issues",
        icon: "nfua-link-bug",
    },
];

pub fn nfua_repo_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(d) = env::var("NFUA_APPS_DIR") {
        let p = PathBuf::from(d);
        if p.is_dir() {
            roots.push(p);
        }
    }
    let sys_lib = PathBuf::from("/usr/lib/nfua");
    if sys_lib.is_dir() && !roots.contains(&sys_lib) {
        roots.push(sys_lib);
    }
    roots
}

/// Search roots containing `category/`, `folder/`, `links/`, `app/` icon subfolders.
pub fn startmenu_icons_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(p) = env::var("NFUA_STARTMENU_ICONS_DIR") {
        if !p.is_empty() {
            let pb = PathBuf::from(p);
            if pb.is_dir() {
                roots.push(pb);
            }
        }
    }
    let cands = [
        paths::xdg_base(XdgKind::Data).join("nfua/startmenu/icons"),
        PathBuf::from("/usr/share/nfua/startmenu/icons"),
        PathBuf::from("/usr/share/nfua/nfua-startmenu/icons"),
        PathBuf::from("/usr/lib/nfua/nfua-startmenu/icons"),
    ];
    for c in cands {
        if c.is_dir() && !roots.contains(&c) {
            roots.push(c);
        }
    }
    for repo in nfua_repo_roots() {
        let ic = repo.join("nfua-startmenu/icons");
        if ic.is_dir() && !roots.contains(&ic) {
            roots.push(ic);
        }
    }
    roots
}

pub fn xdg_application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let data = paths::xdg_base(XdgKind::Data);
    dirs.push(data.join("applications"));
    if env::var("NFUA_STARTMENU_ONLY_USER_APPS").ok().as_deref() != Some("1") {
        dirs.push(PathBuf::from("/usr/local/share/applications"));
        dirs.push(PathBuf::from("/usr/share/applications"));
        dirs.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
        dirs.push(data.join("flatpak/exports/share/applications"));
        dirs.push(PathBuf::from("/var/lib/snapd/desktop/applications"));
    }
    dirs
}

pub fn xdg_icon_dirs() -> Vec<PathBuf> {
    let data = paths::xdg_base(XdgKind::Data);
    vec![
        data.join("icons").join("hicolor"),
        data.join("icons"),
        PathBuf::from("/usr/share/icons/hicolor"),
        PathBuf::from("/usr/share/pixmaps"),
    ]
}

const NFUA_ADMIN_TOOL_IDS: &[&str] = &[
    "nfua-eventviewer.desktop",
    "nfua-tasksched.desktop",
    "nfua-msinfo.desktop",
    "nfua-devmgr.desktop",
    "nfua-services.desktop",
    "nfua-diskmgmt.desktop",
    "nfua-regedit.desktop",
    "nfua-compmgmt.desktop",
    "nfua-cleanup.desktop",
    "nfua-resmon.desktop",
];

const NFUA_SYSTEM_IDS: &[&str] = &[
    "nfua-taskmgr.desktop",
    "nfua-run.desktop",
    "nfua-startmenu-control-panel.desktop",
    "nfua-explorer-this-pc.desktop",
    "nfua-explorer.desktop",
    "xfce4-terminal.desktop",
    "nfua-devices.desktop",
];

pub fn classify_category_for_app(id: &str, categories: &[String]) -> String {
    if NFUA_ADMIN_TOOL_IDS.contains(&id)
        || categories.iter().any(|c| c == "X-NFUA-AdministrativeTools")
    {
        return "NFUA Administrative Tools".into();
    }
    if NFUA_SYSTEM_IDS.contains(&id) || categories.iter().any(|c| c == "X-NFUA-System") {
        return "NFUA System".into();
    }
    let has = |needle: &str| categories.iter().any(|c| c.eq_ignore_ascii_case(needle));
    if has("Game") {
        "Games".into()
    } else if has("Development") || has("IDE") {
        "Development".into()
    } else if has("Graphics") {
        "Graphics".into()
    } else if has("Network") || has("WebBrowser") {
        "Internet".into()
    } else if has("AudioVideo") || has("Audio") || has("Video") {
        "Multimedia".into()
    } else if has("Office") {
        "Office".into()
    } else if has("Settings") {
        "Settings".into()
    } else if has("System") {
        "System".into()
    } else if has("Utility") || has("TextEditor") || has("Accessories") || has("Accessibility") {
        "Utilities".into()
    } else if has("Education") {
        "Education".into()
    } else if has("Science")
        || has("Math")
        || has("Astronomy")
        || has("Biology")
        || has("Chemistry")
        || has("Geology")
        || has("MedicalSoftware")
        || has("Physics")
    {
        "Science".into()
    } else if id == "info.desktop" || has("Core") {
        "Utilities".into()
    } else {
        "Lost & Found".into()
    }
}

#[allow(dead_code)]
pub fn classify_category(cats: &str) -> String {
    let list: Vec<String> = cats
        .split(';')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    classify_category_for_app("", &list)
}

/// Python `merge_order()` 1:1: apply saved key ordering while inserting any new keys
/// immediately after the predecessor they followed in the default list.
pub fn merge_order(keys: &[String], saved: &[String]) -> Vec<usize> {
    let pos: HashMap<&str, usize> = saved
        .iter()
        .enumerate()
        .map(|(i, k)| (k.as_str(), i))
        .collect();
    let mut order: Vec<usize> = keys
        .iter()
        .enumerate()
        .filter(|(_, k)| pos.contains_key(k.as_str()))
        .map(|(i, _)| i)
        .collect();
    order.sort_by_key(|&i| pos[keys[i].as_str()]);
    for (i, k) in keys.iter().enumerate() {
        if !pos.contains_key(k.as_str()) {
            let prev = (0..i).rev().find(|j| order.contains(j));
            let insert_at = match prev {
                Some(p) => order
                    .iter()
                    .position(|&x| x == p)
                    .map(|idx| idx + 1)
                    .unwrap_or(order.len()),
                None => 0,
            };
            order.insert(insert_at, i);
        }
    }
    order
}

/// Return All Programs category folder names in exact Python order (alphabetical with
/// `Lost & Found` at end, reordered by `all_order` from `config.json`, excluding
/// `NFUA OS Links` which is always rendered pinned at the very bottom).
pub fn ordered_all_categories(apps: &[DesktopApp], all_order: &[String]) -> Vec<String> {
    let mut set: HashSet<String> = HashSet::new();
    for a in apps {
        if a.id == "info.desktop" {
            continue;
        }
        set.insert(a.category.clone());
    }
    let has_lost = set.remove("Lost & Found");
    let mut cats: Vec<String> = set.into_iter().collect();
    cats.sort_by_key(|c| c.to_lowercase());
    let lost_explicit = all_order.iter().any(|k| k == "folder:/Lost & Found");
    if has_lost && lost_explicit {
        cats.push("Lost & Found".into());
    }
    let mut out = if all_order.is_empty() {
        cats
    } else {
        let keys: Vec<String> = cats.iter().map(|c| format!("folder:/{c}")).collect();
        let idx_order = merge_order(&keys, all_order);
        idx_order.into_iter().map(|i| cats[i].clone()).collect()
    };
    if has_lost && !lost_explicit {
        out.push("Lost & Found".into());
    }
    out
}

/// Return apps inside a category folder in alphabetical order with optional `folder_order` override.
pub fn ordered_folder_apps<'a>(
    category: &str,
    all_apps: &'a [DesktopApp],
    folder_order: &HashMap<String, Vec<String>>,
) -> Vec<&'a DesktopApp> {
    let mut list: Vec<&'a DesktopApp> = all_apps
        .iter()
        .filter(|a| a.id != "info.desktop" && a.category == category)
        .collect();
    list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    let fkey = format!("/{category}");
    if let Some(saved) = folder_order.get(&fkey) {
        if !saved.is_empty() {
            let keys: Vec<String> = list.iter().map(|a| a.id.clone()).collect();
            let order = merge_order(&keys, saved);
            return order.into_iter().map(|i| list[i]).collect();
        }
    }
    list
}

pub fn suggest_folder_name(app_ids: &[String], apps: &[DesktopApp]) -> String {
    let by_id: HashMap<&str, &DesktopApp> = apps.iter().map(|a| (a.id.as_str(), a)).collect();
    let map = [
        ("Game", "Games"),
        ("Graphics", "Creative"),
        ("AudioVideo", "Media"),
        ("Development", "Development"),
        ("Network", "Internet"),
        ("Office", "Office"),
        ("System", "Tools"),
        ("Settings", "Settings"),
        ("Utility", "Tools"),
    ];
    let mut sets: Vec<HashSet<&str>> = Vec::new();
    for id in app_ids {
        if let Some(a) = by_id.get(id.as_str()) {
            if !a.categories.is_empty() {
                sets.push(a.categories.iter().map(String::as_str).collect());
            }
        }
    }
    if !sets.is_empty() {
        for (cat, lbl) in map {
            if sets.iter().all(|s| s.contains(cat)) {
                return lbl.to_string();
            }
        }
        for (cat, lbl) in map {
            if sets.iter().any(|s| s.contains(cat)) {
                return lbl.to_string();
            }
        }
    }
    "New folder".to_string()
}

pub fn find_command(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let p = Path::new(name);
    if p.is_absolute() {
        return p.is_file().then(|| p.to_path_buf());
    }
    let mut search_dirs: Vec<PathBuf> = Vec::new();
    let local_bin = home_dir().join(".local/bin");
    search_dirs.push(local_bin);
    if let Ok(path_env) = env::var("PATH") {
        for d in path_env.split(':') {
            if !d.is_empty() {
                let pb = PathBuf::from(d);
                if !search_dirs.contains(&pb) {
                    search_dirs.push(pb);
                }
            }
        }
    }
    for d in ["/usr/local/bin", "/usr/bin", "/bin"] {
        let pb = PathBuf::from(d);
        if !search_dirs.contains(&pb) {
            search_dirs.push(pb);
        }
    }
    for dir in search_dirs {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub fn split_exec_tokens(exec_line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    for ch in exec_line.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escape = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !cur.is_empty() {
                if !cur.starts_with('%') {
                    out.push(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() && !cur.starts_with('%') {
        out.push(cur);
    }
    out
}

pub fn program_exists(exec_line: &str) -> bool {
    let mut toks = split_exec_tokens(exec_line);
    if toks.is_empty() {
        return true;
    }
    if Path::new(&toks[0])
        .file_name()
        .and_then(|s| s.to_str())
        == Some("env")
    {
        toks = toks
            .into_iter()
            .skip(1)
            .filter(|t| !t.contains('=') && !t.starts_with('-'))
            .collect();
    }
    let Some(prog) = toks.first() else {
        return true;
    };
    let base = Path::new(prog)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(prog.as_str());
    if (base.starts_with("python") || base == "bash" || base == "sh")
        && toks.len() > 1
        && Path::new(&toks[1]).is_absolute()
        && (toks[1].ends_with(".py") || toks[1].ends_with(".sh"))
    {
        return Path::new(&toks[1]).exists();
    }
    if Path::new(prog).is_absolute() {
        Path::new(prog).exists()
    } else {
        find_command(prog).is_some()
    }
}

pub fn parse_desktop_file(path: &Path) -> Option<DesktopApp> {
    parse_desktop_file_opts(path, false)
}

pub fn parse_desktop_file_opts(path: &Path, allow_hidden: bool) -> Option<DesktopApp> {
    let raw = fs::read_to_string(path).ok()?;
    let id = path.file_name()?.to_string_lossy().to_string();
    let mut section = String::new();
    let mut name = String::new();
    let mut generic = String::new();
    let mut exec = String::new();
    let mut icon = String::new();
    let mut own_icon = String::new();
    let mut categories_raw = String::new();
    let mut comment = String::new();
    let mut keywords = String::new();
    let mut workdir = String::new();
    let mut try_exec = String::new();
    let mut only_show_in = String::new();
    let mut not_show_in = String::new();
    let mut terminal = false;
    let mut no_display = false;
    let mut hidden = false;
    let mut entry_type = String::new();
    let mut action_ids: Vec<String> = Vec::new();
    let mut action_sections: BTreeMap<String, (String, String, String)> = BTreeMap::new();

    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if t.starts_with('[') && t.ends_with(']') {
            section = t[1..t.len() - 1].to_string();
            continue;
        }
        let Some((k, v)) = t.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if section == "Desktop Entry" {
            match key {
                "Type" => entry_type = val.to_string(),
                "Name" if name.is_empty() => name = val.to_string(),
                "GenericName" if generic.is_empty() => generic = val.to_string(),
                "Exec" => exec = val.to_string(),
                "Icon" => icon = val.to_string(),
                "X-NFUA-StartMenu-Icon" => own_icon = val.to_string(),
                "Categories" => categories_raw = val.to_string(),
                "Comment" if comment.is_empty() => comment = val.to_string(),
                "Keywords" if keywords.is_empty() => keywords = val.to_string(),
                "Path" => workdir = val.to_string(),
                "TryExec" => try_exec = val.to_string(),
                "OnlyShowIn" => only_show_in = val.to_string(),
                "NotShowIn" => not_show_in = val.to_string(),
                "Terminal" => terminal = val.eq_ignore_ascii_case("true"),
                "NoDisplay" => no_display = val.eq_ignore_ascii_case("true"),
                "Hidden" => hidden = val.eq_ignore_ascii_case("true"),
                "Actions" => {
                    action_ids = val
                        .split(';')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
                _ => {}
            }
        } else if let Some(aid) = section.strip_prefix("Desktop Action ") {
            let entry = action_sections.entry(aid.to_string()).or_default();
            match key {
                "Name" if entry.0.is_empty() => entry.0 = val.to_string(),
                "Exec" => entry.1 = val.to_string(),
                "Icon" => entry.2 = val.to_string(),
                _ => {}
            }
        }
    }
    if hidden || (!allow_hidden && no_display) || name.is_empty() || exec.is_empty() {
        return None;
    }
    if !entry_type.is_empty() && entry_type != "Application" {
        return None;
    }
    if !allow_hidden {
        let cur_desktop = env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let desktops: Vec<&str> = cur_desktop.split(':').filter(|s| !s.is_empty()).collect();
        if !desktops.is_empty() {
            if !only_show_in.is_empty() {
                let allowed: Vec<&str> = only_show_in.split(';').filter(|s| !s.is_empty()).collect();
                if !desktops.iter().any(|d| allowed.contains(d)) {
                    return None;
                }
            }
            if !not_show_in.is_empty() {
                let denied: Vec<&str> = not_show_in.split(';').filter(|s| !s.is_empty()).collect();
                if desktops.iter().any(|d| denied.contains(d)) {
                    return None;
                }
            }
        }
        if !try_exec.is_empty() && find_command(&try_exec).is_none() && !Path::new(&try_exec).exists() {
            return None;
        }
    }
    if !own_icon.is_empty() {
        if let Some(parent) = path.parent() {
            let cand = parent.join(&own_icon);
            if cand.is_file() {
                icon = fs::canonicalize(&cand)
                    .unwrap_or(cand)
                    .to_string_lossy()
                    .to_string();
            }
        }
    }
    let categories: Vec<String> = categories_raw
        .split(';')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let category = classify_category_for_app(&id, &categories);
    let mut actions = Vec::new();
    for aid in action_ids {
        if let Some((aname, aexec, aicon)) = action_sections.remove(&aid) {
            if !aname.is_empty() && !aexec.is_empty() {
                actions.push(DesktopAction {
                    name: aname,
                    exec: aexec,
                    icon: aicon,
                });
            }
        }
    }
    Some(DesktopApp {
        id,
        name,
        generic,
        exec,
        icon,
        category,
        categories,
        comment,
        keywords,
        path: path.to_path_buf(),
        workdir,
        terminal,
        actions,
    })
}

fn walk_desktop_dir(dir: &Path, depth: usize, seen: &mut HashMap<String, DesktopApp>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            if depth > 0 {
                walk_desktop_dir(&p, depth - 1, seen);
            }
        } else if p.extension().and_then(|e| e.to_str()) == Some("desktop") {
            let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if seen.contains_key(fname) {
                continue;
            }
            if let Some(app) = parse_desktop_file_opts(&p, false) {
                if program_exists(&app.exec) {
                    seen.insert(app.id.clone(), app);
                }
            }
        }
    }
}

pub fn scan_desktop_apps() -> Vec<DesktopApp> {
    let mut seen: HashMap<String, DesktopApp> = HashMap::new();
    for dir in xdg_application_dirs() {
        if dir.is_dir() {
            walk_desktop_dir(&dir, 4, &mut seen);
        }
    }
    // Include Start Menu's own `Control Panel` launcher in `NFUA System` if present
    for root in startmenu_icons_roots() {
        if let Some(base) = root.parent() {
            let cp_desk = base.join("menus/applications/nfua-startmenu-control-panel.desktop");
            if cp_desk.is_file() && !seen.contains_key("nfua-startmenu-control-panel.desktop") {
                if let Some(app) = parse_desktop_file_opts(&cp_desk, false) {
                    if program_exists(&app.exec) {
                        seen.insert(app.id.clone(), app);
                    }
                }
            }
        }
    }
    let mut apps: Vec<DesktopApp> = seen.into_values().collect();
    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    apps
}

/// Load custom pinned files/folders/shortcuts (`pin-*.desktop`) from `~/.local/share/nfua/startmenu/pins`
/// (matching Python `load_pins()` 1:1 — `allow_hidden = true`, separated from `All Programs`).
pub fn load_pins() -> HashMap<String, DesktopApp> {
    let mut out = HashMap::new();
    let dir = pins_dir();
    let Ok(rd) = fs::read_dir(&dir) else {
        return out;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !(fname.starts_with("pin-") && fname.ends_with(".desktop")) {
            continue;
        }
        if let Some(app) = parse_desktop_file_opts(&p, true) {
            // Check X-NFUA-Pin-Path exists if explicitly specified
            let target_ok = fs::read_to_string(&p)
                .ok()
                .and_then(|raw| {
                    raw.lines()
                        .find_map(|l| l.trim().strip_prefix("X-NFUA-Pin-Path="))
                        .map(|t| t.trim().is_empty() || Path::new(t.trim()).exists())
                })
                .unwrap_or(true);
            if target_ok {
                out.insert(fname.to_string(), app);
            }
        }
    }
    out
}

/// Pure Home left-column population (matching Python `home_lists()` 1:1 with fresh-install backfill).
pub fn ordered_home_apps_from(
    apps: &[DesktopApp],
    pins: &HashMap<String, DesktopApp>,
    pinned_ids: &[String],
    hidden_ids: &HashSet<String>,
    usage: &HashMap<String, u64>,
    home_max: usize,
) -> (Vec<DesktopApp>, Vec<DesktopApp>) {
    let by_id: HashMap<&str, &DesktopApp> = apps.iter().map(|a| (a.id.as_str(), a)).collect();
    let mut pinned = Vec::new();
    let mut used_ids: HashSet<String> = HashSet::new();
    for pid in pinned_ids {
        if pinned.len() >= home_max {
            break;
        }
        if let Some(&app) = by_id.get(pid.as_str()) {
            if used_ids.insert(app.id.clone()) {
                pinned.push(app.clone());
            }
        } else if let Some(pin_app) = pins.get(pid.as_str()) {
            if used_ids.insert(pin_app.id.clone()) {
                pinned.push(pin_app.clone());
            }
        }
    }
    let room = home_max.saturating_sub(pinned.len());
    if room == 0 {
        return (pinned, Vec::new());
    }

    let candidates: Vec<&DesktopApp> = apps
        .iter()
        .filter(|a| !used_ids.contains(&a.id) && !hidden_ids.contains(&a.id))
        .collect();

    // 1. Most-used apps from usage.json descending
    let mut recent: Vec<&DesktopApp> = candidates
        .iter()
        .copied()
        .filter(|a| usage.get(&a.id).copied().unwrap_or(0) > 0)
        .collect();
    recent.sort_by(|a, b| {
        let ua = usage.get(&a.id).copied().unwrap_or(0);
        let ub = usage.get(&b.id).copied().unwrap_or(0);
        ub.cmp(&ua)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    recent.truncate(room);

    // 2. Python MORE backfill (xfce4-terminal, calc, notepad, settings, paint, photoviewer)
    let more_ids = [
        "xfce4-terminal.desktop",
        "nfua-calc.desktop",
        "nfua-notepad.desktop",
        "xfce-settings-manager.desktop",
        "nfua-paint.desktop",
        "nfua-photoviewer.desktop",
    ];
    let mut recent_ids: HashSet<&str> = recent.iter().map(|a| a.id.as_str()).collect();
    let target_backfill = room.min(4);
    for mid in more_ids {
        if recent.len() >= target_backfill {
            break;
        }
        if let Some(&app) = by_id.get(mid) {
            if !used_ids.contains(&app.id)
                && !hidden_ids.contains(&app.id)
                && recent_ids.insert(app.id.as_str())
            {
                recent.push(app);
            }
        }
    }

    // 3. Fresh ISO backfill: if still fewer than target_backfill, fill with installed apps so Home is NEVER empty
    if recent.len() < target_backfill {
        for &app in &candidates {
            if recent.len() >= target_backfill {
                break;
            }
            if recent_ids.insert(app.id.as_str()) {
                recent.push(app);
            }
        }
    }

    (pinned, recent.into_iter().cloned().collect())
}

/// Child applications & desktop actions for an app's Classic jump-list flyout (`▸`),
/// matching Python `nfua-startmenu`'s `sub_entries()` 1:1 (Steam games, Chrome/Chromium PWAs,
/// and `.desktop` `[Desktop Action ...]` entries).
pub fn app_sub_entries<'a>(
    app: &'a DesktopApp,
    all_apps: &'a [DesktopApp],
) -> (Vec<&'a DesktopApp>, &'a [DesktopAction]) {
    let ex = app.exec.as_str();
    let head = ex.split(" %").next().unwrap_or(ex);
    let is_steam = !ex.contains("rungameid")
        && head
            .split_whitespace()
            .any(|tok| tok == "steam" || tok.ends_with("/steam"));
    let is_chrome = !ex.contains("--app-id=")
        && (ex.contains("google-chrome") || ex.contains("chromium"))
        && matches!(
            app.id.as_str(),
            "google-chrome.desktop"
                | "com.google.Chrome.desktop"
                | "chromium.desktop"
                | "chromium-browser.desktop"
        );

    let mut kids: Vec<&'a DesktopApp> = if is_steam {
        all_apps
            .iter()
            .filter(|b| b.exec.contains("steam://rungameid/"))
            .collect()
    } else if is_chrome {
        all_apps
            .iter()
            .filter(|b| b.exec.contains("--app-id=") && b.exec.contains("chrome"))
            .collect()
    } else {
        Vec::new()
    };

    kids.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    let mut seen: HashSet<&str> = HashSet::new();
    let uniq: Vec<&'a DesktopApp> = kids
        .into_iter()
        .filter(|b| seen.insert(b.name.as_str()))
        .collect();
    (uniq, app.actions.as_slice())
}

pub fn app_has_sub(app: &DesktopApp, all_apps: &[DesktopApp]) -> bool {
    let (kids, acts) = app_sub_entries(app, all_apps);
    !kids.is_empty() || !acts.is_empty()
}

pub fn installed_launcher_path(lid: &str) -> Option<PathBuf> {
    if !lid.ends_with(".desktop") || lid.contains('/') {
        return None;
    }
    for dir in xdg_application_dirs() {
        let p = dir.join(lid);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Arbitrary File / Folder / Launcher Pin Creation (--pin / --unpin / --is-pinned)
// ---------------------------------------------------------------------------

fn fnv1a_hex12(s: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:012x}", h & 0x0000_ffff_ffff_ffff)
}

pub fn pin_id_for(target: &str) -> Option<String> {
    if target.is_empty() {
        return None;
    }
    if !target.contains('/') {
        if installed_launcher_path(target).is_some() || pins_dir().join(target).is_file() {
            return Some(target.to_string());
        }
        return None;
    }
    let path = fs::canonicalize(target).ok()?;
    if target.ends_with(".desktop") {
        if let Some(fname) = path.file_name().and_then(|n| n.to_str()) {
            if let Some(inst) = installed_launcher_path(fname) {
                if fs::canonicalize(inst).ok().as_deref() == Some(path.as_path()) {
                    return Some(fname.to_string());
                }
            }
        }
    }
    Some(format!("pin-{}.desktop", fnv1a_hex12(&path.to_string_lossy())))
}

pub fn make_pin(target: &str) -> Option<String> {
    let pid = pin_id_for(target)?;
    if !pid.starts_with("pin-") {
        return Some(pid);
    }
    let path = fs::canonicalize(target).ok()?;
    let path_str = path.to_string_lossy().to_string();
    let base = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| path_str.clone());
    let quoted = format!("'{}'", path_str.replace('\'', "'\\''"));
    let (name, exec, icon) = if path.is_dir() {
        (base, format!("nfua-explorer {quoted}"), "folder".to_string())
    } else if path_str.ends_with(".desktop") {
        let app = parse_desktop_file(&path)?;
        (app.name, app.exec, app.icon)
    } else {
        (base, format!("xdg-open {quoted}"), "text-x-generic".to_string())
    };
    let dir = pins_dir();
    let _ = fs::create_dir_all(&dir);
    let body = format!(
        "[Desktop Entry]\nType=Application\nName={}\nExec={}\nIcon={}\nX-NFUA-Pin-Path={}\n",
        name.replace(['\n', '\r'], " "),
        exec.replace(['\n', '\r'], " "),
        icon.replace(['\n', '\r'], " "),
        path_str.replace(['\n', '\r'], " "),
    );
    let tmp = dir.join(format!(".{pid}.tmp"));
    if fs::write(&tmp, body).is_ok() {
        let _ = fs::rename(&tmp, dir.join(&pid));
    }
    Some(pid)
}

// ---------------------------------------------------------------------------
// Usage & Local Recent Files
// ---------------------------------------------------------------------------

pub fn load_usage() -> HashMap<String, u64> {
    let Ok(raw) = fs::read_to_string(usage_path()) else {
        return HashMap::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for (k, v) in map {
        if let Some(n) = v.as_u64() {
            out.insert(k, n);
        } else if let Some(f) = v.as_f64() {
            out.insert(k, f.max(0.0) as u64);
        }
    }
    out
}

pub fn record_usage(app_id: &str) {
    let mut use_map = load_usage();
    *use_map.entry(app_id.to_string()).or_insert(0) += 1;
    let path = usage_path();
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
    let val = json!(use_map);
    if let Ok(text) = serde_json::to_string_pretty(&val) {
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

#[derive(Debug, Clone)]
pub struct RecentFile {
    pub path: PathBuf,
    pub title: String,
    pub subtitle: String,
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Ok(hi), Ok(lo)) = (
                u8::from_str_radix(&s[i + 1..i + 2], 16),
                u8::from_str_radix(&s[i + 2..i + 3], 16),
            ) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn read_recent_files(limit: usize) -> Vec<RecentFile> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    // 1. Standard XDG recently-used.xbel
    let xbel = paths::xdg_base(XdgKind::Data).join("recently-used.xbel");
    if let Ok(raw) = fs::read_to_string(&xbel) {
        // Parse href="file://..." entries in reverse order (most recently added last in XBEL)
        let mut uris = Vec::new();
        for part in raw.split("href=\"file://").skip(1) {
            if let Some((uri, _)) = part.split_once('"') {
                uris.push(percent_decode(uri));
            }
        }
        for p_str in uris.into_iter().rev() {
            if out.len() >= limit {
                break;
            }
            let p = PathBuf::from(&p_str);
            if p.is_file() && seen.insert(p.clone()) {
                let title = p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| p_str.clone());
                let subtitle = p
                    .parent()
                    .and_then(|d| d.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                out.push(RecentFile {
                    path: p,
                    title,
                    subtitle,
                });
            }
        }
    }

    // 2. Fallback: local files in ~/Documents when XBEL has fewer entries
    if out.len() < limit {
        let docs = home_dir().join("Documents");
        if let Ok(rd) = fs::read_dir(&docs) {
            let mut entries: Vec<_> = rd
                .flatten()
                .filter_map(|e| {
                    let p = e.path();
                    if p.is_file() {
                        let mt = e.metadata().ok()?.modified().ok()?;
                        Some((mt, p))
                    } else {
                        None
                    }
                })
                .collect();
            entries.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, p) in entries {
                if out.len() >= limit {
                    break;
                }
                if seen.insert(p.clone()) {
                    let title = p
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    out.push(RecentFile {
                        path: p,
                        title,
                        subtitle: "Documents".into(),
                    });
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Complete Control Panel Flyout Loader (1:1 Port of Python `load_control_panel()` + `cpanel.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ControlPanelEntry {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub cmd: Vec<String>,
    pub keywords: String,
}

/// Embedded copy of `nfua_common/data/cpanel.json` pages so Rust works identically
/// even without Python `nfua-common` installed on disk.
const EMBEDDED_CPANEL_JSON: &str = r#"{
  "pages": [
    {"id": "system", "title": "System", "category": "system", "target": {"first": [{"app": "nfua-sysprop"}, {"app": "nfua-settings", "args": ["--system"]}]}, "aliases": ["system properties"]},
    {"id": "firewall", "title": "NFUA Firewall", "category": "system", "target": {"app": "nfua-firewall"}, "aliases": ["firewall"]},
    {"id": "security", "title": "NFUA Security", "category": "system", "target": {"app": "nfua-security"}, "aliases": ["security"]},
    {"id": "backup", "title": "Backup and Restore", "category": "system", "target": {"settings": "storage"}, "aliases": ["backup"]},
    {"id": "power", "title": "Power Options", "category": "hardware", "target": {"app": "nfua-power"}, "aliases": ["power"]},
    {"id": "indexing", "title": "Indexing Options", "category": "system", "target": {"settings": "search"}, "aliases": ["indexing"]},
    {"id": "cleanup", "title": "Disk Cleanup", "category": "system", "target": {"app": "nfua-cleanup"}, "aliases": ["cleanup"]},
    {"id": "tools", "title": "Administrative Tools", "category": "system", "target": {"control": "tools"}, "aliases": ["tools"]},
    {"id": "network", "title": "Network and Sharing Center", "category": "network", "target": {"first": [{"app": "nfua-network"}, {"settings": "network"}]}, "aliases": ["network settings"]},
    {"id": "sharing", "title": "Advanced sharing settings", "category": "network", "target": {"app": "nfua-sharing"}, "aliases": ["sharing"]},
    {"id": "devices", "title": "Devices and Printers", "category": "hardware", "target": {"app": "nfua-devices"}, "aliases": ["devices", "printers"]},
    {"id": "sound", "title": "Sound", "category": "hardware", "target": {"app": "nfua-sound"}, "aliases": []},
    {"id": "mouse", "title": "Mouse", "category": "hardware", "target": {"app": "nfua-settings", "args": ["--mouse"]}, "aliases": []},
    {"id": "keyboard", "title": "Keyboard", "category": "hardware", "target": {"settings": "typing"}, "aliases": []},
    {"id": "devmgr", "title": "Device Manager", "category": "hardware", "target": {"app": "nfua-devmgr"}, "aliases": []},
    {"id": "programs", "title": "Installed Programs", "category": "programs", "target": {"app": "nfua-programs"}, "aliases": ["uninstall a program", "programs and features"]},
    {"id": "defaults", "title": "Default Programs", "category": "programs", "target": {"settings": "defaultapps"}, "aliases": ["default apps"]},
    {"id": "users", "title": "User Accounts", "category": "users", "target": {"first": [{"app": "nfua-accounts"}, {"settings": "signin"}]}, "aliases": ["accounts"]},
    {"id": "taskbar", "title": "Taskbar and Navigation", "category": "appearance", "target": {"settings": "taskbar"}, "aliases": []},
    {"id": "explorer", "title": "Explorer Options", "category": "appearance", "target": {"app": "nfua-explorer", "args": ["--options", "general"]}, "aliases": ["folder options"]},
    {"id": "fonts", "title": "Fonts", "category": "appearance", "target": {"app": "nfua-fontmgr"}, "aliases": []},
    {"id": "tray", "title": "Notification Area Icons", "category": "appearance", "target": {"app": "nfua-tray"}, "aliases": []},
    {"id": "datetime", "title": "Date and Time", "category": "clock", "target": {"settings": "dateandtime"}, "aliases": ["clock", "time zone"]},
    {"id": "region", "title": "Region", "category": "clock", "target": {"settings": "region"}, "aliases": []},
    {"id": "ease", "title": "Ease of Access Center", "category": "ease", "target": {"app": "xfce4-accessibility-settings"}, "aliases": ["accessibility"]}
  ]
}"#;

const CP_EXTRA_IDS: &[&str] = &[
    "nfua-programs.desktop",
    "nfua-settings-mouse.desktop",
    "nfua-devices.desktop",
    "nfua-network.desktop",
    "nfua-studio.desktop",
    "nfua-keybinder.desktop",
    "nfua-diskmgmt.desktop",
    "nfua-services.desktop",
    "nfua-tasksched.desktop",
    "nfua-eventviewer.desktop",
    "nfua-restore.desktop",
    "nfua-compmgmt.desktop",
    "nfua-regedit.desktop",
    "nfua-msinfo.desktop",
    "nfua-resmon.desktop",
    "nfua-taskmgr.desktop",
    "nfua-backup.desktop",
];

const CP_XFCE_DUP_IDS: &[&str] = &[
    "panel-preferences.desktop",
    "xfce-backdrop-settings.desktop",
    "xfce-display-settings.desktop",
    "xfce-keyboard-settings.desktop",
    "xfce-mouse-settings.desktop",
    "xfce-session-settings.desktop",
    "xfce-ui-settings.desktop",
    "xfce-wm-settings.desktop",
    "xfce-wmtweaks-settings.desktop",
    "xfce-workspaces-settings.desktop",
    "xfce4-color-settings.desktop",
    "xfce4-mime-settings.desktop",
    "xfce4-power-manager-settings.desktop",
    "xfce4-screensaver-preferences.desktop",
    "xfce4-settings-editor.desktop",
    "xfce4-settings-manager.desktop",
    "xfce4-terminal-settings.desktop",
];

const CP_XFCE_DUP_NAMES: &[&str] = &[
    "appearance",
    "color profiles",
    "default applications",
    "desktop",
    "display",
    "keyboard",
    "mouse",
    "mouse and touchpad",
    "panel",
    "power manager",
    "session and startup",
    "settings editor",
    "settings manager",
    "window manager",
    "window manager tweaks",
    "workspaces",
    "xfce screensaver",
    "xfce terminal settings",
];

fn cp_find_launcher(fid: &str) -> Option<DesktopApp> {
    for dir in xdg_application_dirs() {
        let p = dir.join(fid);
        if p.is_file() {
            if let Some(a) = parse_desktop_file_opts(&p, true) {
                return Some(a);
            }
        }
    }
    None
}

fn cp_cmd_key(argv: &[String]) -> Option<(String, Vec<String>)> {
    if argv.is_empty() {
        return None;
    }
    let b0 = Path::new(&argv[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&argv[0]);
    if b0.starts_with("python") && argv.len() > 1 {
        let b1 = Path::new(&argv[1])
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&argv[1])
            .to_string();
        Some((b1, argv[2..].to_vec()))
    } else {
        Some((b0.to_string(), argv[1..].to_vec()))
    }
}

fn resolve_cpanel_target(target: &Value, repo_roots: &[PathBuf]) -> Option<Vec<String>> {
    if let Some(arr) = target.get("first").and_then(|v| v.as_array()) {
        for sub in arr {
            if let Some(a) = resolve_cpanel_target(sub, repo_roots) {
                return Some(a);
            }
        }
        return None;
    }
    if let Some(app_name) = target.get("app").and_then(|v| v.as_str()) {
        let bin = find_command(app_name)?;
        let mut out = vec![bin.to_string_lossy().to_string()];
        if let Some(args) = target.get("args").and_then(|v| v.as_array()) {
            for a in args {
                if let Some(s) = a.as_str() {
                    out.push(s.to_string());
                }
            }
        }
        return Some(out);
    }
    if let Some(page) = target.get("settings").and_then(|v| v.as_str()) {
        let bin = find_command("nfua-settings")?;
        return Some(vec![
            bin.to_string_lossy().to_string(),
            "--page".into(),
            page.into(),
        ]);
    }
    if let Some(wh) = target.get("control").and_then(|v| v.as_str()) {
        let bin = find_command("nfua-settings")?;
        return Some(vec![
            bin.to_string_lossy().to_string(),
            "--control".into(),
            wh.into(),
        ]);
    }
    if let Some(arr) = target.get("script").and_then(|v| v.as_array()) {
        if arr.len() >= 2 {
            let folder = arr[0].as_str()?;
            let script = arr[1].as_str()?;
            if folder == "nfua-search" && script == "settings.py" {
                let bin = find_command("nfua-settings")?;
                return Some(vec![
                    bin.to_string_lossy().to_string(),
                    "--page".into(),
                    "search".into(),
                ]);
            }
            for root in repo_roots {
                let p = root.join(folder).join(script);
                if p.is_file() {
                    let mut out = vec!["/usr/bin/python3".to_string(), p.to_string_lossy().to_string()];
                    for extra in &arr[2..] {
                        if let Some(s) = extra.as_str() {
                            out.push(s.to_string());
                        }
                    }
                    return Some(out);
                }
            }
        }
    }
    None
}

fn cp_match_launcher(place_id: &str, argv: &[String]) -> Option<DesktopApp> {
    let cmd0 = argv
        .first()
        .and_then(|s| Path::new(s).file_name().and_then(|f| f.to_str()))
        .unwrap_or("");
    let mut cands: Vec<String> = Vec::new();
    match place_id {
        "programs" => cands.push("nfua-programs.desktop".into()),
        "mouse" => cands.push("nfua-settings-mouse.desktop".into()),
        "system" => {
            if cmd0 == "nfua-sysprop" {
                cands.push("nfua-sysprop.desktop".into());
            } else {
                cands.push("nfua-settings-system.desktop".into());
            }
        }
        "indexing" => cands.push("nfua-search-settings.desktop".into()),
        _ if !cmd0.is_empty() && cmd0 != "nfua-settings" && !cmd0.starts_with("python") => {
            cands.push(format!("{cmd0}.desktop"));
        }
        _ => {}
    }
    for fid in cands {
        if let Some(a) = cp_find_launcher(&fid) {
            return Some(a);
        }
    }
    None
}

fn load_cpanel_json_value(repo_roots: &[PathBuf]) -> Value {
    let mut cands = vec![
        PathBuf::from("/usr/lib/nfua/nfua-common/nfua_common/data/cpanel.json"),
        PathBuf::from("/usr/share/nfua/cpanel.json"),
    ];
    for r in repo_roots {
        cands.push(r.join("nfua-common/nfua_common/data/cpanel.json"));
    }
    for p in cands {
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                return v;
            }
        }
    }
    serde_json::from_str(EMBEDDED_CPANEL_JSON).unwrap_or_else(|_| json!({"pages": []}))
}

/// Populate the complete Control Panel flyout matching Python `load_control_panel()` 1:1.
pub fn load_control_panel() -> Vec<ControlPanelEntry> {
    let repo_roots = nfua_repo_roots();
    let mut items: BTreeMap<String, ControlPanelEntry> = BTreeMap::new();
    let mut seen_cmds: HashSet<(String, Vec<String>)> = HashSet::new();

    let mut add_entry = |entry: ControlPanelEntry| {
        let key = entry.name.to_lowercase();
        let cmd_k = cp_cmd_key(&entry.cmd);
        if items.contains_key(&key) {
            return;
        }
        if let Some(ref ck) = cmd_k {
            if seen_cmds.contains(ck) {
                return;
            }
            seen_cmds.insert(ck.clone());
        }
        items.insert(key, entry);
    };

    // 1. Curated Control Panel pages from `cpanel.json`
    let doc = load_cpanel_json_value(&repo_roots);
    if let Some(pages) = doc.get("pages").and_then(|v| v.as_array()) {
        for p in pages {
            let Some(pid) = p.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(title) = p.get("title").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(target) = p.get("target") else {
                continue;
            };
            let Some(argv) = resolve_cpanel_target(target, &repo_roots) else {
                continue;
            };
            let la = cp_match_launcher(pid, &argv);
            let cmd0 = argv
                .first()
                .and_then(|s| Path::new(s).file_name().and_then(|f| f.to_str()))
                .unwrap_or("");
            let name = if pid == "programs" {
                la.as_ref().map(|a| a.name.clone()).unwrap_or_else(|| title.to_string())
            } else if pid == "system" && cmd0 == "nfua-sysprop" {
                la.as_ref().map(|a| a.name.clone()).unwrap_or_else(|| title.to_string())
            } else {
                title.to_string()
            };
            let icon = if pid == "tray" {
                "nfua-settings-cp-tray".to_string()
            } else {
                la.as_ref()
                    .filter(|a| !a.icon.is_empty())
                    .map(|a| a.icon.clone())
                    .unwrap_or_else(|| format!("nfua-settings-cp-{pid}"))
            };
            let keywords = p
                .get("aliases")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            let id = la
                .as_ref()
                .map(|a| a.id.clone())
                .unwrap_or_else(|| format!("cpanel-{pid}.desktop"));
            add_entry(ControlPanelEntry {
                id,
                name,
                icon,
                cmd: argv,
                keywords,
            });
        }
    }

    // 2. Curated NFUA admin / Control Panel applets (`CP_EXTRA_IDS`)
    for fid in CP_EXTRA_IDS {
        if let Some(a) = cp_find_launcher(fid) {
            if program_exists(&a.exec) {
                let cmd = split_exec_tokens(&a.exec);
                if !cmd.is_empty() {
                    add_entry(ControlPanelEntry {
                        id: a.id,
                        name: a.name,
                        icon: a.icon,
                        cmd,
                        keywords: a.comment,
                    });
                }
            }
        }
    }

    // 3. Non-duplicated hardware / accessibility / printer tools from `/usr/share/applications`
    let sys_app_dir = Path::new("/usr/share/applications");
    if sys_app_dir.is_dir() {
        if let Ok(rd) = fs::read_dir(sys_app_dir) {
            let mut paths_v: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            paths_v.sort();
            for p in paths_v {
                let Some(fid) = p.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !fid.ends_with(".desktop") || CP_XFCE_DUP_IDS.contains(&fid) {
                    continue;
                }
                let Ok(raw) = fs::read_to_string(&p) else {
                    continue;
                };
                let is_cp_cat = raw.lines().any(|l| {
                    let t = l.trim();
                    if let Some(cats) = t.strip_prefix("Categories=") {
                        cats.split(';')
                            .any(|c| c == "X-XFCE-SettingsDialog" || c == "Printing")
                    } else {
                        false
                    }
                });
                if !is_cp_cat {
                    continue;
                }
                if let Some(a) = parse_desktop_file_opts(&p, true) {
                    let nl = a.name.trim().to_lowercase();
                    if CP_XFCE_DUP_NAMES.contains(&nl.as_str()) || !program_exists(&a.exec) {
                        continue;
                    }
                    let cmd = split_exec_tokens(&a.exec);
                    if !cmd.is_empty() {
                        add_entry(ControlPanelEntry {
                            id: a.id,
                            name: a.name,
                            icon: a.icon,
                            cmd,
                            keywords: a.comment,
                        });
                    }
                }
            }
        }
    }

    drop(add_entry);

    // Minimal fallback if run in an isolated test environment with no installed NFUA binaries
    if items.is_empty() {
        let defaults = [
            ("cpanel-system.desktop", "System", "nfua-settings-cp-system", vec!["nfua-settings", "--system"]),
            ("nfua-devmgr.desktop", "Device Manager", "nfua-devmgr", vec!["nfua-devmgr"]),
            ("nfua-diskmgmt.desktop", "Disk Management", "nfua-diskmgmt", vec!["nfua-diskmgmt"]),
            ("nfua-firewall.desktop", "NFUA Firewall", "nfua-firewall", vec!["nfua-firewall"]),
            ("nfua-fontmgr.desktop", "Fonts", "nfua-fontmgr", vec!["nfua-fontmgr"]),
            ("nfua-power.desktop", "Power Options", "nfua-power", vec!["nfua-power"]),
            ("nfua-programs.desktop", "Programs and Features", "nfua-programs", vec!["nfua-programs"]),
            ("nfua-services.desktop", "Services", "nfua-services", vec!["nfua-services"]),
            ("nfua-sound.desktop", "Sound", "nfua-sound", vec!["nfua-sound"]),
            ("nfua-accounts.desktop", "User Accounts", "nfua-accounts", vec!["nfua-accounts"]),
        ];
        for (id, name, icon, cmd) in defaults {
            items.insert(
                name.to_lowercase(),
                ControlPanelEntry {
                    id: id.into(),
                    name: name.into(),
                    icon: icon.into(),
                    cmd: cmd.into_iter().map(String::from).collect(),
                    keywords: String::new(),
                },
            );
        }
    }

    items.into_values().collect()
}

// ---------------------------------------------------------------------------
// Real PNG + SVG Icon Cache (Refreshed Live on R17 inotify)
// ---------------------------------------------------------------------------

pub fn category_icon_slug(category: &str) -> &'static str {
    match category.trim().to_lowercase().as_str() {
        "development" => "development",
        "games" => "games",
        "graphics" => "graphics",
        "help" | "education" => "help",
        "internet" | "network" | "nfua os links" => "internet",
        "multimedia" | "audiovideo" => "multimedia",
        "office" => "office",
        "settings" => "system",
        "system" | "nfua administrative tools" | "administrative tools" => {
            "nfua-administrative-tools"
        }
        "nfua system" => "nfua-system",
        "lost & found" => "lost-and-found",
        "utilities" | "utility" | "accessories" | "science" | "science & math" => "utilities",
        _ => "utilities",
    }
}

/// Resolve the exact crisp category PNG (`<slug>-<colourway>_<px>.png`) or SVG path.
pub fn resolve_category_icon_path(
    category: &str,
    colourway: &str,
    target_px: u32,
) -> Option<PathBuf> {
    let slug = category_icon_slug(category);
    let cw_list: Vec<&str> = match colourway {
        "nfua" => vec!["nfua", "multi"],
        "classic" => vec!["classic", "multi"],
        _ => vec!["multi", "nfua"],
    };
    const SIZES: &[u32] = &[
        16, 18, 20, 22, 24, 26, 28, 30, 32, 34, 36, 38, 40, 42, 44, 46, 48, 52, 56, 60, 64, 96,
        128, 192, 256,
    ];
    let mut size_order = Vec::with_capacity(SIZES.len() + 1);
    size_order.push(target_px);
    for &z in SIZES {
        if z >= target_px && !size_order.contains(&z) {
            size_order.push(z);
        }
    }
    for &z in SIZES.iter().rev() {
        if z < target_px && !size_order.contains(&z) {
            size_order.push(z);
        }
    }

    for root in startmenu_icons_roots() {
        let cat_dir = if root.join("category").is_dir() {
            root.join("category")
        } else {
            root
        };
        if !cat_dir.is_dir() {
            continue;
        }
        for &cw in &cw_list {
            for &sz in &size_order {
                let cand = cat_dir.join(format!("{slug}-{cw}_{sz}.png"));
                if cand.is_file() {
                    return Some(cand);
                }
            }
            let svg = cat_dir.join("svg").join(format!("{slug}-{cw}.svg"));
            if svg.is_file() {
                return Some(svg);
            }
        }
    }
    None
}

/// Resolve a bundled `NFUA OS Links` SVG/PNG icon from `icons/links/<name>.{svg,png}`.
pub fn resolve_link_icon_path(icon_name: &str) -> Option<PathBuf> {
    if icon_name.is_empty() || icon_name.contains('/') {
        return None;
    }
    for root in startmenu_icons_roots() {
        let links_dir = root.join("links");
        if !links_dir.is_dir() {
            continue;
        }
        for ext in ["svg", "png"] {
            let cand = links_dir.join(format!("{icon_name}.{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

pub struct IconCache {
    pub loader: IconLoader,
    cat_cache: HashMap<(String, u32), Option<IconPixmap>>,
    link_cache: HashMap<(String, u32), Option<IconPixmap>>,
}

impl IconCache {
    pub fn new() -> Self {
        Self {
            loader: IconLoader::new(),
            cat_cache: HashMap::new(),
            link_cache: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.loader.clear();
        self.cat_cache.clear();
        self.link_cache.clear();
    }

    pub fn load_scaled(&mut self, icon: &str, target_px: u32) -> Option<&IconPixmap> {
        self.loader.load(icon, target_px)
    }

    /// Load bundled NFUA OS Links SVG or active XDG theme icon (`web-browser`, `applications-games`, etc.).
    pub fn load_link_icon(&mut self, icon_name: &str, target_px: u32) -> Option<&IconPixmap> {
        let key = (icon_name.to_string(), target_px);
        if !self.link_cache.contains_key(&key) {
            let mut found = None;
            if let Some(p) = resolve_link_icon_path(icon_name) {
                found = icon_loader::decode_icon_file(&p, target_px);
            }
            if found.is_none() {
                found = self.loader.load(icon_name, target_px).cloned();
            }
            self.link_cache.insert(key.clone(), found);
        }
        self.link_cache.get(&key).and_then(|o| o.as_ref())
    }

    /// Load category icon PNG (`<slug>-<colourway>_<px>.png`) from installed NFUA assets or IconLoader.
    pub fn load_category(
        &mut self,
        category: &str,
        colourway: &str,
        target_px: u32,
    ) -> Option<&IconPixmap> {
        let slug = category_icon_slug(category);
        let key = (format!("{slug}-{colourway}"), target_px);
        if !self.cat_cache.contains_key(&key) {
            let mut found = resolve_category_icon_path(category, colourway, target_px)
                .and_then(|p| icon_loader::decode_icon_file(&p, target_px));
            if found.is_none() {
                let fallback_name = match slug {
                    "development" => "applications-development",
                    "games" => "applications-games",
                    "graphics" => "applications-graphics",
                    "internet" => "applications-internet",
                    "multimedia" => "applications-multimedia",
                    "office" => "applications-office",
                    "system" => "preferences-system",
                    "nfua-administrative-tools" | "nfua-system" => "applications-system",
                    "help" => "help-contents",
                    _ => "applications-utilities",
                };
                found = self.loader.load(fallback_name, target_px).cloned();
            }
            self.cat_cache.insert(key.clone(), found);
        }
        self.cat_cache.get(&key).and_then(|o| o.as_ref())
    }
}

// ---------------------------------------------------------------------------
// Native `searchd` Unix Socket Client + Enriched Local Fallback
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub kind: String,
    pub group: String,
    pub title: String,
    pub subtitle: String,
    pub path_or_id: String,
    pub icon: String,
    pub argv: Vec<String>,
    pub terminal: bool,
    pub searchd_key: String,
    pub from_searchd: bool,
}

impl SearchHit {
    pub fn fallback_icon(&self) -> &str {
        if !self.icon.is_empty() {
            return &self.icon;
        }
        match self.kind.as_str() {
            "folder" => "folder",
            "file" => "text-x-generic",
            "setting" | "control" => "preferences-system",
            "command" => "utilities-terminal",
            "calc" => "accessories-calculator",
            "url" => "web-browser",
            _ => "",
        }
    }
}

struct NfuaSettingPage {
    id: &'static str,
    title: &'static str,
    subtitle: &'static str,
    icon: &'static str,
    keywords: &'static str,
}

const NFUA_SETTINGS_PAGES: &[NfuaSettingPage] = &[
    NfuaSettingPage {
        id: "signin",
        title: "Sign-in options",
        subtitle: "Login screen, greeter & auto-login",
        icon: "nfua-greeter",
        keywords: "login screen greeter nfua-greeter autologin password lock screen accounts signin",
    },
    NfuaSettingPage {
        id: "display",
        title: "Display",
        subtitle: "NFUA Settings · System",
        icon: "preferences-desktop-display",
        keywords: "monitor resolution refresh rate scale dpi screen hdr",
    },
    NfuaSettingPage {
        id: "sound",
        title: "Sound",
        subtitle: "NFUA Settings · System",
        icon: "audio-volume-high",
        keywords: "audio volume speakers microphone headphones output input mixer",
    },
    NfuaSettingPage {
        id: "notifications",
        title: "Notifications & actions",
        subtitle: "NFUA Settings · System",
        icon: "preferences-desktop-notification",
        keywords: "action center alerts toast quiet hours focus assist",
    },
    NfuaSettingPage {
        id: "power",
        title: "Power & sleep",
        subtitle: "NFUA Settings · System",
        icon: "preferences-system-power",
        keywords: "battery suspend hibernate shutdown power button energy",
    },
    NfuaSettingPage {
        id: "storage",
        title: "Storage",
        subtitle: "NFUA Settings · System",
        icon: "drive-harddisk",
        keywords: "disks drives space cleanup backup",
    },
    NfuaSettingPage {
        id: "personalisation",
        title: "Personalisation",
        subtitle: "NFUA Settings · Appearance",
        icon: "preferences-desktop-theme",
        keywords: "background wallpaper colors accent dark light theme style corners",
    },
    NfuaSettingPage {
        id: "taskbar",
        title: "Taskbar",
        subtitle: "NFUA Settings · Personalisation",
        icon: "nfua-taskbar",
        keywords: "panel clock tray alignment start button autohide",
    },
    NfuaSettingPage {
        id: "start",
        title: "Start Menu settings",
        subtitle: "NFUA Settings · Personalisation",
        icon: "nfua-startmenu",
        keywords: "start menu classic modern layout pinned folders recent",
    },
    NfuaSettingPage {
        id: "fonts",
        title: "Fonts",
        subtitle: "NFUA Settings · Personalisation",
        icon: "preferences-desktop-font",
        keywords: "typeface antialiasing smoothing text rendering",
    },
    NfuaSettingPage {
        id: "network",
        title: "Network & Internet",
        subtitle: "NFUA Settings · Network",
        icon: "preferences-system-network",
        keywords: "wifi ethernet vpn proxy sharing smb",
    },
    NfuaSettingPage {
        id: "mouse",
        title: "Mouse",
        subtitle: "NFUA Settings · Devices",
        icon: "input-mouse",
        keywords: "pointer cursor wheel scroll speed sensitivity flat",
    },
    NfuaSettingPage {
        id: "typing",
        title: "Typing & Keyboard",
        subtitle: "NFUA Settings · Devices",
        icon: "input-keyboard",
        keywords: "keyboard layout language shortcuts ukrainian english",
    },
    NfuaSettingPage {
        id: "dateandtime",
        title: "Date & time",
        subtitle: "NFUA Settings · Time & Language",
        icon: "preferences-system-time",
        keywords: "clock timezone calendar ntp",
    },
    NfuaSettingPage {
        id: "region",
        title: "Region & language",
        subtitle: "NFUA Settings · Time & Language",
        icon: "preferences-desktop-locale",
        keywords: "locale country format language",
    },
    NfuaSettingPage {
        id: "defaultapps",
        title: "Default apps",
        subtitle: "NFUA Settings · Apps",
        icon: "preferences-desktop-default-applications",
        keywords: "browser file associations mime open with",
    },
    NfuaSettingPage {
        id: "startup",
        title: "Startup apps",
        subtitle: "NFUA Settings · Apps",
        icon: "nfua-startup",
        keywords: "autostart boot login programs daemon",
    },
    NfuaSettingPage {
        id: "about",
        title: "About & System",
        subtitle: "NFUA Settings · System",
        icon: "dialog-information",
        keywords: "specs hardware cpu gpu ram hostname version os info",
    },
    NfuaSettingPage {
        id: "update",
        title: "Update & Security",
        subtitle: "NFUA Settings · Security",
        icon: "system-software-update",
        keywords: "firewall security patches updates",
    },
];

fn shorten_home_path(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let home = home_dir().to_string_lossy().trim_end_matches('/').to_string();
    if !home.is_empty() && raw == home {
        "~".into()
    } else if !home.is_empty() && raw.starts_with(&format!("{home}/")) {
        format!("~{}", &raw[home.len()..])
    } else {
        raw.to_string()
    }
}

fn group_priority(group: &str) -> usize {
    match group {
        "Answers" => 0,
        "Programs" => 1,
        "Settings" => 2,
        "Control Panel" => 3,
        "Commands" => 4,
        "Folders" => 5,
        "Files" => 6,
        "Web" => 7,
        _ => 8,
    }
}

fn group_cap(group: &str) -> usize {
    match group {
        "Answers" => 2,
        "Programs" => 7,
        "Settings" => 5,
        "Control Panel" => 4,
        "Commands" => 3,
        "Folders" => 5,
        "Files" => 8,
        "Web" => 2,
        _ => 5,
    }
}

fn normalize_kind_and_group(raw_type: &str, raw_cat: &str) -> (&'static str, &'static str) {
    let t = raw_type.trim().to_ascii_lowercase();
    let c = raw_cat.trim().to_ascii_lowercase();
    match t.as_str() {
        "calc" | "answer" => ("calc", "Answers"),
        "app" | "program" | "apps" | "programs" => ("app", "Programs"),
        "setting" | "settings" => ("setting", "Settings"),
        "control" | "cpanel" => ("control", "Control Panel"),
        "command" | "cmd" | "commands" => ("command", "Commands"),
        "folder" | "dir" | "directory" | "folders" => ("folder", "Folders"),
        "url" => ("url", "Web"),
        "web" => ("web", "Web"),
        _ => match c.as_str() {
            "answers" => ("calc", "Answers"),
            "apps" | "programs" => ("app", "Programs"),
            "settings" => ("setting", "Settings"),
            "control" => ("control", "Control Panel"),
            "commands" => ("command", "Commands"),
            "folders" => ("folder", "Folders"),
            "web" => ("web", "Web"),
            _ => ("file", "Files"),
        },
    }
}

fn parse_searchd_item(item: &Value, default_cat: &str) -> Option<SearchHit> {
    let obj = item.as_object()?;
    let title = obj
        .get("name")
        .or_else(|| obj.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return None;
    }
    let raw_type = obj
        .get("type")
        .or_else(|| obj.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw_cat = obj
        .get("cat")
        .or_else(|| obj.get("group"))
        .and_then(Value::as_str)
        .unwrap_or(default_cat);
    let (kind, group) = normalize_kind_and_group(raw_type, raw_cat);
    // Skip generic "See web results" fallback rows inside Start Menu search
    if kind == "web" {
        return None;
    }

    let desktop = obj.get("desktop").and_then(Value::as_str).unwrap_or("");
    let path = obj
        .get("path")
        .or_else(|| obj.get("target"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let dir = obj.get("dir").and_then(Value::as_str).unwrap_or("");
    let url = obj.get("url").and_then(Value::as_str).unwrap_or("");
    let value = obj.get("value").and_then(Value::as_str).unwrap_or("");
    let key = obj.get("key").and_then(Value::as_str).unwrap_or("");

    let desktop_base = if !desktop.is_empty() {
        Path::new(desktop)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(desktop)
    } else {
        ""
    };

    let path_or_id = match kind {
        "app" => {
            if !desktop_base.is_empty() {
                desktop_base.to_string()
            } else {
                obj.get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| (!path.is_empty()).then_some(path))
                    .unwrap_or(&title)
                    .to_string()
            }
        }
        "calc" => {
            if !value.is_empty() {
                value.to_string()
            } else {
                title.trim_start_matches('=').trim().to_string()
            }
        }
        "url" => {
            if !url.is_empty() {
                url.to_string()
            } else {
                title.clone()
            }
        }
        "file" | "folder" => {
            if !path.is_empty() {
                path.to_string()
            } else {
                title.clone()
            }
        }
        _ => {
            if !desktop_base.is_empty() {
                desktop_base.to_string()
            } else if let Some(id) = obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())
            {
                id.to_string()
            } else if !path.is_empty() {
                path.to_string()
            } else if !key.is_empty() {
                key.to_string()
            } else {
                title.clone()
            }
        }
    };

    let raw_sub = obj
        .get("sub")
        .or_else(|| obj.get("subtitle"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let subtitle = if !raw_sub.is_empty() {
        raw_sub.to_string()
    } else if matches!(kind, "file" | "folder") {
        let parent = if !dir.is_empty() {
            dir.to_string()
        } else {
            Path::new(path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        shorten_home_path(&parent)
    } else if kind == "setting" {
        "Settings".into()
    } else if kind == "control" {
        "Control Panel".into()
    } else if kind == "command" {
        "Run command".into()
    } else {
        String::new()
    };

    let mut argv: Vec<String> = obj
        .get("argv")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    if argv.is_empty() {
        if let Some(ex) = obj.get("exec").and_then(Value::as_str) {
            argv = split_exec_tokens(ex);
        }
    }
    let terminal = obj
        .get("terminal")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let icon = obj
        .get("icon")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    Some(SearchHit {
        kind: kind.into(),
        group: group.into(),
        title,
        subtitle,
        path_or_id,
        icon,
        argv,
        terminal,
        searchd_key: key.to_string(),
        from_searchd: true,
    })
}

fn organize_grouped_hits(raw_hits: Vec<SearchHit>, limit: usize) -> Vec<SearchHit> {
    // Track program/setting desktop IDs & names so we suppress duplicate `.desktop` files in Files
    let mut prog_ids: HashSet<String> = HashSet::new();
    let mut prog_names: HashSet<String> = HashSet::new();
    for h in &raw_hits {
        if matches!(h.kind.as_str(), "app" | "setting" | "control") {
            prog_ids.insert(h.path_or_id.to_lowercase());
            prog_names.insert(h.title.trim().to_lowercase());
        }
    }

    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut buckets: BTreeMap<usize, Vec<SearchHit>> = BTreeMap::new();

    for hit in raw_hits {
        if hit.kind == "file" && hit.path_or_id.to_ascii_lowercase().ends_with(".desktop") {
            let base = Path::new(&hit.path_or_id)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_lowercase();
            let stem = base.strip_suffix(".desktop").unwrap_or(&base);
            if prog_ids.contains(&base) || prog_names.contains(stem) {
                continue;
            }
        }
        let dedup_key = if !hit.searchd_key.is_empty() {
            hit.searchd_key.to_lowercase()
        } else {
            format!(
                "{}:{}:{}",
                hit.kind,
                hit.path_or_id.to_lowercase(),
                hit.title.to_lowercase()
            )
        };
        if !seen_keys.insert(dedup_key) {
            continue;
        }
        let prio = group_priority(&hit.group);
        let cap = group_cap(&hit.group);
        let entry = buckets.entry(prio).or_default();
        if entry.len() < cap {
            entry.push(hit);
        }
    }

    let mut out = Vec::new();
    for (_prio, list) in buckets {
        for hit in list {
            if out.len() >= limit {
                return out;
            }
            out.push(hit);
        }
    }
    out
}

/// Parse ANY `nfua-searchd` wire reply format (`flat` `items`, grouped `best`+`groups`, or legacy `results`).
pub fn parse_searchd_response(v: &Value, limit: usize) -> Vec<SearchHit> {
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        return Vec::new();
    }
    let mut raw_hits = Vec::new();
    if let Some(items) = v.get("items").and_then(Value::as_array) {
        if !items.is_empty() {
            for item in items {
                if let Some(hit) = parse_searchd_item(item, "") {
                    raw_hits.push(hit);
                }
            }
        }
    }
    if raw_hits.is_empty() {
        if let Some(best) = v.get("best").filter(|b| b.is_object()) {
            if let Some(hit) = parse_searchd_item(best, "") {
                raw_hits.push(hit);
            }
        }
        if let Some(groups) = v.get("groups").and_then(Value::as_array) {
            for g in groups {
                let gcat = g.get("cat").and_then(Value::as_str).unwrap_or("");
                if let Some(arr) = g.get("items").and_then(Value::as_array) {
                    for item in arr {
                        if let Some(hit) = parse_searchd_item(item, gcat) {
                            raw_hits.push(hit);
                        }
                    }
                }
            }
        }
    }
    if raw_hits.is_empty() {
        if let Some(arr) = v.get("results").and_then(Value::as_array) {
            for item in arr {
                if let Some(hit) = parse_searchd_item(item, "") {
                    raw_hits.push(hit);
                }
            }
        }
    }
    organize_grouped_hits(raw_hits, limit)
}

pub fn query_searchd(query: &str, limit: usize) -> Option<Vec<SearchHit>> {
    let q = query.trim();
    if q.is_empty() {
        return Some(Vec::new());
    }
    let sock = searchd_socket_path();
    if !sock.exists() {
        return None;
    }
    let mut stream = UnixStream::connect(&sock).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
    let req = json!({
        "op": "search",
        "id": 1,
        "q": q,
        "cat": "all",
        "flat": true,
        "limit": limit.max(40),
    });
    let mut line = serde_json::to_string(&req).ok()?;
    line.push('\n');
    stream.write_all(line.as_bytes()).ok()?;
    let mut reader = BufReader::new(stream);
    let mut resp = String::new();
    reader.read_line(&mut resp).ok()?;
    let v: Value = serde_json::from_str(resp.trim()).ok()?;
    Some(parse_searchd_response(&v, limit))
}

/// Fire-and-forget usage boost notification to `nfua-searchd` when a search result is launched.
pub fn notify_searchd_opened(key: &str, name: &str, query: &str) {
    if key.is_empty() {
        return;
    }
    let sock = searchd_socket_path();
    if !sock.exists() {
        return;
    }
    if let Ok(mut stream) = UnixStream::connect(&sock) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(80)));
        let req = json!({
            "op": "opened",
            "key": key,
            "name": name,
            "q": query,
        });
        if let Ok(mut line) = serde_json::to_string(&req) {
            line.push('\n');
            let _ = stream.write_all(line.as_bytes());
        }
    }
}

fn bounded_edit_dist(a: &str, b: &str, max_d: usize) -> usize {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let m = ac.len();
    let n = bc.len();
    if m.abs_diff(n) > max_d {
        return max_d + 1;
    }
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut cur = vec![0usize; n + 1];
    for i in 1..=m {
        cur[0] = i;
        let mut row_min = cur[0];
        for j in 1..=n {
            let cost = usize::from(ac[i - 1] != bc[j - 1]);
            cur[j] = (prev[j] + 1)
                .min(cur[j - 1] + 1)
                .min(prev[j - 1] + cost);
            if cur[j] < row_min {
                row_min = cur[j];
            }
        }
        if row_min > max_d {
            return max_d + 1;
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[n]
}

fn score_local_candidate(q: &str, qwords: &[&str], primary: &str, secondary: &str) -> i32 {
    let p_l = primary.to_lowercase();
    let s_l = secondary.to_lowercase();
    if p_l == q {
        return 100;
    }
    if p_l.starts_with(q) {
        return 85;
    }
    let p_words: Vec<&str> = p_l
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if p_words.iter().any(|w| w.starts_with(q)) {
        return 75;
    }
    if p_l.contains(q) {
        return 65;
    }
    if !qwords.is_empty() && qwords.len() > 1 {
        let hay = format!("{p_l} {s_l}");
        if qwords.iter().all(|w| hay.contains(w)) {
            return 58;
        }
    }
    let s_words: Vec<&str> = s_l
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if s_words.iter().any(|w| *w == q) {
        return 54;
    }
    if s_words.iter().any(|w| w.starts_with(q)) {
        return 48;
    }
    if s_l.contains(q) {
        return 42;
    }
    // Lightweight fuzzy typo tolerance (full-word edit distance <= 1 for queries >= 4 chars)
    let q_chars = q.chars().count();
    if q_chars >= 4 && qwords.len() == 1 {
        let q0 = q.chars().next();
        for w in p_words.iter().chain(s_words.iter()) {
            let w_chars = w.chars().count();
            if w_chars.abs_diff(q_chars) > 1 {
                continue;
            }
            if w.chars().next() != q0 {
                continue;
            }
            if bounded_edit_dist(q, w, 1) <= 1 {
                return 30;
            }
        }
    }
    0
}

fn exec_basename(exec_line: &str) -> String {
    let toks = split_exec_tokens(exec_line);
    let Some(first) = toks.first() else {
        return String::new();
    };
    Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first)
        .to_string()
}

pub fn local_search(
    apps: &[DesktopApp],
    cp_items: &[ControlPanelEntry],
    query: &str,
    limit: usize,
) -> Vec<SearchHit> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let qwords: Vec<&str> = q
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();

    let mut scored_apps: Vec<(i32, &DesktopApp)> = Vec::new();
    for app in apps {
        let exec_bin = exec_basename(&app.exec);
        let secondary = format!(
            "{} {} {} {} {}",
            app.generic,
            app.comment,
            app.keywords.replace(';', " "),
            exec_bin,
            app.id.strip_suffix(".desktop").unwrap_or(&app.id),
        );
        let score = score_local_candidate(&q, &qwords, &app.name, &secondary);
        if score > 0 {
            scored_apps.push((score, app));
        }
    }
    scored_apps.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));

    let mut scored_settings: Vec<(i32, &NfuaSettingPage)> = Vec::new();
    for page in NFUA_SETTINGS_PAGES {
        let secondary = format!("{} {} {}", page.subtitle, page.keywords, page.id);
        let score = score_local_candidate(&q, &qwords, page.title, &secondary);
        if score > 0 {
            scored_settings.push((score, page));
        }
    }
    scored_settings.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.title.cmp(&b.1.title)));

    let mut scored_cp: Vec<(i32, &ControlPanelEntry)> = Vec::new();
    for cp in cp_items {
        let cmd_bin = cp
            .cmd
            .first()
            .and_then(|s| Path::new(s).file_name().and_then(|f| f.to_str()))
            .unwrap_or("");
        let secondary = format!("{} {} {}", cp.keywords, cmd_bin, cp.id);
        let score = score_local_candidate(&q, &qwords, &cp.name, &secondary);
        if score > 0 {
            scored_cp.push((score, cp));
        }
    }
    scored_cp.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));

    let mut raw = Vec::new();
    for (_, app) in scored_apps {
        let sub = if !app.generic.is_empty() {
            app.generic.clone()
        } else {
            app.category.clone()
        };
        raw.push(SearchHit {
            kind: "app".into(),
            group: "Programs".into(),
            title: app.name.clone(),
            subtitle: sub,
            path_or_id: app.id.clone(),
            icon: app.icon.clone(),
            argv: split_exec_tokens(&app.exec),
            terminal: app.terminal,
            searchd_key: String::new(),
            from_searchd: false,
        });
    }
    for (_, page) in scored_settings {
        let bin = find_command("nfua-settings")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "nfua-settings".into());
        raw.push(SearchHit {
            kind: "setting".into(),
            group: "Settings".into(),
            title: page.title.into(),
            subtitle: page.subtitle.into(),
            path_or_id: format!("settings:{}", page.id),
            icon: page.icon.into(),
            argv: vec![bin, "--page".into(), page.id.into()],
            terminal: false,
            searchd_key: String::new(),
            from_searchd: false,
        });
    }
    for (_, cp) in scored_cp {
        raw.push(SearchHit {
            kind: "control".into(),
            group: "Control Panel".into(),
            title: cp.name.clone(),
            subtitle: "Control Panel".into(),
            path_or_id: cp.id.clone(),
            icon: cp.icon.clone(),
            argv: cp.cmd.clone(),
            terminal: false,
            searchd_key: String::new(),
            from_searchd: false,
        });
    }
    organize_grouped_hits(raw, limit)
}

/// Merge live `nfua-searchd` hits with high-value local Settings / Control Panel / App hits
/// that aren't already represented (e.g. `"greet"` finds both searchd files/folders AND Sign-in options).
pub fn merge_searchd_and_local(
    searchd_hits: Vec<SearchHit>,
    local_hits: Vec<SearchHit>,
    limit: usize,
) -> Vec<SearchHit> {
    let mut existing_titles: HashSet<String> = HashSet::new();
    let mut existing_ids: HashSet<String> = HashSet::new();
    for h in &searchd_hits {
        existing_titles.insert(h.title.trim().to_lowercase());
        existing_ids.insert(h.path_or_id.trim().to_lowercase());
    }
    let mut combined = searchd_hits;
    for lh in local_hits {
        let tl = lh.title.trim().to_lowercase();
        let idl = lh.path_or_id.trim().to_lowercase();
        if existing_titles.contains(&tl) || existing_ids.contains(&idl) {
            continue;
        }
        existing_titles.insert(tl);
        existing_ids.insert(idl);
        combined.push(lh);
    }
    organize_grouped_hits(combined, limit)
}

/// Launch a `.desktop` `Exec=` line without a shell. Quoted arguments (`"a b"`, `'a b'` as
/// written by [`make_pin`]) stay one argv entry; field codes (`%f`, `%U` …) are dropped.
pub fn spawn_desktop_exec(exec: &str, workdir: &str, terminal: bool) {
    let parts = split_exec_tokens(exec);
    if let Some((cmd, args)) = parts.split_first() {
        let mut c = if terminal {
            let mut tc = Command::new("xfce4-terminal");
            tc.arg("-x").arg(cmd).args(args);
            tc
        } else {
            let mut nc = Command::new(cmd);
            nc.args(args);
            nc
        };
        if !workdir.is_empty() && Path::new(workdir).is_dir() {
            c.current_dir(workdir);
        }
        let _ = paths::spawn_reaped(&mut c);
    }
}

/// Launch a `.desktop` command with elevated privileges via `pkexec`, forwarding X11 display
/// environment (`DISPLAY`, `XAUTHORITY`) so graphical apps open cleanly on the active session.
pub fn spawn_desktop_exec_as_admin(exec: &str, workdir: &str, terminal: bool) {
    let parts = split_exec_tokens(exec);
    let Some((cmd, args)) = parts.split_first() else {
        return;
    };
    let mut c = Command::new("pkexec");
    let display = env::var("DISPLAY").ok().filter(|v| !v.is_empty());
    let xauth = env::var("XAUTHORITY").ok().filter(|v| !v.is_empty());
    if display.is_some() || xauth.is_some() {
        c.arg("env");
        if let Some(d) = display {
            c.arg(format!("DISPLAY={d}"));
        }
        if let Some(x) = xauth {
            c.arg(format!("XAUTHORITY={x}"));
        }
    }
    if terminal {
        c.arg("xfce4-terminal").arg("-x").arg(cmd).args(args);
    } else {
        c.arg(cmd).args(args);
    }
    if !workdir.is_empty() && Path::new(workdir).is_dir() {
        c.current_dir(workdir);
    }
    let _ = paths::spawn_reaped(&mut c);
}
