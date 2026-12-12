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

use nfua_common_rs::i18n::{self, MsgKey};
use nfua_common_rs::icon_loader::{self, IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Value};

use crate::mounts::{self, Probe};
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
    /// Display name in the UI language (`Name[ll]`, or the phrase table for built-in apps).
    pub name: String,
    /// The untranslated `Name=`, kept so search matches it too.
    pub name_en: String,
    pub generic: String,
    pub exec: String,
    pub icon: String,
    pub category: String,
    pub categories: Vec<String>,
    pub comment: String,
    pub keywords: String,
    /// Untranslated GenericName / Comment / Keywords where the shown ones differ (search only).
    pub search_alt: String,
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
    "nfua-terminal.desktop",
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
    list.sort_by_key(|a| name_sort_key(&a.name));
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
                return i18n::tr(lbl).to_string();
            }
        }
        for (cat, lbl) in map {
            if sets.iter().any(|s| s.contains(cat)) {
                return i18n::tr(lbl).to_string();
            }
        }
    }
    i18n::tr("New folder").to_string()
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

/// Largest `.desktop` file we read. Real entries are a few KiB; the biggest shipped ones
/// (dozens of translations and actions) stay well under 64 KiB.
pub const DESKTOP_FILE_MAX: u64 = 256 * 1024;

/// Read a small regular text file without ever blocking or reading without bound.
///
/// Symlinks are followed, but FIFOs, sockets and devices are refused: once by `stat` so they
/// are never even opened, and again by `fstat` on the opened fd so a swap in between cannot
/// slip through. The open is non-blocking (a FIFO swapped in still cannot stall us), and at
/// most `cap + 1` bytes are read so a file growing after the check is still caught.
pub fn read_text_bounded(path: &Path, cap: u64) -> Option<String> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let pre = fs::metadata(path).ok()?;
    if !pre.is_file() || pre.len() > cap {
        return None;
    }
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let md = f.metadata().ok()?;
    if !md.is_file() || md.len() > cap {
        return None;
    }
    let mut buf = Vec::with_capacity(md.len() as usize);
    f.take(cap + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > cap {
        return None;
    }
    String::from_utf8(buf).ok()
}

/// XDG desktop-file ID: the path below the `applications/` dir with `/` turned into `-`
/// (`kde4/foo.desktop` -> `kde4-foo.desktop`).
pub fn desktop_file_id(apps_dir: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(apps_dir).ok()?;
    let parts = rel
        .components()
        .map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<&str>>>()?;
    (!parts.is_empty()).then(|| parts.join("-"))
}

pub fn parse_desktop_file(path: &Path) -> Option<DesktopApp> {
    parse_desktop_file_opts(path, false)
}

/// Parse a `.desktop` file whose ID is its file name (pins, explicit paths, top-level dirs).
pub fn parse_desktop_file_opts(path: &Path, allow_hidden: bool) -> Option<DesktopApp> {
    let id = path.file_name()?.to_string_lossy().to_string();
    let raw = read_text_bounded(path, DESKTOP_FILE_MAX)?;
    parse_desktop_entry(&raw, path, id, allow_hidden)
}

/// XDG `Key[locale]` suffixes for a UI language, best first: `pt-BR` -> `pt_BR`, `pt`;
/// `zh-Hans` -> `zh_CN`, `zh`.
pub fn desktop_locale_keys(code: &str) -> Vec<String> {
    let mut parts = code.split(['-', '_']);
    let lang = parts.next().unwrap_or("").to_ascii_lowercase();
    if lang.is_empty() {
        return Vec::new();
    }
    let mut keys = Vec::new();
    for sub in parts {
        let region = match (lang.as_str(), sub.to_ascii_lowercase().as_str()) {
            ("zh", "hans") => Some("CN".to_string()),
            ("zh", "hant") => Some("TW".to_string()),
            (_, s) if s.len() == 2 && s.bytes().all(|b| b.is_ascii_alphabetic()) => {
                Some(s.to_ascii_uppercase())
            }
            _ => None,
        };
        if let Some(r) = region {
            keys.push(format!("{lang}_{r}"));
        }
    }
    keys.push(lang);
    keys
}

/// Best localized value of one key seen so far: an exact match ranks by its position in the
/// wanted list; a same-language variant (`Name[uk_UA]` for `uk`) is the last resort.
#[derive(Default)]
struct LocalizedValue {
    best: Option<(usize, String)>,
}

impl LocalizedValue {
    fn offer(&mut self, locale_tag: &str, value: &str, wanted: &[String]) {
        if value.is_empty() || wanted.is_empty() {
            return;
        }
        // `.encoding` never matters; a `@modifier` variant only matches a UI language with that
        // modifier, and none of ours has one.
        let tag = locale_tag.split('.').next().unwrap_or("");
        if tag.contains('@') {
            return;
        }
        let rank = if let Some(i) = wanted.iter().position(|w| w == tag) {
            i
        } else if tag.split('_').next() == wanted.last().map(String::as_str) {
            wanted.len()
        } else {
            return;
        };
        if self.best.as_ref().is_none_or(|(r, _)| rank < *r) {
            self.best = Some((rank, value.to_string()));
        }
    }

    fn take(self) -> Option<String> {
        self.best.map(|(_, v)| v)
    }
}

/// Launchers shipped with NFUA OS (`nfua-*` / `io.github.nfuaos.*` ids or an `nfua-*` command).
/// Their English strings are in the shared phrase table, so they can be shown translated even
/// when the `.desktop` file has no `Name[ll]`.
pub fn is_builtin_launcher(id: &str, exec: &str) -> bool {
    let id = id.strip_suffix(".desktop").unwrap_or(id);
    id.starts_with("nfua-")
        || id.starts_with("io.github.nfuaos.")
        || exec_basename(exec).starts_with("nfua-")
}

/// `en` translated through the phrase table for `locale`, if it has an entry.
fn phrase_for(locale: &str, en: &str) -> Option<String> {
    if en.is_empty() {
        return None;
    }
    match i18n::tr_dyn_locale(locale, en) {
        std::borrow::Cow::Borrowed(t) if t != en => Some(t.to_string()),
        _ => None,
    }
}

