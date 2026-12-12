//! All Disk Cleanup categories (user + system), scan engine, plan engine, and clean engine.
//!
//! 1:1 port of `nfua_cleanup/user.py`, `system.py`, `scan.py`, and `clean.py`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::dbus_client::CleanupClient;
use crate::drives;
use crate::fmt_size::parse_size;
use crate::gate;
use crate::guard::{self, Fence};
use crate::model::{
    kernel_uname_release, CategoryMeta, CategoryReport, CleanedResult, Ctx, DriveInfo, KernelRow,
    ScanReport, ScanResult, APP, DAY, SAMPLE,
};

pub const JOURNAL_SIZES: &[&str] = &["50M", "100M", "200M", "500M", "1G", "2G"];
pub const JOURNAL_AGES: &[&str] = &["2weeks", "1month", "3months", "6months"];
pub const JOURNAL_DEFAULT_SIZE: &str = "500M";

const APP_DIRS: &[&str] = &[
    "/usr/share/applications",
    "/usr/local/share/applications",
    "/var/lib/flatpak/exports/share/applications",
    "/var/lib/snapd/desktop/applications",
];

#[derive(Debug, Clone, Copy)]
struct BrowserSpec {
    bid: &'static str,
    apps: &'static [&'static str],
    config: &'static str,
    cache: &'static str,
    profiles: bool,
}

const BROWSERS: &[BrowserSpec] = &[
    BrowserSpec {
        bid: "chrome",
        apps: &["google-chrome", "com.google.Chrome"],
        config: "google-chrome",
        cache: "google-chrome",
        profiles: false,
    },
    BrowserSpec {
        bid: "chromium",
        apps: &[
            "chromium",
            "chromium-browser",
            "chromium_chromium",
            "org.chromium.Chromium",
        ],
        config: "chromium",
        cache: "chromium",
        profiles: false,
    },
    BrowserSpec {
        bid: "brave",
        apps: &["brave-browser", "com.brave.Browser"],
        config: "BraveSoftware/Brave-Browser",
        cache: "BraveSoftware/Brave-Browser",
        profiles: false,
    },
    BrowserSpec {
        bid: "vivaldi",
        apps: &["vivaldi-stable", "vivaldi", "com.vivaldi.Vivaldi"],
        config: "vivaldi",
        cache: "vivaldi",
        profiles: false,
    },
    BrowserSpec {
        bid: "firefox",
        apps: &[
            "firefox",
            "firefox_firefox",
            "firefox-esr",
            "org.mozilla.firefox",
        ],
        config: ".mozilla/firefox",
        cache: "mozilla/firefox",
        profiles: true,
    },
];

pub fn all_category_ids(system_too: bool) -> Vec<&'static str> {
    let mut ids = vec![
        "trash",
        "thumbnails",
        "temp",
        "browser-chrome",
        "browser-chromium",
        "browser-brave",
        "browser-vivaldi",
        "browser-firefox",
        "crash-user",
        "shell-logs",
        "devcaches",
        "fontcache",
        "shadercache",
    ];
    if system_too {
        ids.extend([
            "apt",
            "journal",
            "crash-system",
            "coredumps",
            "snaps",
            "flatpak",
            "kernels",
        ]);
    }
    ids
}

pub fn is_known_id(cid: &str) -> bool {
    all_category_ids(true).contains(&cid)
}

pub fn is_system_id(cid: &str) -> bool {
    matches!(
        cid,
        "apt" | "journal" | "crash-system" | "coredumps" | "snaps" | "flatpak" | "kernels"
    )
}

pub fn hidden_when_absent(cid: &str) -> bool {
    matches!(cid, "snaps" | "flatpak")
}

fn browser_spec(cid: &str) -> Option<&'static BrowserSpec> {
    let bid = cid.strip_prefix("browser-")?;
    BROWSERS.iter().find(|b| b.bid == bid)
}

/// Resolve `.desktop` `Name=` for a browser without embedding product strings in UI text.
pub fn desktop_name(ctx: &Ctx, ids: &[&str]) -> Option<String> {
    let mut dirs = vec![
        format!("{}/applications", ctx.data_home()),
        format!("{}/flatpak/exports/share/applications", ctx.data_home()),
    ];
    for d in APP_DIRS {
        dirs.push(ctx.at(d));
    }
    for id in ids {
        for d in &dirs {
            let p = format!("{d}/{id}.desktop");
            let Ok(text) = fs::read_to_string(&p) else {
                continue;
            };
            let mut in_entry = false;
            for raw in text.lines() {
                let ln = raw.trim();
                if ln.starts_with('[') {
                    in_entry = ln == "[Desktop Entry]";
                } else if in_entry {
                    if let Some(rest) = ln.strip_prefix("Name=") {
                        let collapsed: String = rest.split_whitespace().collect::<Vec<_>>().join(" ");
                        let clipped: String = collapsed.chars().take(60).collect();
                        if !clipped.is_empty() {
                            return Some(clipped);
                        }
                    }
                }
            }
        }
    }
    None
}

fn browser_naming(ctx: Option<&Ctx>, spec: &BrowserSpec) -> (String, String, String) {
    let title = ctx.and_then(|c| desktop_name(c, spec.apps));
    if let Some(t) = title {
        let name = format!("{t} cache");
        let desc = format!(
            "Copies of web pages, pictures and scripts {t} keeps to show sites faster. Your \
             history, passwords and sign-ins are not touched. {t} must be closed."
        );
        (t, name, desc)
    } else {
        let title = "The web browser".to_string();
        let name = format!("Web browser cache (~/.cache/{})", spec.cache);
        let desc = "Copies of web pages, pictures and scripts the browser keeps to show sites \
                    faster. Your history, passwords and sign-ins are not touched. The browser \
                    must be closed."
            .to_string();
        (title, name, desc)
    }
}