/// Collation key for menu sorting by the displayed name: case-insensitive, with the Ukrainian
/// letters Ґ, Є, І, Ї in alphabet order (plain code points put them after Я).
pub fn name_sort_key(name: &str) -> Vec<u32> {
    const UK: &str = "абвгґдеєжзиіїйклмнопрстуфхцчшщьюя";
    name.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match UK.chars().position(|u| u == c) {
            Some(i) => ('а' as u32) << 8 | i as u32,
            None => (c as u32) << 8,
        })
        .collect()
}

pub fn parse_desktop_entry(
    raw: &str,
    path: &Path,
    id: String,
    allow_hidden: bool,
) -> Option<DesktopApp> {
    parse_desktop_entry_in(raw, path, id, allow_hidden, i18n::current_locale())
}

/// [`parse_desktop_entry`] for an explicit UI language (`uk`, `pt-BR`, ...).
pub fn parse_desktop_entry_in(
    raw: &str,
    path: &Path,
    id: String,
    allow_hidden: bool,
    locale: &str,
) -> Option<DesktopApp> {
    let wanted = desktop_locale_keys(locale);
    let mut name_l = LocalizedValue::default();
    let mut generic_l = LocalizedValue::default();
    let mut comment_l = LocalizedValue::default();
    let mut keywords_l = LocalizedValue::default();
    let mut action_names_l: BTreeMap<String, LocalizedValue> = BTreeMap::new();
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
        let localized = key
            .strip_suffix(']')
            .and_then(|k| k.split_once('['));
        if let Some((base, tag)) = localized {
            if section == "Desktop Entry" {
                let slot = match base {
                    "Name" => &mut name_l,
                    "GenericName" => &mut generic_l,
                    "Comment" => &mut comment_l,
                    "Keywords" => &mut keywords_l,
                    _ => continue,
                };
                slot.offer(tag, val, &wanted);
            } else if let Some(aid) = section.strip_prefix("Desktop Action ") {
                if base == "Name" {
                    action_names_l
                        .entry(aid.to_string())
                        .or_default()
                        .offer(tag, val, &wanted);
                }
            }
            continue;
        }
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
    // Shown strings: `Key[ll]` from the file, else (built-in launchers only) the phrase table.
    let builtin = is_builtin_launcher(&id, &exec);
    let show = |loc: LocalizedValue, en: &str| -> String {
        loc.take()
            .or_else(|| builtin.then(|| phrase_for(locale, en)).flatten())
            .unwrap_or_else(|| en.to_string())
    };
    let name_en = name;
    let name = show(name_l, &name_en);
    let generic_shown = show(generic_l, &generic);
    let comment_shown = show(comment_l, &comment);
    let keywords_shown = keywords_l.take().unwrap_or_else(|| keywords.clone());
    let search_alt = [
        (&generic, &generic_shown),
        (&comment, &comment_shown),
        (&keywords, &keywords_shown),
    ]
    .iter()
    .filter(|(en, shown)| en != shown && !en.is_empty())
    .map(|(en, _)| en.replace(';', " "))
    .collect::<Vec<_>>()
    .join(" ");
    let mut actions = Vec::new();
    for aid in action_ids {
        if let Some((aname, aexec, aicon)) = action_sections.remove(&aid) {
            if !aname.is_empty() && !aexec.is_empty() {
                let aname = show(action_names_l.remove(&aid).unwrap_or_default(), &aname);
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
        name_en,
        generic: generic_shown,
        exec,
        icon,
        category,
        categories,
        comment: comment_shown,
        keywords: keywords_shown,
        search_alt,
        path: path.to_path_buf(),
        workdir,
        terminal,
        actions,
    })
}

fn walk_desktop_dir(
    apps_dir: &Path,
    dir: &Path,
    depth: usize,
    seen: &mut HashMap<String, Option<DesktopApp>>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            if depth > 0 {
                walk_desktop_dir(apps_dir, &p, depth - 1, seen);
            }
        } else if p.extension().and_then(|e| e.to_str()) == Some("desktop") {
            let Some(id) = desktop_file_id(apps_dir, &p) else {
                continue;
            };
            if seen.contains_key(&id) {
                continue;
            }
            // Per XDG Desktop Entry spec, a higher-precedence `.desktop` file (e.g. Hidden=true
            // or NoDisplay=true in ~/.local/share/applications) MUST shadow the same ID in
            // lower-precedence directories such as /usr/share/applications. An unreadable
            // entry (FIFO, device, oversized) still claims its ID so it shadows nothing below.
            let parsed = read_text_bounded(&p, DESKTOP_FILE_MAX)
                .and_then(|raw| parse_desktop_entry(&raw, &p, id.clone(), false))
                .filter(|app| program_exists(&app.exec));
            seen.insert(id, parsed);
        }
    }
}

pub fn scan_desktop_apps() -> Vec<DesktopApp> {
    let mut seen: HashMap<String, Option<DesktopApp>> = HashMap::new();
    for dir in xdg_application_dirs() {
        if dir.is_dir() {
            walk_desktop_dir(&dir, &dir, 4, &mut seen);
        }
    }
    // Include Start Menu's own `Control Panel` launcher in `NFUA System` if present
    for root in startmenu_icons_roots() {
        if let Some(base) = root.parent() {
            let cp_desk = base.join("menus/applications/nfua-startmenu-control-panel.desktop");
            if cp_desk.is_file() && !seen.contains_key("nfua-startmenu-control-panel.desktop") {
                let parsed = parse_desktop_file_opts(&cp_desk, false)
                    .filter(|app| program_exists(&app.exec));
                seen.insert("nfua-startmenu-control-panel.desktop".to_string(), parsed);
            }
        }
    }
    let mut apps: Vec<DesktopApp> = seen.into_values().flatten().collect();
    apps.sort_by_key(|a| name_sort_key(&a.name));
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
        let Some(raw) = read_text_bounded(&p, DESKTOP_FILE_MAX) else {
            continue;
        };
        if let Some(app) = parse_desktop_entry(&raw, &p, fname.to_string(), true) {
            // Drop a pin whose X-NFUA-Pin-Path target is gone. A target on a share is kept
            // unchecked: this runs on every open, and a stat there can hang on an offline share.
            let target_ok = raw
                .lines()
                .find_map(|l| l.trim().strip_prefix("X-NFUA-Pin-Path="))
                .map(|t| {
                    let t = t.trim();
                    t.is_empty() || !matches!(mounts::probe(Path::new(t)), Probe::Missing)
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
            .then_with(|| name_sort_key(&a.name).cmp(&name_sort_key(&b.name)))
    });
    recent.truncate(room);

    // 2. MORE backfill (terminal, calc, notepad, settings, paint, photoviewer). Each slot lists
    //    alternatives in preference order; the first installed one wins, so a system with both
    //    the NFUA and the legacy desktop's tool never gets two terminals / two settings apps.
    let more_ids: [&[&str]; 6] = [
        &["nfua-terminal.desktop", "xfce4-terminal.desktop"],
        &["nfua-calc.desktop"],
        &["nfua-notepad.desktop"],
        &["nfua-settings.desktop", "xfce-settings-manager.desktop"],
        &["nfua-paint.desktop"],
        &["nfua-photoviewer.desktop"],
    ];
    let mut recent_ids: HashSet<&str> = recent.iter().map(|a| a.id.as_str()).collect();
    let target_backfill = room.min(4);
    for alts in more_ids {
        if recent.len() >= target_backfill {
            break;
        }
        if let Some(&app) = alts.iter().find_map(|mid| by_id.get(mid)) {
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

    kids.sort_by_key(|a| name_sort_key(&a.name));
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
    xdg_application_dirs()
        .iter()
        .find_map(|dir| resolve_desktop_id_in(dir, lid, 4))
}

/// Find the file for desktop-file ID `id` below `dir`, where each `-` may stand for a `/`
/// (`kde4-foo.desktop` is `kde4-foo.desktop` or `kde4/foo.desktop`). Only real subdirs are
/// descended, so this costs one `stat` per candidate dir.
fn resolve_desktop_id_in(dir: &Path, id: &str, depth: usize) -> Option<PathBuf> {
    let p = dir.join(id);
    if p.is_file() {
        return Some(p);
    }
    if depth == 0 {
        return None;
    }
    id.match_indices('-').find_map(|(i, _)| {
        let (head, tail) = (&id[..i], &id[i + 1..]);
        if head.is_empty() || tail.is_empty() || head == "." || head == ".." {
            return None;
        }
        let sub = dir.join(head);
        sub.is_dir()
            .then(|| resolve_desktop_id_in(&sub, tail, depth - 1))
            .flatten()
    })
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
        let ids = xdg_application_dirs()
            .into_iter()
            .filter_map(|d| fs::canonicalize(d).ok())
            .filter_map(|d| desktop_file_id(&d, &path));
        for id in path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .into_iter()
            .chain(ids)
        {
            if let Some(inst) = installed_launcher_path(&id) {
                if fs::canonicalize(inst).ok().as_deref() == Some(path.as_path()) {
                    return Some(id);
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
        (base, format!("xdg-open {quoted}"), recent_file_icon(&path).to_string())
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

// ---------------------------------------------------------------------------
// Recent Items File-Type Icon Resolution (path / extension -> freedesktop icon + vector fallback)
// ---------------------------------------------------------------------------

/// Coarse file-type category used to pick a distinct icon for Recent Items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    Folder,
    Image,
    Video,
    Audio,
    Archive,
    Pdf,
    Code,
    Document,
    Other,
}

impl FileKind {
    pub const ALL: [FileKind; 9] = [
        FileKind::Folder,
        FileKind::Image,
        FileKind::Video,
        FileKind::Audio,
        FileKind::Archive,
        FileKind::Pdf,
        FileKind::Code,
        FileKind::Document,
        FileKind::Other,
    ];

    /// Classify a filesystem path: real directories are folders, everything else by extension.
    pub fn from_path(path: &Path) -> Self {
        if path.is_dir() {
            return FileKind::Folder;
        }
        path.extension()
            .and_then(|e| e.to_str())
            .map(Self::from_extension)
            .unwrap_or(FileKind::Other)
    }

    /// Classify by (case-insensitive) file extension, without the leading dot.
    pub fn from_extension(ext: &str) -> Self {
        match ext.to_ascii_lowercase().as_str() {
            "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "svg" | "avif" | "tif" | "tiff"
            | "ico" => FileKind::Image,
            "mp4" | "mkv" | "webm" | "mov" | "avi" | "flv" | "m4v" => FileKind::Video,
            "mp3" | "flac" | "wav" | "ogg" | "opus" | "m4a" | "aac" => FileKind::Audio,
            "zip" | "tar" | "gz" | "tgz" | "xz" | "zst" | "7z" | "rar" | "bz2" | "iso" | "img"
            | "deb" | "appimage" => FileKind::Archive,
            "pdf" => FileKind::Pdf,
            "rs" | "py" | "js" | "ts" | "c" | "cpp" | "h" | "hpp" | "sh" | "json" | "toml"
            | "yaml" | "yml" | "xml" | "html" | "css" | "md" => FileKind::Code,
            "txt" | "log" | "doc" | "docx" | "odt" | "rtf" => FileKind::Document,
            _ => FileKind::Other,
        }
    }

    /// Primary freedesktop icon name (distinct per category).
    pub fn icon_name(self) -> &'static str {
        self.icon_candidates()[0]
    }

    /// Theme icon names tried in priority order before the built-in vector fallback.
    pub fn icon_candidates(self) -> &'static [&'static str] {
        match self {
            FileKind::Folder => &["folder", "inode-directory"],
            FileKind::Image => &["image-x-generic", "image-png"],
            FileKind::Video => &["video-x-generic"],
            FileKind::Audio => &["audio-x-generic"],
            FileKind::Archive => &["package-x-generic", "application-x-archive"],
            FileKind::Pdf => &["application-pdf"],
            FileKind::Code => &["text-x-script", "text-x-source"],
            FileKind::Document => &["text-x-generic"],
            FileKind::Other => &["application-octet-stream", "text-x-generic"],
        }
    }

    /// Reverse lookup used by the shared icon painter (`draw_app_icon`).
    pub fn from_icon_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.icon_name() == name)
    }

    /// Crisp, colourful built-in SVG used when the active icon theme lacks the icon.
    pub fn fallback_svg(self) -> &'static str {
        match self {
            FileKind::Folder => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><path d="M3 7a2 2 0 0 1 2-2h7l3 3h12a2 2 0 0 1 2 2v2H3z" fill="#d49b2a"/><rect x="3" y="10" width="26" height="17" rx="2" fill="#f2c34b"/><rect x="3" y="10" width="26" height="2.5" rx="1" fill="#ffdf7a"/></svg>"##,
            FileKind::Image => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect x="3" y="5" width="26" height="22" rx="3" fill="#0e7490"/><rect x="5" y="7" width="22" height="18" rx="1.5" fill="#bae6fd"/><circle cx="21.5" cy="12" r="2.6" fill="#facc15"/><path d="M5 25l7-9 5 6 3-3 7 6z" fill="#0d9488"/><path d="M12 16l5 6-3 3H5z" fill="#2563eb"/></svg>"##,
            FileKind::Video => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect x="3" y="6" width="26" height="20" rx="3" fill="#7c3aed"/><g fill="#ede9fe"><rect x="5" y="8" width="3" height="3" rx=".5"/><rect x="5" y="14.5" width="3" height="3" rx=".5"/><rect x="5" y="21" width="3" height="3" rx=".5"/><rect x="24" y="8" width="3" height="3" rx=".5"/><rect x="24" y="14.5" width="3" height="3" rx=".5"/><rect x="24" y="21" width="3" height="3" rx=".5"/></g><path d="M13 11v10l8-5z" fill="#fff"/></svg>"##,
            FileKind::Audio => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect x="3" y="3" width="26" height="26" rx="6" fill="#db2777"/><path d="M13 8l10-2v14.5a3.5 3 0 1 1-2-2.7V10l-6 1.2v11.3a3.5 3 0 1 1-2-2.7z" fill="#fff"/></svg>"##,
            FileKind::Archive => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><path d="M4 10l4-5h16l4 5z" fill="#a16207"/><rect x="4" y="10" width="24" height="18" rx="2" fill="#ca8a04"/><rect x="14" y="10" width="4" height="18" fill="#fde68a"/><rect x="12.5" y="15" width="7" height="5" rx="1" fill="#78350f"/></svg>"##,
            FileKind::Pdf => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><path d="M7 3h13l6 6v20H7z" fill="#fff" stroke="#b91c1c" stroke-width="1.5"/><path d="M20 3v6h6" fill="#fecaca" stroke="#b91c1c" stroke-width="1.5"/><rect x="4" y="15" width="18" height="9" rx="1.5" fill="#dc2626"/><path d="M7 22v-5h2a1.5 1.5 0 0 1 0 3H7M12 17v5h1.5a2.5 2.5 0 0 0 0-5zM18 22v-5h3M18 19.5h2.5" fill="none" stroke="#fff" stroke-width="1.1"/></svg>"##,
            FileKind::Code => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><path d="M7 3h13l6 6v20H7z" fill="#1e293b"/><path d="M20 3v6h6z" fill="#475569"/><path d="M14 14l-4 4 4 4M19 14l4 4-4 4" fill="none" stroke="#34d399" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>"##,
            FileKind::Document => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><path d="M7 3h13l6 6v20H7z" fill="#fff" stroke="#2563eb" stroke-width="1.5"/><path d="M20 3v6h6" fill="#bfdbfe" stroke="#2563eb" stroke-width="1.5"/><path d="M10.5 14h11M10.5 18h11M10.5 22h7" stroke="#2563eb" stroke-width="1.6" stroke-linecap="round"/></svg>"##,
            FileKind::Other => r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><path d="M7 3h13l6 6v20H7z" fill="#f1f5f9" stroke="#64748b" stroke-width="1.5"/><path d="M20 3v6h6" fill="#cbd5e1" stroke="#64748b" stroke-width="1.5"/></svg>"##,
        }
    }
}

/// Freedesktop icon name for a Recent Items entry (`image-x-generic`, `folder`, ...).
pub fn recent_file_icon(path: &Path) -> &'static str {
    FileKind::from_path(path).icon_name()
}