pub fn category_meta(cid: &str, ctx: Option<&Ctx>) -> Option<CategoryMeta> {
    if let Some(spec) = browser_spec(cid) {
        let (_title, name, description) = browser_naming(ctx, spec);
        return Some(CategoryMeta {
            id: cid.to_string(),
            name,
            description,
            system: false,
            default: true,
        });
    }
    let (name, description, system, default) = match cid {
        "trash" => (
            "Recycle Bin",
            "Files and folders you deleted to the Recycle Bin. They stay there until you empty it; \
             after the clean-up they cannot be brought back.",
            false,
            false,
        ),
        "thumbnails" => (
            "Thumbnails",
            "Small preview pictures of your pictures, videos and documents, kept so folders open \
             faster. They are made again when needed.",
            false,
            true,
        ),
        "temp" => (
            "Temporary files",
            "Temporary files of yours in the shared temporary folders that nobody changed or \
             opened for more than a week. Programs usually remove these themselves.",
            false,
            true,
        ),
        "crash-user" => (
            "Your old crash reports",
            "Reports written when one of your programs stopped unexpectedly, older than a week. \
             They are only useful for reporting that problem.",
            false,
            true,
        ),
        "shell-logs" => (
            "Old logs of the desktop's own programs",
            "Log files the desktop's programs wrote more than a week ago. Recent logs are kept so a \
             problem of today can still be looked into.",
            false,
            true,
        ),
        "devcaches" => (
            "Developer download caches",
            "Packages that pip, npm and yarn downloaded once and keep in case they are needed again. \
             They are downloaded again when a program asks for them.",
            false,
            false,
        ),
        "fontcache" => (
            "Font cache",
            "The list of your fonts kept for a quick start of programs. It is built again at the next start.",
            false,
            false,
        ),
        "shadercache" => (
            "Graphics shader caches",
            "Compiled graphics programs of games and apps (Mesa and NVIDIA caches). Removing them \
             frees space; the first start of a game afterwards may stutter while they are built again.",
            false,
            false,
        ),
        "apt" => (
            "Downloaded package files",
            "Installer packages the package manager downloaded for updates and installs. Programs \
             are already installed from them; they are downloaded again if ever needed.",
            true,
            true,
        ),
        "journal" => (
            "System log journal",
            "The system's own log (the journal). Older entries are removed until it fits the size \
             or age you choose below; recent entries stay.",
            true,
            false,
        ),
        "crash-system" => (
            "System crash reports",
            "Reports the system wrote when a program or service stopped unexpectedly. They are only \
             needed to report that problem.",
            true,
            true,
        ),
        "coredumps" => (
            "Memory dumps of crashed programs",
            "Copies of a program's memory saved by the system when it crashed. They can be large and \
             are only useful to a developer looking into that crash.",
            true,
            true,
        ),
        "snaps" => (
            "Old snap revisions",
            "Earlier versions of snap packages, kept after an update so it could be undone. The \
             version in use is never removed.",
            true,
            false,
        ),
        "flatpak" => (
            "Unused Flatpak runtimes",
            "Shared parts of Flatpak apps that no installed app needs any more. Flatpak itself \
             decides what is unused.",
            true,
            false,
        ),
        "kernels" => (
            "Old kernels",
            "Earlier versions of the system's core (the kernel), kept after updates as a way back. \
             Each one is listed on its own; tick only the ones you are sure you no longer need. \
             The kernel running now and the newest other one (the way back) cannot be removed.",
            true,
            false,
        ),
        _ => return None,
    };
    Some(CategoryMeta {
        id: cid.to_string(),
        name: name.to_string(),
        description: description.to_string(),
        system,
        default,
    })
}

pub fn all_meta(ctx: Option<&Ctx>) -> Vec<CategoryMeta> {
    all_category_ids(true)
        .into_iter()
        .filter_map(|id| category_meta(id, ctx))
        .collect()
}

pub fn category_roots(cid: &str, ctx: &Ctx) -> Vec<String> {
    if let Some(spec) = browser_spec(cid) {
        return vec![format!("{}/{}", ctx.cache_home(), spec.cache)];
    }
    let c = ctx.cache_home();
    let home = ctx.home.as_deref().unwrap_or("/tmp");
    match cid {
        "trash" => vec![format!("{}/Trash", ctx.data_home())],
        "thumbnails" => vec![format!("{c}/thumbnails")],
        "temp" => vec![ctx.at("/tmp"), ctx.at("/var/tmp")],
        "crash-user" | "crash-system" => vec![ctx.at("/var/crash")],
        "shell-logs" => vec![format!("{}/nfua", ctx.state_home()), format!("{c}/nfua")],
        "devcaches" => vec![
            format!("{c}/pip"),
            format!("{home}/.npm/_cacache"),
            format!("{c}/yarn"),
        ],
        "fontcache" => vec![format!("{c}/fontconfig")],
        "shadercache" => vec![
            format!("{c}/mesa_shader_cache"),
            format!("{c}/mesa_shader_cache_db"),
            format!("{c}/nvidia/GLCache"),
            format!("{home}/.nv/GLCache"),
            format!("{c}/radv_builtin_shaders"),
        ],
        "apt" => vec![ctx.at("/var/cache/apt/archives")],
        "coredumps" => vec![ctx.at("/var/lib/systemd/coredump")],
        _ => Vec::new(),
    }
}

fn home_of(cid: &str, ctx: &Ctx) -> String {
    let roots = category_roots(cid, ctx);
    for r in &roots {
        if Path::new(r).exists() {
            return r.clone();
        }
    }
    match cid {
        "journal" => ctx.at("/var/log/journal"),
        "kernels" => ctx.at("/boot"),
        "snaps" => ctx.at("/var/lib/snapd"),
        "flatpak" => ctx.at("/var/lib/flatpak"),
        _ => roots.into_iter().next().unwrap_or_else(|| ctx.at("/")),
    }
}

// --------------------------------------------------------------------------- FileCategory rules

struct FileCatPolicy {
    system: bool,
    keep_dirs: bool,
    min_age_days: u64,
    owner_only: bool,
    kept_subdirs: &'static [&'static str],
}

fn file_policy(cid: &str) -> Option<FileCatPolicy> {
    if browser_spec(cid).is_some() {
        return Some(FileCatPolicy {
            system: false,
            keep_dirs: false,
            min_age_days: 0,
            owner_only: false,
            kept_subdirs: &[],
        });
    }
    match cid {
        "trash" => Some(FileCatPolicy {
            system: false,
            keep_dirs: false,
            min_age_days: 0,
            owner_only: false,
            kept_subdirs: &["files", "info", "expunged"],
        }),
        "thumbnails" | "devcaches" | "fontcache" | "shadercache" => Some(FileCatPolicy {
            system: false,
            keep_dirs: false,
            min_age_days: 0,
            owner_only: false,
            kept_subdirs: &[],
        }),
        "temp" => Some(FileCatPolicy {
            system: false,
            keep_dirs: false,
            min_age_days: 7,
            owner_only: true,
            kept_subdirs: &[],
        }),
        "crash-user" => Some(FileCatPolicy {
            system: false,
            keep_dirs: true,
            min_age_days: 7,
            owner_only: true,
            kept_subdirs: &[],
        }),
        "shell-logs" => Some(FileCatPolicy {
            system: false,
            keep_dirs: true,
            min_age_days: 7,
            owner_only: false,
            kept_subdirs: &[],
        }),
        "apt" | "crash-system" | "coredumps" => Some(FileCatPolicy {
            system: true,
            keep_dirs: true,
            min_age_days: 0,
            owner_only: false,
            kept_subdirs: &[],
        }),
        _ => None,
    }
}