#[derive(Debug, Clone)]
pub struct RecentFile {
    pub path: PathBuf,
    pub title: String,
    pub subtitle: String,
    /// Decided once when the list is read, so painting never has to stat the path.
    pub kind: FileKind,
}

impl RecentFile {
    pub fn new(path: PathBuf, subtitle: String, kind: FileKind) -> Self {
        let title = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string_lossy().to_string());
        Self {
            path,
            title,
            subtitle,
            kind,
        }
    }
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

fn xml_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// `(path, mime type)` of every local `file://` bookmark in `recently-used.xbel`, in file order
/// (oldest first).
pub fn parse_xbel_bookmarks(raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for chunk in raw.split("<bookmark ").skip(1) {
        let body = chunk.split("</bookmark>").next().unwrap_or(chunk);
        let Some(rest) = body.split_once("href=\"").map(|(_, r)| r) else {
            continue;
        };
        let Some((uri, _)) = rest.split_once('"') else {
            continue;
        };
        let Some(p) = xml_unescape(uri).strip_prefix("file://").map(percent_decode) else {
            continue;
        };
        let mime = body
            .split_once("mime-type type=\"")
            .and_then(|(_, r)| r.split_once('"'))
            .map(|(m, _)| xml_unescape(m))
            .unwrap_or_default();
        out.push((p, mime));
    }
    out
}

/// Recently used files for the menu, newest first.
///
/// This runs on every open, on the UI thread, so nothing on a share is ever stat'ed: an
/// offline share would freeze the menu until the network timeout. Local entries are checked
/// and dropped when gone. Entries on a share are listed as recorded, without a check, and
/// their icon comes from the recorded type: hiding them while the share is offline would make
/// the list change with the network state, the file nearly always still exists, and opening
/// one that does not gives the opener's normal error. A late background check would instead
/// make rows vanish under the pointer once the timeout fires.
pub fn read_recent_files(limit: usize) -> Vec<RecentFile> {
    read_recent_files_with(
        &mounts::current(),
        &paths::xdg_base(XdgKind::Data).join("recently-used.xbel"),
        &home_dir().join("Documents"),
        limit,
    )
}

fn read_recent_files_with(
    table: &mounts::MountTable,
    xbel: &Path,
    docs: &Path,
    limit: usize,
) -> Vec<RecentFile> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    // 1. Standard XDG recently-used.xbel
    if let Some(raw) = read_text_bounded(xbel, 32 * 1024 * 1024) {
        for (p_str, mime) in parse_xbel_bookmarks(&raw).into_iter().rev() {
            if out.len() >= limit {
                break;
            }
            let p = PathBuf::from(&p_str);
            if seen.contains(&p) {
                continue;
            }
            let kind = match mounts::probe_with(table, &p) {
                Probe::Local(m) if m.is_dir() => FileKind::Folder,
                Probe::Local(m) if m.is_file() => file_kind_by_name(&p),
                Probe::Local(_) | Probe::Missing => continue,
                Probe::Remote if mime == "inode/directory" => FileKind::Folder,
                Probe::Remote => file_kind_by_name(&p),
            };
            seen.insert(p.clone());
            let subtitle = p
                .parent()
                .and_then(|d| d.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            out.push(RecentFile::new(p, subtitle, kind));
        }
    }

    // 2. Fallback: local files in ~/Documents when XBEL has fewer entries. Skipped when
    //    Documents itself is (or links to) a share.
    if out.len() < limit {
        let rd = if mounts::probe_with(table, docs).is_dir() {
            fs::read_dir(docs).ok()
        } else {
            None
        };
        if let Some(rd) = rd {
            let mut entries: Vec<_> = rd
                .flatten()
                .filter_map(|e| {
                    let p = e.path();
                    let ft = e.file_type().ok()?;
                    let meta = if ft.is_symlink() {
                        match mounts::probe_with(table, &p) {
                            Probe::Local(m) => m,
                            _ => return None,
                        }
                    } else if ft.is_file() {
                        e.metadata().ok()?
                    } else {
                        return None;
                    };
                    meta.is_file().then_some(())?;
                    Some((meta.modified().ok()?, p))
                })
                .collect();
            entries.sort_by_key(|e| std::cmp::Reverse(e.0));
            for (_, p) in entries {
                if out.len() >= limit {
                    break;
                }
                if seen.insert(p.clone()) {
                    let kind = file_kind_by_name(&p);
                    out.push(RecentFile::new(p, i18n::t(MsgKey::Documents).into(), kind));
                }
            }
        }
    }
    out
}