fn temp_skip_first(first: &str) -> bool {
    if matches!(
        first,
        ".X11-unix" | ".ICE-unix" | ".XIM-unix" | ".font-unix" | ".Test-unix"
    ) {
        return true;
    }
    if let Some(rest) = first.strip_prefix(".X") {
        if let Some(mid) = rest.strip_suffix("lock") {
            let digits = mid.strip_suffix('-').unwrap_or(mid);
            if digits.bytes().all(|b| b.is_ascii_digit()) {
                return true;
            }
        }
    }
    let prefixes = [
        ".xfsm-ICE-",
        "systemd-private-",
        "com.google.Chrome.",
        ".com.google.Chrome.",
        "org.chromium.Chromium.",
        ".org.chromium.Chromium.",
        "com.brave.Browser.",
        ".com.brave.Browser.",
        "com.vivaldi.Vivaldi.",
        ".com.vivaldi.Vivaldi.",
        "dbus-",
        "ssh-",
        "tmux-",
        "nfua-",
    ];
    prefixes.iter().any(|p| first.starts_with(p))
}

/// Probe any `*.lock` regular file with non-blocking `flock(LOCK_EX | LOCK_NB)` (`O_NOFOLLOW`)
/// so live daemon lockfiles are never unlinked out from under running processes.
fn is_actively_locked_lockfile(path: &str) -> bool {
    if !path.ends_with(".lock") {
        return false;
    }
    let Ok(f) = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    else {
        return false;
    };
    let Ok(meta) = f.metadata() else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        unsafe {
            libc::flock(f.as_raw_fd(), libc::LOCK_UN);
        }
        false
    } else {
        let err = std::io::Error::last_os_error();
        err.kind() == std::io::ErrorKind::WouldBlock || err.raw_os_error() == Some(libc::EWOULDBLOCK)
    }
}