/// File kind from the name alone (for paths already known not to be directories).
fn file_kind_by_name(path: &Path) -> FileKind {
    path.extension()
        .and_then(|e| e.to_str())
        .map(FileKind::from_extension)
        .unwrap_or(FileKind::Other)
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
    {"id": "ease", "title": "Ease of Access Center", "category": "ease", "target": {"settings": "a11y-vision"}, "aliases": ["accessibility"]}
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
        if let Some(raw) = read_text_bounded(&p, 4 * 1024 * 1024) {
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
                let Some(raw) = read_text_bounded(&p, DESKTOP_FILE_MAX) else {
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
                if let Some(a) = parse_desktop_entry(&raw, &p, fid.to_string(), true) {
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
        "nfua administrative tools" | "administrative tools" => "nfua-administrative-tools",
        "nfua system" => "nfua-system",
        "office" => "office",
        "settings" => "settings",
        "system" => "system",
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

    /// Load a Recent Items file-type icon: active theme candidates first, then the built-in
    /// colourful vector fallback so images/videos/etc. never collapse to a plain text sheet.
    pub fn load_file_kind(&mut self, kind: FileKind, target_px: u32) -> Option<&IconPixmap> {
        let key = (format!("#filekind:{kind:?}"), target_px);
        if !self.link_cache.contains_key(&key) {
            let found = self
                .loader
                .load_any(kind.icon_candidates(), target_px)
                .or_else(|| icon_loader::decode_svg_bytes(kind.fallback_svg().as_bytes(), target_px));
            self.link_cache.insert(key.clone(), found);
        }
        self.link_cache.get(&key).and_then(|o| o.as_ref())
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

    /// Load category icon: bundled NFUA OS 5.0 Titanium Neon SVGs first, then optional
    /// disk assets (`resolve_category_icon_path`) and XDG icon theme fallback.
    pub fn load_category(
        &mut self,
        category: &str,
        colourway: &str,
        target_px: u32,
    ) -> Option<&IconPixmap> {
        let slug = category_icon_slug(category);
        let key = (format!("{slug}-{colourway}"), target_px);
        if !self.cat_cache.contains_key(&key) {
            let mut found = crate::category_icons::bundled_category_icon_svg(slug, colourway)
                .and_then(|svg| icon_loader::decode_svg_bytes(svg.as_bytes(), target_px));
            if found.is_none() {
                found = resolve_category_icon_path(category, colourway, target_px)
                    .and_then(|p| icon_loader::decode_icon_file(&p, target_px));
            }
            if found.is_none() {
                let fallback_name = match slug {
                    "development" => "applications-development",
                    "games" => "applications-games",
                    "graphics" => "applications-graphics",
                    "internet" => "applications-internet",
                    "multimedia" => "applications-multimedia",
                    "office" => "applications-office",
                    "settings" => "preferences-system",
                    "system" | "nfua-administrative-tools" | "nfua-system" => "applications-system",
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
        i18n::tr("Settings").into()
    } else if kind == "control" {
        i18n::tr("Control Panel").into()
    } else if kind == "command" {
        i18n::tr("Run command").into()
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
    if s_words.contains(&q) {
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
            "{} {} {} {} {} {}",
            app.generic,
            app.comment,
            app.keywords.replace(';', " "),
            app.search_alt,
            exec_bin,
            app.id.strip_suffix(".desktop").unwrap_or(&app.id),
        );
        // Both the shown and the untranslated name rank as the app's name.
        let mut score = score_local_candidate(&q, &qwords, &app.name, &secondary);
        if !app.name_en.is_empty() && app.name_en != app.name {
            score = score.max(score_local_candidate(&q, &qwords, &app.name_en, &secondary));
        }
        if score > 0 {
            scored_apps.push((score, app));
        }
    }
    scored_apps.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| name_sort_key(&a.1.name).cmp(&name_sort_key(&b.1.name)))
    });

    let mut scored_settings: Vec<(i32, &NfuaSettingPage)> = Vec::new();
    for page in NFUA_SETTINGS_PAGES {
        let title_tr = i18n::tr(page.title);
        let sub_tr = i18n::tr(page.subtitle);
        let secondary = format!(
            "{} {} {} {} {}",
            page.title, page.subtitle, sub_tr, page.keywords, page.id
        );
        let score = score_local_candidate(&q, &qwords, title_tr, &secondary);
        if score > 0 {
            scored_settings.push((score, page));
        }
    }
    scored_settings.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.title.cmp(b.1.title)));

    let mut scored_cp: Vec<(i32, &ControlPanelEntry)> = Vec::new();
    for cp in cp_items {
        let cmd_bin = cp
            .cmd
            .first()
            .and_then(|s| Path::new(s).file_name().and_then(|f| f.to_str()))
            .unwrap_or("");
        let title_tr = i18n::tr_dyn(&cp.name);
        let secondary = format!("{} {} {} {}", cp.name, cp.keywords, cmd_bin, cp.id);
        let score = score_local_candidate(&q, &qwords, title_tr.as_ref(), &secondary);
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
            i18n::tr_dyn(&app.category).into_owned()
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
            title: i18n::tr(page.title).into(),
            subtitle: i18n::tr(page.subtitle).into(),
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
            title: i18n::tr_dyn(&cp.name).into_owned(),
            subtitle: i18n::tr("Control Panel").into(),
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
/// Show indexer app hits under the menu's own (possibly translated) app names: the indexer
/// stores the untranslated `Name=`, the menu lists the same launcher in the UI language.
pub fn localize_app_hits(hits: &mut [SearchHit], apps: &[DesktopApp]) {
    for h in hits.iter_mut().filter(|h| h.kind == "app") {
        if let Some(app) = apps
            .iter()
            .find(|a| a.id.eq_ignore_ascii_case(h.path_or_id.trim()))
        {
            if app.name != h.title {
                h.title = app.name.clone();
            }
        }
    }
}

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

/// Terminal used to run `Terminal=true` entries: the NFUA terminal on a fresh install, the
/// legacy desktop's terminal only when the NFUA one is missing from `PATH`.
pub fn terminal_program() -> (String, &'static str) {
    if let Some(p) = find_command("nfua-terminal") {
        return (p.to_string_lossy().to_string(), "--");
    }
    ("xfce4-terminal".to_string(), "-x")
}

/// Build a command that runs `cmd args…` inside [`terminal_program`].
pub fn terminal_command(cmd: &str, args: &[String]) -> Command {
    let (term, flag) = terminal_program();
    let mut c = Command::new(term);
    c.arg(flag).arg(cmd).args(args);
    c
}

/// Launch a `.desktop` `Exec=` line without a shell. Quoted arguments (`"a b"`, `'a b'` as
/// written by [`make_pin`]) stay one argv entry; field codes (`%f`, `%U` …) are dropped.
pub fn spawn_desktop_exec(exec: &str, workdir: &str, terminal: bool) {
    let parts = split_exec_tokens(exec);
    if let Some((cmd, args)) = parts.split_first() {
        let mut c = if terminal {
            terminal_command(cmd, args)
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
        let (term, flag) = terminal_program();
        c.arg(term).arg(flag).arg(cmd).args(args);
    } else {
        c.arg(cmd).args(args);
    }
    if !workdir.is_empty() && Path::new(workdir).is_dir() {
        c.current_dir(workdir);
    }
    let _ = paths::spawn_reaped(&mut c);
}

#[cfg(test)]
mod hidden_shadow_tests {
    use super::*;

    #[test]
    fn user_hidden_override_shadows_system_desktop_entry() {
        let base = env::temp_dir().join(format!("nfua-sm-shadow-{}", std::process::id()));
        let user_dir = base.join("user");
        let sys_dir = base.join("sys");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&user_dir).unwrap();
        fs::create_dir_all(&sys_dir).unwrap();

        fs::write(
            user_dir.join("debian-xterm.desktop"),
            "[Desktop Entry]\nType=Application\nName=debian-xterm.desktop\nHidden=true\n",
        )
        .unwrap();
        fs::write(
            sys_dir.join("debian-xterm.desktop"),
            "[Desktop Entry]\nType=Application\nName=XTerm\nExec=/bin/true\n",
        )
        .unwrap();
        fs::write(
            sys_dir.join("visible-app.desktop"),
            "[Desktop Entry]\nType=Application\nName=Visible App\nExec=/bin/true\n",
        )
        .unwrap();

        let mut seen: HashMap<String, Option<DesktopApp>> = HashMap::new();
        walk_desktop_dir(&user_dir, &user_dir, 2, &mut seen);
        walk_desktop_dir(&sys_dir, &sys_dir, 2, &mut seen);
        let apps: Vec<DesktopApp> = seen.into_values().flatten().collect();

        assert!(
            apps.iter().all(|a| a.id != "debian-xterm.desktop"),
            "Hidden=true in higher-precedence dir must shadow system entry"
        );
        assert!(apps.iter().any(|a| a.id == "visible-app.desktop"));
        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod desktop_reader_tests {
    use super::*;
    use std::sync::mpsc;

    const ENTRY: &str = "[Desktop Entry]\nType=Application\nName=Foo\nExec=/bin/true\n";

    fn scratch(tag: &str) -> PathBuf {
        let base = env::temp_dir().join(format!("nfua-sm-reader-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        base
    }

    /// Run `f` on a thread and fail (instead of hanging the suite) if it blocks.
    fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(5)).expect("desktop reader blocked")
    }

    fn walk(dir: &Path) -> HashMap<String, Option<DesktopApp>> {
        let d = dir.to_path_buf();
        within(move || {
            let mut seen = HashMap::new();
            walk_desktop_dir(&d, &d, 4, &mut seen);
            seen
        })
    }

    #[test]
    fn fifo_named_desktop_does_not_block() {
        let base = scratch("fifo");
        let fifo = base.join("x.desktop");
        let c = CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        std::os::unix::fs::symlink(&fifo, base.join("via-link.desktop")).unwrap();
        fs::write(base.join("ok.desktop"), ENTRY).unwrap();

        let seen = walk(&base);
        assert!(matches!(seen.get("x.desktop"), Some(None)), "FIFO must be skipped");
        assert!(matches!(seen.get("via-link.desktop"), Some(None)));
        assert!(matches!(seen.get("ok.desktop"), Some(Some(_))));
        let f2 = fifo.clone();
        assert!(within(move || read_text_bounded(&f2, DESKTOP_FILE_MAX)).is_none());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn oversized_and_device_entries_are_skipped() {
        let base = scratch("big");
        let mut big = String::from(ENTRY);
        big.push_str(&format!("Comment={}\n", "x".repeat(DESKTOP_FILE_MAX as usize)));
        fs::write(base.join("big.desktop"), big).unwrap();
        std::os::unix::fs::symlink("/dev/zero", base.join("zero.desktop")).unwrap();
        let mut edge = String::from(ENTRY);
        edge.push_str(&"#".repeat(DESKTOP_FILE_MAX as usize - edge.len()));
        fs::write(base.join("edge.desktop"), &edge).unwrap();

        let seen = walk(&base);
        assert!(matches!(seen.get("big.desktop"), Some(None)), "oversized file must be skipped");
        assert!(matches!(seen.get("zero.desktop"), Some(None)), "/dev/zero must be skipped");
        assert!(matches!(seen.get("edge.desktop"), Some(Some(_))), "a file at the cap is fine");
        assert!(read_text_bounded(Path::new("/dev/zero"), DESKTOP_FILE_MAX).is_none());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn subdir_entries_use_the_xdg_desktop_file_id() {
        let user = scratch("id-user");
        let sys = scratch("id-sys");
        fs::create_dir_all(sys.join("kde4")).unwrap();
        fs::create_dir_all(sys.join("other")).unwrap();
        fs::write(sys.join("kde4/foo.desktop"), ENTRY).unwrap();
        fs::write(sys.join("kde4/same.desktop"), ENTRY).unwrap();
        fs::write(sys.join("other/same.desktop"), ENTRY).unwrap();
        fs::write(sys.join("kde4/hidden.desktop"), ENTRY).unwrap();
        // A user override by ID shadows the system subdir entry with the same ID.
        fs::write(
            user.join("kde4-hidden.desktop"),
            "[Desktop Entry]\nType=Application\nName=x\nHidden=true\n",
        )
        .unwrap();

        assert_eq!(
            desktop_file_id(&sys, &sys.join("kde4/foo.desktop")).as_deref(),
            Some("kde4-foo.desktop")
        );
        let mut seen = HashMap::new();
        walk_desktop_dir(&user, &user, 4, &mut seen);
        walk_desktop_dir(&sys, &sys, 4, &mut seen);
        let ids: HashSet<String> = seen.into_values().flatten().map(|a| a.id).collect();
        assert!(ids.contains("kde4-foo.desktop"));
        // Same file name in two subdirs: two distinct IDs, neither hides the other.
        assert!(ids.contains("kde4-same.desktop") && ids.contains("other-same.desktop"));
        assert!(!ids.contains("kde4-hidden.desktop"));
        assert!(!ids.contains("foo.desktop"));

        assert_eq!(
            resolve_desktop_id_in(&sys, "kde4-foo.desktop", 4),
            Some(sys.join("kde4/foo.desktop"))
        );
        assert_eq!(resolve_desktop_id_in(&sys, "kde4-nope.desktop", 4), None);
        let _ = fs::remove_dir_all(&user);
        let _ = fs::remove_dir_all(&sys);
    }

    #[test]
    fn xbel_bookmarks_keep_order_mime_and_unescape() {
        let raw = r#"<?xml version="1.0"?><xbel>
<bookmark href="file:///home/u/a%20b.txt" added="1"><info><metadata><mime:mime-type type="text/plain"/></metadata></info></bookmark>
<bookmark href="https://example.org/x" added="2"></bookmark>
<bookmark href="file:///mnt/desktop/16TB%20Share/Films" added="3"><info><metadata><mime:mime-type type="inode/directory"/></metadata></info></bookmark>
<bookmark href="file:///home/u/R&amp;D.pdf" added="4"></bookmark>
</xbel>"#;
        let got = parse_xbel_bookmarks(raw);
        assert_eq!(
            got,
            vec![
                ("/home/u/a b.txt".to_string(), "text/plain".to_string()),
                ("/mnt/desktop/16TB Share/Films".to_string(), "inode/directory".to_string()),
                ("/home/u/R&D.pdf".to_string(), String::new()),
            ]
        );
    }

    #[test]
    fn recent_files_on_a_share_are_listed_without_a_stat() {
        let base = scratch("recent");
        fs::create_dir_all(base.join("home/Documents")).unwrap();
        fs::create_dir_all(base.join("home/pics")).unwrap();
        fs::write(base.join("home/notes.txt"), "x").unwrap();
        fs::write(base.join("home/Documents/doc.odt"), "x").unwrap();
        std::os::unix::fs::symlink(base.join("share/linked.mkv"), base.join("home/Documents/l.mkv"))
            .unwrap();
        let url = |p: &Path| format!("file://{}", p.display()).replace(' ', "%20");
        let xbel = base.join("recently-used.xbel");
        // The share dir does not exist at all, so any stat there would drop the entry.
        fs::write(
            &xbel,
            format!(
                r#"<xbel><bookmark href="{}"></bookmark>
<bookmark href="{}"></bookmark>
<bookmark href="{}"><mime:mime-type type="inode/directory"/></bookmark>
<bookmark href="{}"></bookmark>
<bookmark href="{}"></bookmark></xbel>"#,
                url(&base.join("home/gone.txt")),
                url(&base.join("home/notes.txt")),
                url(&base.join("share/Films 2026")),
                url(&base.join("share/clip.mp4")),
                url(&base.join("home/pics")),
            ),
        )
        .unwrap();
        let table = mounts::MountTable::parse(&format!(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 0:9 / {} rw - autofs systemd-1 rw\n",
            base.join("share").display()
        ));
        let got = read_recent_files_with(&table, &xbel, &base.join("home/Documents"), 10);
        let names: Vec<(&str, FileKind)> = got.iter().map(|f| (f.title.as_str(), f.kind)).collect();
        assert_eq!(
            names,
            vec![
                ("pics", FileKind::Folder),
                ("clip.mp4", FileKind::Video),
                ("Films 2026", FileKind::Folder),
                ("notes.txt", FileKind::Document),
                // From the Documents fallback; the symlink onto the share is not followed.
                ("doc.odt", FileKind::Document),
            ]
        );
        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod localized_name_tests {
    use super::*;

    fn parse_in(file: &str, id: &str, locale: &str) -> DesktopApp {
        parse_desktop_entry_in(
            file,
            Path::new("/nonexistent/app.desktop"),
            id.to_string(),
            true,
            locale,
        )
        .expect("entry parses")
    }

    const EXPLORER: &str = "[Desktop Entry]\nType=Application\nName=File Explorer\n\
        GenericName=File Explorer\nComment=Browse files, folders and drives\n\
        Exec=nfua-explorer %U\nIcon=folder\n";

    #[test]
    fn builtin_app_without_name_uk_is_shown_in_ukrainian() {
        let app = parse_in(EXPLORER, "nfua-explorer.desktop", "uk");
        assert_eq!(app.name, "Провідник");
        assert_eq!(app.name_en, "File Explorer");
        assert_eq!(app.generic, "Провідник");
        // Untranslated strings stay searchable.
        assert!(app.search_alt.contains("File Explorer"), "{:?}", app.search_alt);
        for (file, id, en) in [
            ("Name=Calculator\nExec=nfua-calc\n", "nfua-calc.desktop", "Calculator"),
            ("Name=Settings\nExec=nfua-settings\n", "nfua-settings.desktop", "Settings"),
            ("Name=Task Manager\nExec=nfua-taskmgr\n", "nfua-taskmgr.desktop", "Task Manager"),
            // Matched by command when the id isn't ours.
            ("Name=Notepad\nExec=/usr/bin/nfua-notepad %F\n", "notes.desktop", "Notepad"),
            ("Name=Calculator\nExec=calc\n", "io.github.nfuaos.Calc.desktop", "Calculator"),
        ] {
            let app = parse_in(&format!("[Desktop Entry]\nType=Application\n{file}"), id, "uk");
            assert_ne!(app.name, en, "{id} stays English under Ukrainian");
            assert_eq!(app.name, i18n::tr_locale("uk", en));
            assert_eq!(app.name_en, en);
        }
    }

    #[test]
    fn name_uk_in_the_file_wins_and_third_party_apps_are_left_alone() {
        let with_uk = format!("{EXPLORER}Name[uk]=Мій провідник\nComment[uk]=Файли\n");
        let app = parse_in(&with_uk, "nfua-explorer.desktop", "uk");
        assert_eq!(app.name, "Мій провідник");
        assert_eq!(app.comment, "Файли");
        assert!(app.search_alt.contains("Browse files"));

        // A third-party app named like one of ours keeps its own (English) name...
        let other = "[Desktop Entry]\nType=Application\nName=Settings\nExec=othersettings\n";
        let app = parse_in(other, "org.example.Settings.desktop", "uk");
        assert_eq!(app.name, "Settings");
        assert!(app.search_alt.is_empty());
        // ...unless it ships its own translation.
        let app = parse_in(
            &format!("{other}Name[uk_UA]=Налаштування прикладу\n"),
            "org.example.Settings.desktop",
            "uk",
        );
        assert_eq!(app.name, "Налаштування прикладу");
    }

    #[test]
    fn english_ui_keeps_english_names() {
        let with_uk = format!("{EXPLORER}Name[uk]=Мій провідник\n");
        let app = parse_in(&with_uk, "nfua-explorer.desktop", "en");
        assert_eq!(app.name, "File Explorer");
        assert_eq!(app.name_en, "File Explorer");
        assert!(app.search_alt.is_empty());
    }

    #[test]
    fn locale_keys_follow_xdg_matching_order() {
        assert_eq!(desktop_locale_keys("uk"), vec!["uk"]);
        assert_eq!(desktop_locale_keys("pt-BR"), vec!["pt_BR", "pt"]);
        assert_eq!(desktop_locale_keys("zh-Hans"), vec!["zh_CN", "zh"]);
        let file = "[Desktop Entry]\nType=Application\nName=Viewer\nExec=viewer\n\
            Name[pt_BR@x]=ignored-mod\nName[pt]=Visualizador PT\nName[pt_BR]=Visualizador BR\n";
        assert_eq!(parse_in(file, "viewer.desktop", "pt-BR").name, "Visualizador BR");
        assert_eq!(parse_in(file, "viewer.desktop", "pt").name, "Visualizador PT");
        assert_eq!(parse_in(file, "viewer.desktop", "de").name, "Viewer");
    }

    #[test]
    fn desktop_action_names_are_translated_too() {
        let file = "[Desktop Entry]\nType=Application\nName=Viewer\nExec=viewer\nActions=new;\n\
            [Desktop Action new]\nName=New window\nName[uk]=Нове вікно перегляду\nExec=viewer --new\n";
        let app = parse_in(file, "viewer.desktop", "uk");
        assert_eq!(app.actions[0].name, "Нове вікно перегляду");
        let app = parse_in(file, "viewer.desktop", "en");
        assert_eq!(app.actions[0].name, "New window");
    }

    #[test]
    fn search_matches_both_names_and_shows_the_translated_one() {
        let apps = vec![
            parse_in(EXPLORER, "nfua-explorer.desktop", "uk"),
            parse_in(
                "[Desktop Entry]\nType=Application\nName=Calculator\nExec=nfua-calc\n",
                "nfua-calc.desktop",
                "uk",
            ),
        ];
        for q in ["провід", "Провідник", "file explorer", "explorer"] {
            let hits = local_search(&apps, &[], q, 10);
            let first = hits.iter().find(|h| h.kind == "app").unwrap_or_else(|| panic!("{q}"));
            assert_eq!(first.title, "Провідник", "query {q:?}");
            assert_eq!(first.path_or_id, "nfua-explorer.desktop");
        }
        let hits = local_search(&apps, &[], "calculator", 10);
        assert_eq!(hits.iter().find(|h| h.kind == "app").unwrap().title, "Калькулятор");

        // Indexer hits carry the untranslated name; the menu shows its own.
        let mut sd = vec![SearchHit {
            kind: "app".into(),
            group: "Programs".into(),
            title: "File Explorer".into(),
            subtitle: String::new(),
            path_or_id: "nfua-explorer.desktop".into(),
            icon: String::new(),
            argv: Vec::new(),
            terminal: false,
            searchd_key: String::new(),
            from_searchd: true,
        }];
        localize_app_hits(&mut sd, &apps);
        assert_eq!(sd[0].title, "Провідник");
    }

    #[test]
    fn ukrainian_names_sort_in_alphabet_order() {
        let mut names = vec!["Їжак", "Яблуко", "Ґанок", "Дім", "Інструменти", "Гра", "Єнот", "Жук", "Calc", "Йод"];
        names.sort_by_key(|n| name_sort_key(n));
        assert_eq!(
            names,
            vec!["Calc", "Гра", "Ґанок", "Дім", "Єнот", "Жук", "Інструменти", "Їжак", "Йод", "Яблуко"]
        );
        // Case-insensitive.
        assert_eq!(name_sort_key("ПРОВІДНИК"), name_sort_key("провідник"));
    }
}