fn is_shell_log_name(name: &str) -> bool {
    if name.ends_with(".log")
        || name.ends_with(".log.gz")
        || name.ends_with(".log.old")
        || name.ends_with(".old")
    {
        return true;
    }
    if let Some((_, tail)) = name.rsplit_once(".log.") {
        return !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

fn wanted_stat(
    cid: &str,
    pol: &FileCatPolicy,
    ctx: &Ctx,
    roots: &[String],
    path: &str,
    stat: (u32, u32, i64, i64),
) -> bool {
    let (mode, uid, mtime, atime) = stat;
    let ftype = mode & libc::S_IFMT;
    if matches!(
        ftype,
        libc::S_IFSOCK | libc::S_IFIFO | libc::S_IFCHR | libc::S_IFBLK
    ) {
        return false;
    }
    if pol.owner_only && uid != ctx.uid {
        return false;
    }
    if pol.min_age_days > 0 {
        let newest = mtime.max(atime) as f64;
        if ctx.now() - newest < (pol.min_age_days as f64) * DAY {
            return false;
        }
    }
    let basename = Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    match cid {
        "temp" => {
            for r in roots {
                if guard::inside(path, r) && path != r {
                    let tail = path[r.len()..].trim_start_matches('/');
                    let first = tail.split('/').next().unwrap_or("");
                    if temp_skip_first(first) {
                        return false;
                    }
                }
            }
            if matches!(
                basename,
                "SingletonCookie" | "SingletonLock" | "SingletonSocket"
            ) {
                return false;
            }
            if ftype != libc::S_IFDIR {
                if let Some(parent) = Path::new(path).parent() {
                    if fs::symlink_metadata(parent.join("SingletonSocket")).is_ok() {
                        return false;
                    }
                }
            }
            true
        }
        "crash-user" => {
            let uid_marker = format!(".{}.", ctx.uid);
            (basename.ends_with(".crash")
                || basename.ends_with(".upload")
                || basename.ends_with(".uploaded"))
                && basename.contains(&uid_marker)
        }
        "shell-logs" => is_shell_log_name(basename),
        "apt" => path.ends_with(".deb"),
        _ => true,
    }
}

fn usable_roots(cid: &str, ctx: &Ctx, system: bool) -> (Option<Fence>, Vec<String>, String) {
    if !system && ctx.home.is_none() {
        return (None, Vec::new(), "home folder is unknown".to_string());
    }
    let all_roots = category_roots(cid, ctx);
    let existing: Vec<String> = all_roots
        .into_iter()
        .filter(|r| {
            fs::symlink_metadata(r)
                .map(|m| m.is_dir() && !m.file_type().is_symlink())
                .unwrap_or(false)
        })
        .collect();
    if existing.is_empty() {
        return (None, Vec::new(), String::new());
    }
    let mut good = Vec::new();
    let mut why = String::new();
    for r in existing {
        match ctx.fence(std::slice::from_ref(&r), system) {
            Ok(_) => good.push(r),
            Err(e) => why = e.0,
        }
    }
    if good.is_empty() {
        return (None, Vec::new(), why);
    }
    match ctx.fence(&good, system) {
        Ok(f) => (Some(f), good, why),
        Err(e) => (None, Vec::new(), e.0),
    }
}

fn collect_files(
    cid: &str,
    pol: &FileCatPolicy,
    ctx: &Ctx,
    fence: &Fence,
    roots: &[String],
) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    for r in roots {
        for (top, _dirs, names) in fence.walk(r) {
            for n in names {
                let p = format!("{top}/{n}");
                let Ok(md) = fs::symlink_metadata(&p) else {
                    continue;
                };
                if md.file_type().is_symlink() && !fence.link_stays(&p) {
                    continue;
                }
                if wanted_stat(
                    cid,
                    pol,
                    ctx,
                    roots,
                    &p,
                    (md.mode(), md.uid(), md.mtime(), md.atime()),
                ) {
                    out.push((p, guard::allocated(&md)));
                }
            }
        }
    }
    out
}

fn scan_file_category(cid: &str, ctx: &Ctx) -> ScanResult {
    let Some(pol) = file_policy(cid) else {
        return ScanResult {
            available: false,
            reason: format!("unknown category: {cid}"),
            ..ScanResult::default()
        };
    };
    let (fence_opt, roots, why) = usable_roots(cid, ctx, pol.system);
    let Some(fence) = fence_opt else {
        let fallback_view = if !pol.system && ctx.home.is_none() {
            None
        } else {
            category_roots(cid, ctx).into_iter().next()
        };
        return ScanResult {
            available: why.is_empty(),
            reason: why,
            view: fallback_view,
            ..ScanResult::default()
        };
    };
    let files = collect_files(cid, &pol, ctx, &fence, &roots);
    let size: u64 = files.iter().map(|(_, s)| *s).sum();
    let count = files.len() as u64;
    let items: Vec<String> = files.into_iter().take(SAMPLE).map(|(p, _)| p).collect();
    ScanResult {
        size,
        files: count,
        items,
        available: true,
        reason: why,
        view: roots.into_iter().next(),
        options: json!({}),
        extra: Map::new(),
        estimate: false,
    }
}

fn clean_file_category<F>(cid: &str, ctx: &Ctx, mut report: Option<F>) -> CleanedResult
where
    F: FnMut(u64),
{
    let Some(pol) = file_policy(cid) else {
        return CleanedResult {
            id: cid.to_string(),
            detail: format!("unknown category: {cid}"),
            ..CleanedResult::default()
        };
    };
    let (fence_opt, roots, why) = usable_roots(cid, ctx, pol.system);
    let Some(fence) = fence_opt else {
        return CleanedResult {
            id: cid.to_string(),
            detail: if why.is_empty() {
                "nothing to clean".to_string()
            } else {
                why
            },
            ..CleanedResult::default()
        };
    };

    let mut out = CleanedResult {
        id: cid.to_string(),
        ..CleanedResult::default()
    };

    // Snapshot candidate subdirectories BEFORE unlinking files (which changes parent mtime).
    let mut old_dirs: Vec<String> = Vec::new();
    if !pol.keep_dirs {
        let mut seen = HashSet::new();
        for r in &roots {
            for d in fence.all_dirs(r) {
                if d == *r {
                    continue;
                }
                let rel = d.strip_prefix(r).unwrap_or(&d).trim_start_matches('/');
                if pol.kept_subdirs.contains(&rel) {
                    continue;
                }
                if let Ok(md) = fs::symlink_metadata(&d) {
                    let ok = if pol.min_age_days > 0 || pol.owner_only {
                        wanted_stat(
                            cid,
                            &pol,
                            ctx,
                            &roots,
                            &d,
                            (md.mode(), md.uid(), md.mtime(), md.atime()),
                        )
                    } else {
                        true
                    };
                    if ok && seen.insert(d.clone()) {
                        old_dirs.push(d);
                    }
                }
            }
        }
    }

    let files = collect_files(cid, &pol, ctx, &fence, &roots);
    for (p, _sz) in files {
        if is_actively_locked_lockfile(&p) {
            out.skipped.push(p);
            continue;
        }
        let p_clone = p.clone();
        let keep_fn = |st: &libc::stat| -> bool {
            !wanted_stat(
                cid,
                &pol,
                ctx,
                &roots,
                &p_clone,
                (st.st_mode, st.st_uid, st.st_mtime, st.st_atime),
            ) || is_actively_locked_lockfile(&p_clone)
        };
        match fence.remove_file(&p, Some(keep_fn)) {
            Ok(freed) => {
                if freed > 0 || fs::symlink_metadata(&p).is_err() {
                    out.freed += freed;
                    out.files += 1;
                }
            }
            Err(e) => out.problems.push(format!("{p}: {e}")),
        }
        if let Some(ref mut cb) = report {
            cb(out.freed);
        }
    }

    old_dirs.sort_by_key(|d| std::cmp::Reverse(d.len()));
    for d in old_dirs {
        let _ = fence.remove_empty_dir::<fn(&libc::stat) -> bool>(&d, None);
    }

    out.capped()
}

// --------------------------------------------------------------------------- Trash extras

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn trash_originals(ctx: &Ctx) -> Vec<Value> {
    let info_dir = format!("{}/Trash/info", ctx.data_home());
    let Ok(rd) = fs::read_dir(&info_dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut out = Vec::new();
    for n in names {
        let Some(stem) = n.strip_suffix(".trashinfo") else {
            continue;
        };
        let Ok(text) = fs::read_to_string(format!("{info_dir}/{n}")) else {
            continue;
        };
        let mut path = String::new();
        let mut date = String::new();
        for line in text.lines() {
            if let Some(v) = line.strip_prefix("Path=") {
                path = percent_decode(v);
            } else if let Some(v) = line.strip_prefix("DeletionDate=") {
                date = v.to_string();
            }
        }
        out.push(json!({"name": stem, "path": path, "deleted": date}));
    }
    out
}

// --------------------------------------------------------------------------- Browser running lock

fn trailing_digits_pid(target: &str) -> Option<i64> {
    let bytes = target.as_bytes();
    let mut i = bytes.len();
    while i > 0 && bytes[i - 1].is_ascii_digit() {
        i -= 1;
    }
    if i == bytes.len() {
        return None;
    }
    target[i..].parse::<i64>().ok()
}

fn browser_running_pid(ctx: &Ctx, spec: &BrowserSpec) -> Option<i64> {
    let mut locks = Vec::new();
    if !spec.profiles {
        locks.push(format!("{}/{}/SingletonLock", ctx.config_home(), spec.config));
    } else {
        let home = ctx.home.as_deref().unwrap_or("/tmp");
        let mut prof_dirs = vec![format!("{home}/{}", spec.config)];
        let xdg_sub = spec.config.trim_start_matches('.');
        if !xdg_sub.is_empty() {
            let xdg_prof = format!("{}/{xdg_sub}", ctx.config_home());
            if !prof_dirs.contains(&xdg_prof) {
                prof_dirs.push(xdg_prof);
            }
        }
        for prof in prof_dirs {
            if let Ok(rd) = fs::read_dir(&prof) {
                let mut names: Vec<String> = rd
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                names.sort();
                for n in names {
                    locks.push(format!("{prof}/{n}/lock"));
                }
            }
        }
    }
    for lk in locks {
        if let Ok(target) = fs::read_link(&lk) {
            let t = target.to_string_lossy();
            if let Some(pid) = trailing_digits_pid(&t) {
                if ctx.pid_alive(pid) {
                    return Some(pid);
                }
            }
        }
    }
    None
}

// --------------------------------------------------------------------------- System categories

pub fn journal_option_args(options: Option<&Value>) -> Result<String, String> {
    let map = match options {
        Some(Value::Object(m)) if !m.is_empty() => m.clone(),
        _ => {
            let mut m = Map::new();
            m.insert("vacuum_size".into(), json!(JOURNAL_DEFAULT_SIZE));
            m
        }
    };
    if map.len() != 1
        || map
            .keys()
            .any(|k| k != "vacuum_size" && k != "vacuum_time")
    {
        return Err("choose one of vacuum_size / vacuum_time".to_string());
    }
    if let Some(v) = map.get("vacuum_size") {
        let s = v.as_str().unwrap_or("");
        if !JOURNAL_SIZES.contains(&s) {
            return Err(format!("size not offered: {s:?}"));
        }
        return Ok(format!("--vacuum-size={s}"));
    }
    if let Some(v) = map.get("vacuum_time") {
        let s = v.as_str().unwrap_or("");
        if !JOURNAL_AGES.contains(&s) {
            return Err(format!("age not offered: {s:?}"));
        }
        return Ok(format!("--vacuum-time={s}"));
    }
    Err("choose one of vacuum_size / vacuum_time".to_string())
}

fn scan_journal(ctx: &Ctx) -> ScanResult {
    let (rc, out, _err) = ctx.run(&["journalctl", "--disk-usage"], 120);
    let used = if rc == 0 { parse_size(&out) } else { None };
    let Some(used_bytes) = used else {
        return ScanResult {
            available: false,
            reason: "The journal's size could not be read.".to_string(),
            ..ScanResult::default()
        };
    };
    let mut estimates = Map::new();
    for s in JOURNAL_SIZES {
        let target = parse_size(s).unwrap_or(0);
        estimates.insert((*s).to_string(), json!(used_bytes.saturating_sub(target)));
    }
    let gain = estimates
        .get(JOURNAL_DEFAULT_SIZE)
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let mut extra = Map::new();
    extra.insert("used".into(), json!(used_bytes));
    ScanResult {
        size: gain,
        files: 0,
        items: Vec::new(),
        available: true,
        reason: String::new(),
        view: Some(ctx.at("/var/log/journal")),
        options: json!({
            "sizes": JOURNAL_SIZES,
            "ages": JOURNAL_AGES,
            "default": {"vacuum_size": JOURNAL_DEFAULT_SIZE},
            "estimates": estimates,
        }),
        extra,
        estimate: true,
    }
}

fn valid_snap_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn scan_snaps(ctx: &Ctx) -> ScanResult {
    let (rc, out, _err) = ctx.run(&["snap", "list", "--all"], 120);
    if rc == 127 {
        let mut extra = Map::new();
        extra.insert("absent".into(), json!(true));
        return ScanResult {
            available: false,
            reason: "snap is not installed".to_string(),
            extra,
            ..ScanResult::default()
        };
    }
    let mut rows = Vec::new();
    if rc == 0 {
        for line in out.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() >= 6
                && f[f.len() - 1].split(',').any(|n| n == "disabled")
                && valid_snap_name(f[0])
                && f[2].bytes().all(|b| b.is_ascii_digit())
            {
                rows.push((f[0].to_string(), f[2].to_string()));
            }
        }
    }
    let mut size = 0u64;
    let mut items = Vec::new();
    for (name, rev) in &rows {
        let p = ctx.at(&format!("/var/lib/snapd/snaps/{name}_{rev}.snap"));
        if let Ok(md) = fs::metadata(&p) {
            size += md.len();
        }
        items.push(format!("{name}={rev}"));
    }
    let options = json!({"revisions": items});
    ScanResult {
        size,
        files: rows.len() as u64,
        items,
        available: true,
        reason: String::new(),
        view: None,
        options,
        extra: Map::new(),
        estimate: false,
    }
}

fn is_flatpak_ignored_runtime(r: &str) -> bool {
    for suffix in [".GL", ".GL32", ".Locale", ".Debug", ".Sources"] {
        if let Some(pos) = r.find(suffix) {
            let after = &r[pos + suffix.len()..];
            if after.is_empty()
                || !after
                    .as_bytes()
                    .first()
                    .map(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .unwrap_or(false)
            {
                return true;
            }
        }
    }
    r.contains(".Platform.GL") || r.contains(".Platform.VAAPI")
}

fn scan_flatpak(ctx: &Ctx) -> ScanResult {
    let (rc, out, _err) = ctx.run(
        &[
            "flatpak",
            "list",
            "--system",
            "--runtime",
            "--columns=ref,size",
        ],
        120,
    );
    if rc == 127 {
        let mut extra = Map::new();
        extra.insert("absent".into(), json!(true));
        return ScanResult {
            available: false,
            reason: "Flatpak is not installed".to_string(),
            extra,
            ..ScanResult::default()
        };
    }
    let (_rc2, used_out, _e) = ctx.run(
        &["flatpak", "list", "--system", "--app", "--columns=runtime"],
        120,
    );
    let used: HashSet<String> = used_out
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    let mut size = 0u64;
    let mut items = Vec::new();
    for line in out.lines() {
        let mut cols = line.split('\t');
        let raw_ref = cols.next().unwrap_or("").trim();
        let size_col = cols.next().unwrap_or("");
        let r = raw_ref.strip_prefix("runtime/").unwrap_or(raw_ref);
        if r.is_empty() || used.contains(r) || is_flatpak_ignored_runtime(r) {
            continue;
        }
        items.push(r.to_string());
        size += parse_size(size_col).unwrap_or(0);
    }
    ScanResult {
        size,
        files: items.len() as u64,
        items,
        available: true,
        reason: String::new(),
        view: None,
        options: json!({}),
        extra: Map::new(),
        estimate: true,
    }
}

// --------------------------------------------------------------------------- Kernels

pub fn kernel_vkey(v: &str) -> Vec<u64> {
    let mut out = Vec::new();
    let mut cur: Option<u64> = None;
    for b in v.bytes() {
        if b.is_ascii_digit() {
            let d = (b - b'0') as u64;
            cur = Some(cur.unwrap_or(0).saturating_mul(10).saturating_add(d));
        } else if let Some(n) = cur.take() {
            out.push(n);
        }
    }
    if let Some(n) = cur {
        out.push(n);
    }
    out
}

fn parse_version_prefix(s: &str) -> Option<(&str, &str)> {
    // Match `\d+\.\d+(?:\.\d+)?-\d+` at start of `s`.
    let b = s.as_bytes();
    let mut i = 0;
    let start_num = |idx: &mut usize| -> bool {
        let s0 = *idx;
        while *idx < b.len() && b[*idx].is_ascii_digit() {
            *idx += 1;
        }
        *idx > s0
    };
    if !start_num(&mut i) || i >= b.len() || b[i] != b'.' {
        return None;
    }
    i += 1;
    if !start_num(&mut i) {
        return None;
    }
    if i < b.len() && b[i] == b'.' {
        let save = i;
        i += 1;
        if !start_num(&mut i) {
            i = save;
        }
    }
    if i >= b.len() || b[i] != b'-' {
        return None;
    }
    i += 1;
    if !start_num(&mut i) {
        return None;
    }
    Some((&s[..i], &s[i..]))
}

fn valid_flavor_tail(tail: &str) -> bool {
    if tail.is_empty() {
        return true;
    }
    let Some(flav) = tail.strip_prefix('-') else {
        return false;
    };
    let b = flav.as_bytes();
    !b.is_empty()
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// Match `KPKG` regex from `system.py` and extract the kernel version (`"6.8.0-40"`).
pub fn parse_kernel_pkg_version(pkg: &str) -> Option<String> {
    let rest = pkg.strip_prefix("linux-")?;
    let direct_prefixes = [
        "image-unsigned-",
        "image-",
        "modules-extra-unsigned-",
        "modules-extra-",
        "modules-unsigned-",
        "modules-",
        "headers-unsigned-",
        "headers-",
        "tools-unsigned-",
        "tools-",
        "cloud-tools-unsigned-",
        "cloud-tools-",
        "buildinfo-unsigned-",
        "buildinfo-",
    ];
    for pref in direct_prefixes {
        if let Some(after) = rest.strip_prefix(pref) {
            if let Some((ver, tail)) = parse_version_prefix(after) {
                if valid_flavor_tail(tail) {
                    return Some(ver.to_string());
                }
            }
        }
    }
    let nv_prefixes = [
        "main-modules-",
        "modules-nvidia-",
        "objects-nvidia-",
        "signatures-nvidia-",
    ];
    for pref in nv_prefixes {
        if let Some(after) = rest.strip_prefix(pref) {
            // Find `-<VER><tail>` after a non-empty `[a-z0-9][a-z0-9.-]*` token.
            let bytes = after.as_bytes();
            for idx in 1..bytes.len() {
                if bytes[idx] == b'-' {
                    let tok = &after[..idx];
                    let tb = tok.as_bytes();
                    let tok_ok = !tb.is_empty()
                        && (tb[0].is_ascii_lowercase() || tb[0].is_ascii_digit())
                        && tb.iter().all(|c| {
                            c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'.' || *c == b'-'
                        });
                    if tok_ok {
                        if let Some((ver, tail)) = parse_version_prefix(&after[idx + 1..]) {
                            if valid_flavor_tail(tail) {
                                return Some(ver.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

pub fn kernel_fallbacks(images: &[String], run: &str) -> HashSet<String> {
    let mut order: Vec<String> = images.to_vec();
    order.sort_by_key(|v| kernel_vkey(v));
    if !order.iter().any(|v| v == run) {
        return order.into_iter().rev().take(2).collect();
    }
    let others: Vec<String> = order.into_iter().filter(|v| v != run).collect();
    others.into_iter().rev().take(1).collect()
}

pub fn running_kernel_version(ctx: &Ctx) -> String {
    let raw = kernel_uname_release(ctx);
    if let Some((ver, _)) = parse_version_prefix(&raw) {
        ver.to_string()
    } else {
        raw
    }
}

/// The helper's plan as rows: what it keeps (and why) is never offered.
pub fn scan_from_plan(plan: &Value) -> ScanResult {
    if let Some(text) = plan["refuse"]["text"].as_str() {
        return ScanResult { available: false, reason: text.to_string(), ..ScanResult::default() };
    }
    let mut rows = Vec::new();
    let mut offer_items = Vec::new();
    let mut offered = 0u64;
    for k in plan["kernels"].as_array().into_iter().flatten() {
        let mut packages: Vec<String> =
            k["packages"].as_array().into_iter().flatten().filter_map(|p| p.as_str().map(str::to_string)).collect();
        if packages.is_empty() {
            continue;
        }
        packages.sort();
        let why_codes: Vec<&str> = k["why"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let keep = k["keep"] == true;
        let running = why_codes.contains(&"running");
        let why = if running {
            "This is the kernel running now.".to_string()
        } else if keep {
            "This is the way back: the newest other kernel, kept in case the running one fails to start.".to_string()
        } else {
            String::new()
        };
        let version = k["abi"].as_str().unwrap_or("").to_string();
        let size = k["bytes"].as_u64().unwrap_or(0);
        if !keep {
            offer_items.push(format!("{version} ({} packages)", packages.len()));
            offered += size;
        }
        rows.push(KernelRow {
            version,
            packages,
            size,
            running,
            newest: why_codes.iter().any(|w| w.starts_with("newest")),
            fallback: keep && !running,
            blocked: keep,
            why,
        });
    }
    let mut extra = Map::new();
    extra.insert("offered".into(), json!(offered));
    extra.insert("running".into(), plan["running"].clone());
    extra.insert("plan_id".into(), plan["plan_id"].clone());
    ScanResult {
        size: 0,
        files: 0,
        items: offer_items,
        available: true,
        reason: String::new(),
        view: None,
        options: json!({"kernels": rows, "default": {"versions": []}}),
        extra,
        estimate: false,
    }
}

fn scan_kernels(ctx: &Ctx) -> ScanResult {
    // On the real system App Installer's helper decides (one planner for every window).
    let real = ctx.root.is_empty() || ctx.root == "/";
    if real && !ctx.env.contains_key("NFUA_CLEANUP_BUS_ADDRESS") {
        if let Some(plan) = crate::dbus_client::kernel_plan() {
            return scan_from_plan(&plan);
        }
    }
    let (rc, out, _err) = ctx.run(
        &[
            "dpkg-query",
            "-W",
            "-f=${Package}\t${Status}\t${Installed-Size}\n",
            "linux-image-*",
            "linux-modules-*",
            "linux-headers-*",
            "linux-tools-*",
            "linux-cloud-tools-*",
            "linux-buildinfo-*",
            "linux-main-modules-*",
            "linux-objects-nvidia-*",
            "linux-signatures-nvidia-*",
        ],
        120,
    );
    if rc == 127 {
        let mut extra = Map::new();
        extra.insert("absent".into(), json!(true));
        return ScanResult {
            available: false,
            reason: "dpkg is not installed".to_string(),
            extra,
            ..ScanResult::default()
        };
    }

    let mut found: BTreeMap<String, (Vec<String>, u64)> = BTreeMap::new();
    for line in out.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 3 || !f[1].ends_with(" installed") {
            continue;
        }
        let first_word = f[1].split_whitespace().next().unwrap_or("");
        if first_word != "install" && first_word != "hold" {
            continue;
        }
        let Some(ver) = parse_kernel_pkg_version(f[0]) else {
            continue;
        };
        let kb = f[2].trim().parse::<u64>().unwrap_or(0);
        let entry = found.entry(ver).or_insert_with(|| (Vec::new(), 0));
        entry.0.push(f[0].to_string());
        entry.1 += kb.saturating_mul(1024);
    }

    let run = running_kernel_version(ctx);
    let images: Vec<String> = found
        .iter()
        .filter(|(_, (pkgs, _))| pkgs.iter().any(|p| p.starts_with("linux-image-")))
        .map(|(v, _)| v.clone())
        .collect();
    let newest = images
        .iter()
        .max_by_key(|v| kernel_vkey(v))
        .cloned();
    let fallback = kernel_fallbacks(&images, &run);

    let mut versions: Vec<String> = found.keys().cloned().collect();
    versions.sort_by_key(|a| std::cmp::Reverse(kernel_vkey(a)));

    let mut rows = Vec::new();
    let mut offer_items = Vec::new();
    let mut offered = 0u64;
    for v in versions {
        let (mut pkgs, size) = found.remove(&v).unwrap_or_default();
        pkgs.sort();
        let is_running = v == run;
        let is_fallback = fallback.contains(&v);
        let is_newest = newest.as_deref() == Some(v.as_str());
        let why = if is_running {
            "This is the kernel running now.".to_string()
        } else if is_fallback {
            "This is the way back: the newest other kernel, kept in case the running one fails to start.".to_string()
        } else {
            String::new()
        };
        let blocked = !why.is_empty();
        if !blocked {
            offer_items.push(format!("{v} ({} packages)", pkgs.len()));
            offered += size;
        }
        rows.push(KernelRow {
            version: v,
            packages: pkgs,
            size,
            running: is_running,
            newest: is_newest,
            fallback: is_fallback,
            blocked,
            why,
        });
    }

    let mut extra = Map::new();
    extra.insert("offered".into(), json!(offered));
    extra.insert("running".into(), json!(run));

    ScanResult {
        size: 0,
        files: 0,
        items: offer_items,
        available: true,
        reason: String::new(),
        view: None,
        options: json!({
            "kernels": rows,
            "default": {"versions": []},
        }),
        extra,
        estimate: false,
    }
}

// --------------------------------------------------------------------------- Public Scan / Plan / Clean

pub fn scan_one(cid: &str, ctx: &Ctx) -> (CategoryMeta, ScanResult) {
    let meta = category_meta(cid, Some(ctx)).expect("known category id");
    if let Some(spec) = browser_spec(cid) {
        let (title, _name, _desc) = browser_naming(Some(ctx), spec);
        let pid = browser_running_pid(ctx, spec);
        let mut s = scan_file_category(cid, ctx);
        if let Some(pid) = pid {
            if s.available {
                s.available = false;
                s.reason = format!("{title} is open. Close it to clean its cache.");
                s.extra.insert("pid".into(), json!(pid));
            }
        }
        return (meta, s);
    }
    let s = match cid {
        "trash" => {
            let mut s = scan_file_category("trash", ctx);
            if s.available {
                let orig = trash_originals(ctx);
                let count = orig.len();
                let sample: Vec<Value> = orig.into_iter().take(SAMPLE).collect();
                s.extra.insert("originals".into(), Value::Array(sample));
                s.extra.insert("entries".into(), json!(count));
                s.view = Some(format!("{}/Trash/files", ctx.data_home()));
            }
            s
        }
        "journal" => scan_journal(ctx),
        "snaps" => scan_snaps(ctx),
        "flatpak" => scan_flatpak(ctx),
        "kernels" => scan_kernels(ctx),
        _ => scan_file_category(cid, ctx),
    };
    (meta, s)
}

pub fn scan_run<F>(
    ctx: &Ctx,
    drive_wanted: Option<&str>,
    system_too: bool,
    only: Option<&HashSet<String>>,
    mut progress: Option<F>,
) -> Result<ScanReport, String>
where
    F: FnMut(usize, usize, &str),
{
    let t0 = Instant::now();
    let ds = drives::drives(ctx);
    let drive: Option<DriveInfo> = if let Some(wanted) = drive_wanted {
        match drives::find(&ds, wanted) {
            Some(d) => Some(d.clone()),
            None => return Err(format!("no such drive: {wanted}")),
        }
    } else if !ds.is_empty() {
        drives::drive_for_path(&ds, ctx.home.as_deref().unwrap_or(&ctx.at("/"))).cloned()
    } else {
        None
    };

    let cids: Vec<&'static str> = all_category_ids(system_too)
        .into_iter()
        .filter(|id| only.map(|s| s.contains(*id)).unwrap_or(true))
        .collect();
    let total_cats = cids.len();
    let mut out = Vec::new();

    for (i, cid) in cids.iter().enumerate() {
        let label = category_meta(cid, Some(ctx))
            .map(|m| m.name)
            .unwrap_or_else(|| (*cid).to_string());
        if let Some(ref mut cb) = progress {
            cb(i, total_cats, &label);
        }
        if let Some(ref d) = drive {
            if !ds.is_empty() {
                if let Some(cat_drv) = drives::drive_for_path(&ds, &home_of(cid, ctx)) {
                    if cat_drv.dev != d.dev {
                        continue;
                    }
                }
            }
        }

        let (meta, s) = scan_one(cid, ctx);
        if hidden_when_absent(cid)
            && s.extra
                .get("absent")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            continue;
        }
        if cid.starts_with("browser-") && s.files == 0 {
            let root = category_roots(cid, ctx).into_iter().next().unwrap_or_default();
            if !Path::new(&root).is_dir() {
                continue;
            }
        }
        out.push(CategoryReport::from_meta_scan(meta, s));
    }

    if let Some(ref mut cb) = progress {
        cb(total_cats, total_cats, "");
    }

    let total_default: u64 = out
        .iter()
        .filter(|e| e.default && e.available)
        .map(|e| e.size)
        .sum();
    let total: u64 = out.iter().filter(|e| e.available).map(|e| e.size).sum();
    let secs = (t0.elapsed().as_secs_f64() * 100.0).round() / 100.0;

    Ok(ScanReport {
        app: APP.to_string(),
        drive,
        drives: ds,
        system: system_too,
        categories: out,
        total_default,
        total,
        seconds: secs,
    })
}

pub fn plan_run(
    ctx: &Ctx,
    ids: &[String],
    drive_wanted: Option<&str>,
    options: &HashMap<String, Value>,
) -> Result<Value, String> {
    let only: HashSet<String> = ids.iter().cloned().collect();
    let rep = scan_run::<fn(usize, usize, &str)>(ctx, drive_wanted, true, Some(&only), None)?;
    let mut out_vals = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut total = 0u64;

    for mut e in rep.categories {
        seen_ids.insert(e.id.clone());
        let mut opt = options.get(&e.id).cloned();
        if e.id == "journal" {
            journal_option_args(opt.as_ref())?;
            let resolved = opt
                .clone()
                .unwrap_or_else(|| json!({"vacuum_size": JOURNAL_DEFAULT_SIZE}));
            if let Some(key) = resolved.get("vacuum_size").and_then(Value::as_str) {
                if let Some(est) = e.journal_estimate(key) {
                    e.size = est;
                }
            }
            opt = Some(resolved);
        }
        let mut val = serde_json::to_value(&e).map_err(|err| err.to_string())?;
        if e.id == "kernels" {
            let want: Vec<String> = opt
                .as_ref()
                .and_then(|o| o.get("versions"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToString::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let rows_map: HashMap<String, KernelRow> = e
                .kernels()
                .into_iter()
                .map(|r| (r.version.clone(), r))
                .collect();
            let mut chosen = Vec::new();
            let mut refused = Vec::new();
            let mut ksize = 0u64;
            for v in want {
                if let Some(row) = rows_map.get(&v) {
                    if !row.blocked {
                        ksize += row.size;
                        chosen.push(row.clone());
                    } else {
                        refused.push(v);
                    }
                } else {
                    refused.push(v);
                }
            }
            e.size = ksize;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("chosen".into(), serde_json::to_value(&chosen).unwrap_or(json!([])));
                obj.insert("refused".into(), json!(refused));
                obj.insert("size".into(), json!(ksize));
            }
        }
        if let Some(obj) = val.as_object_mut() {
            obj.insert("option".into(), opt.unwrap_or(Value::Null));
        }
        if e.available {
            total += e.size;
        }
        out_vals.push(val);
    }

    let mut missing: Vec<String> = only
        .into_iter()
        .filter(|id| !seen_ids.contains(id))
        .collect();
    missing.sort();

    Ok(json!({
        "drive": rep.drive,
        "categories": out_vals,
        "unknown_or_other_drive": missing,
        "total": total,
        "deletes_nothing": true,
    }))
}

pub fn clean_run<F>(
    ctx: &Ctx,
    ids: &[String],
    options: &HashMap<String, Value>,
    helper: Option<&CleanupClient>,
    mut report: Option<F>,
) -> Result<Vec<CleanedResult>, String>
where
    F: FnMut(&str, u64),
{
    if let Some(why) = gate::refusal(Some(&ctx.env)) {
        return Err(why.to_string());
    }
    let mut out = Vec::new();
    for cid in ids {
        if !is_known_id(cid) {
            out.push(CleanedResult {
                id: cid.clone(),
                problems: vec!["unknown category".to_string()],
                ..CleanedResult::default()
            });
            continue;
        }
        if is_system_id(cid) {
            let Some(client) = helper else {
                out.push(CleanedResult {
                    id: cid.clone(),
                    problems: vec!["the system part is not installed".to_string()],
                    ..CleanedResult::default()
                });
                continue;
            };
            let opt = options.get(cid).cloned().unwrap_or_else(|| json!({}));
            let res = match client.clean(cid, &opt) {
                Ok(v) => CleanedResult {
                    id: cid.clone(),
                    freed: v.get("freed").and_then(Value::as_u64).unwrap_or(0),
                    files: v.get("files").and_then(Value::as_u64).unwrap_or(0),
                    problems: v
                        .get("problems")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str().map(ToString::to_string))
                                .collect()
                        })
                        .unwrap_or_default(),
                    skipped: v
                        .get("skipped")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|x| x.as_str().map(ToString::to_string))
                                .collect()
                        })
                        .unwrap_or_default(),
                    detail: v
                        .get("detail")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                },
                Err(e) => CleanedResult {
                    id: cid.clone(),
                    problems: vec![e.words()],
                    ..CleanedResult::default()
                },
            };
            let freed = res.freed;
            out.push(res.capped());
            if let Some(ref mut cb) = report {
                cb(cid, freed);
            }
            continue;
        }

        if let Some(spec) = browser_spec(cid) {
            if ctx.home.is_some() && browser_running_pid(ctx, spec).is_some() {
                let (title, _, _) = browser_naming(Some(ctx), spec);
                out.push(CleanedResult {
                    id: cid.clone(),
                    skipped: vec![cid.clone()],
                    detail: format!("{title} is open: its cache was left alone"),
                    ..CleanedResult::default()
                });
                if let Some(ref mut cb) = report {
                    cb(cid, 0);
                }
                continue;
            }
        }

        let res = clean_file_category(
            cid,
            ctx,
            report
                .as_mut()
                .map(|cb| move |freed: u64| cb(cid.as_str(), freed)),
        );
        let freed = res.freed;
        out.push(res);
        if let Some(ref mut cb) = report {
            cb(cid, freed);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[test]
    fn temp_skip_protects_nfua_prefix_and_active_lockfiles() {
        assert!(temp_skip_first("nfua-runtime-1000"));
        assert!(temp_skip_first("nfua-lockscreen-1000"));
        assert!(!temp_skip_first("ordinary-tmp-dir"));

        let dir = std::env::temp_dir().join(format!("nfua-cleanup-flock-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let held_path = dir.join("live.lock");
        let stale_path = dir.join("stale.lock");
        let held_f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&held_path)
            .unwrap();
        assert_eq!(unsafe { libc::flock(held_f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        fs::write(&stale_path, "0").unwrap();

        assert!(is_actively_locked_lockfile(held_path.to_str().unwrap()));
        assert!(!is_actively_locked_lockfile(stale_path.to_str().unwrap()));

        drop(held_f);
        assert!(!is_actively_locked_lockfile(held_path.to_str().unwrap()));
        let _ = fs::remove_dir_all(&dir);
    }
}
