//! Fast filesystem listing, natural sort, drive discovery, breadcrumbs, and icon resolution
//! for `nfua-filedialog-rs`.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;

use nfua_common_rs::config;
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::Value;

use crate::fdcore::{glob_match, normalize_path, FileFilter};

// ---------------------------------------------------------------------------
// Directory Entry & Sorting
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortCol {
    Name,
    Date,
    Type,
    Size,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Details,
    List,
    Small,
    Medium,
    Large,
    XLarge,
}

impl ViewMode {
    pub fn from_str(s: &str) -> Self {
        match s {
            "list" => Self::List,
            "small" => Self::Small,
            "medium" => Self::Medium,
            "large" => Self::Large,
            "xlarge" => Self::XLarge,
            _ => Self::Details,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Details => "details",
            Self::List => "list",
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
            Self::XLarge => "xlarge",
        }
    }

    pub fn next_cycle(self) -> Self {
        match self {
            Self::List => Self::Details,
            Self::Details => Self::Small,
            Self::Small => Self::Medium,
            Self::Medium => Self::Large,
            Self::Large => Self::XLarge,
            Self::XLarge => Self::List,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DirEntryItem {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub mtime_text: String,
    pub type_label: String,
    pub size_text: String,
    pub icon_key: String,
    pub fallback_icon: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    Dir(PathBuf),
    ThisPc,
    Recent,
    Network,
    Trash,
}

impl Location {
    pub fn current_dir(&self) -> Option<&Path> {
        match self {
            Self::Dir(p) => Some(p.as_path()),
            _ => None,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Dir(p) => p
                .file_name()
                .and_then(|s| s.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| p.display().to_string()),
            Self::ThisPc => "My PC".to_string(),
            Self::Recent => "Recent files".to_string(),
            Self::Network => "Network".to_string(),
            Self::Trash => "Recycle Bin".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DriveInfo {
    pub label: String,
    pub letter: Option<String>,
    pub mount_point: PathBuf,
    pub is_network: bool,
    pub is_os: bool,
    pub total_bytes: u64,
    pub avail_bytes: u64,
}

impl DriveInfo {
    pub fn display_name(&self) -> String {
        if let Some(ref l) = self.letter {
            format!("{} ({}:)", self.label, l)
        } else {
            self.label.clone()
        }
    }

    pub fn icon_key(&self) -> &'static str {
        if self.is_network {
            "drive_net"
        } else if self.is_os {
            "drive_os"
        } else {
            "drive"
        }
    }

    pub fn used_frac(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            let used = self.total_bytes.saturating_sub(self.avail_bytes);
            (used as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        }
    }
}

/// Read-only snapshot of Explorer's user settings (`pins`, `letters`, `show_hidden`).
#[derive(Debug, Clone)]
pub struct ExplorerPrefs {
    pub pins: Vec<PathBuf>,
    pub letters: HashMap<String, String>,
    pub show_hidden: bool,
}

impl ExplorerPrefs {
    pub fn load_readonly() -> Self {
        let cfg_path = paths::xdg_base(XdgKind::Config)
            .join("nfua")
            .join("explorer")
            .join("config.json");
        let map = config::read(&cfg_path);

        let mut letters = HashMap::new();
        letters.insert("/".to_string(), "C".to_string());
        if let Some(obj) = map.get("letters").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    if !s.is_empty() {
                        letters.insert(k.clone(), s.to_string());
                    }
                }
            }
        }

        let show_hidden = map
            .get("show_hidden")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let home = paths::home_dir();
        let default_pins = vec![
            home.join("Desktop"),
            home.join("Downloads"),
            home.join("Documents"),
            home.join("Pictures"),
        ];
        let pins = match map.get("pins").and_then(Value::as_array) {
            Some(arr) => {
                let mut out = Vec::new();
                for item in arr {
                    if let Some(s) = item.as_str() {
                        if s != "---" && !s.is_empty() {
                            let p = PathBuf::from(s);
                            if p.is_dir() {
                                out.push(p);
                            }
                        }
                    }
                }
                if out.is_empty() {
                    default_pins
                } else {
                    out
                }
            }
            None => default_pins,
        };

        Self {
            pins,
            letters,
            show_hidden,
        }
    }
}

// ---------------------------------------------------------------------------
// File Type Labels & Formatting (1:1 with Explorer Details view)
// ---------------------------------------------------------------------------

pub fn classify_entry(name: &str, is_dir: bool) -> (String, String, &'static str) {
    if is_dir {
        return ("File folder".to_string(), "folder".to_string(), "folder");
    }
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "txt" => ("Text Document".into(), "file_txt".into(), "text-x-generic"),
        "log" => ("Text Document".into(), "file_log".into(), "text-x-generic"),
        "md" | "markdown" => (
            "Markdown Source File".into(),
            "file_md".into(),
            "text-x-generic",
        ),
        "pdf" => ("PDF Document".into(), "file_pdf".into(), "application-pdf"),
        "csv" | "tsv" => ("CSV File".into(), "file_csv".into(), "text-x-generic"),
        "json" => ("JSON File".into(), "file_json".into(), "text-x-generic"),
        "xml" => ("XML Document".into(), "file_xml".into(), "text-x-generic"),
        "yml" | "yaml" | "toml" => ("YAML File".into(), "file_yaml".into(), "text-x-generic"),
        "ini" => ("Configuration Settings".into(), "file_ini".into(), "text-x-generic"),
        "cfg" | "conf" => ("Configuration File".into(), "file_cfg".into(), "text-x-generic"),
        "py" | "pyw" => ("Python File".into(), "file_py".into(), "text-x-script"),
        "rs" => ("Rust Source File".into(), "file_rs".into(), "text-x-script"),
        "c" => ("C Source File".into(), "file_c".into(), "text-x-csrc"),
        "cpp" | "cc" | "cxx" | "hpp" => ("C++ Source File".into(), "file_cpp".into(), "text-x-c++src"),
        "h" => ("C Header File".into(), "file_h".into(), "text-x-chdr"),
        "js" | "mjs" | "cjs" => ("JavaScript File".into(), "file_js".into(), "text-x-script"),
        "ts" | "tsx" => ("TypeScript File".into(), "file_ts".into(), "text-x-script"),
        "html" | "htm" => ("HTML Document".into(), "file_html".into(), "text-html"),
        "css" | "scss" => ("Cascading Style Sheet".into(), "file_css".into(), "text-css"),
        "sh" | "bash" | "zsh" => ("Shell Script".into(), "file_sh".into(), "text-x-script"),
        "go" => ("Go Source File".into(), "file_go".into(), "text-x-script"),
        "java" => ("Java Source File".into(), "file_java".into(), "text-x-script"),
        "sql" => ("SQL File".into(), "file_sql".into(), "text-x-generic"),
        "png" => ("PNG File".into(), "file_img".into(), "image-x-generic"),
        "jpg" | "jpeg" => ("JPG File".into(), "file_img".into(), "image-x-generic"),
        "gif" => ("GIF File".into(), "file_img".into(), "image-x-generic"),
        "webp" => ("WEBP File".into(), "file_img".into(), "image-x-generic"),
        "svg" => ("SVG Document".into(), "file_img".into(), "image-x-generic"),
        "bmp" => ("Bitmap image".into(), "file_img".into(), "image-x-generic"),
        "mp4" | "mkv" | "webm" | "avi" | "mov" => (
            format!("{} File", ext.to_ascii_uppercase()),
            "file_video".into(),
            "video-x-generic",
        ),
        "mp3" | "flac" | "wav" | "ogg" | "opus" | "m4a" | "aac" | "wma" | "aiff" | "mid" => (
            format!("{} Audio", ext.to_ascii_uppercase()),
            "qa_music".into(),
            "audio-x-generic",
        ),
        "zip" => ("Compressed (zipped) Folder".into(), "file_tar".into(), "package-x-generic"),
        "7z" => ("7Z Archive".into(), "file_7z".into(), "package-x-generic"),
        "rar" => ("RAR Archive".into(), "file_rar".into(), "package-x-generic"),
        "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" => (
            "Archive".into(),
            "file_tar".into(),
            "package-x-generic",
        ),
        "doc" | "docx" | "odt" | "rtf" => ("Document".into(), "file_word".into(), "x-office-document"),
        "xls" | "xlsx" | "ods" => ("Spreadsheet".into(), "file_excel".into(), "x-office-spreadsheet"),
        "ppt" | "pptx" | "odp" => ("Presentation".into(), "file_ppt".into(), "x-office-presentation"),
        "deb" | "rpm" | "appimage" => ("Application".into(), "file_app".into(), "application-x-executable"),
        "ttf" | "otf" | "woff" | "woff2" => ("Font file".into(), "file_font".into(), "font-x-generic"),
        "" => ("File".into(), "file".into(), "text-x-generic"),
        other => (
            format!("{} File", other.to_ascii_uppercase()),
            "file".into(),
            "text-x-generic",
        ),
    }
}

pub fn format_date_us(ts: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    let t = ts as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    format!(
        "{:02}/{:02}/{:04} {:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_year + 1900,
        tm.tm_hour,
        tm.tm_min
    )
}

/// Explorer-style KB rounding up (`1 KB`, `24 KB`, `1,234 KB`), empty string for folders.
pub fn format_size_kb(bytes: u64, is_dir: bool) -> String {
    if is_dir {
        return String::new();
    }
    let kb = if bytes == 0 { 0 } else { bytes.div_ceil(1024) };
    format!("{} KB", format_with_commas(kb))
}

pub fn format_bytes_compact(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let f = bytes as f64;
    if f >= TB {
        format!("{:.2} TB", f / TB)
    } else if f >= GB {
        format!("{:.1} GB", f / GB)
    } else if f >= MB {
        format!("{:.1} MB", f / MB)
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

fn format_with_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(ac), Some(bc)) => {
                if ac.is_ascii_digit() && bc.is_ascii_digit() {
                    let mut an = 0u128;
                    let mut adigits = 0usize;
                    while let Some(c) = ai.peek().copied() {
                        if c.is_ascii_digit() {
                            an = an.saturating_mul(10).saturating_add((c as u8 - b'0') as u128);
                            adigits += 1;
                            ai.next();
                        } else {
                            break;
                        }
                    }
                    let mut bn = 0u128;
                    let mut bdigits = 0usize;
                    while let Some(c) = bi.peek().copied() {
                        if c.is_ascii_digit() {
                            bn = bn.saturating_mul(10).saturating_add((c as u8 - b'0') as u128);
                            bdigits += 1;
                            bi.next();
                        } else {
                            break;
                        }
                    }
                    let ord = an.cmp(&bn).then_with(|| adigits.cmp(&bdigits));
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                } else {
                    let al = ac.to_lowercase().next().unwrap_or(ac);
                    let bl = bc.to_lowercase().next().unwrap_or(bc);
                    ai.next();
                    bi.next();
                    let ord = al.cmp(&bl);
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                }
            }
        }
    }
}

pub fn list_directory(
    dir: &Path,
    show_hidden: bool,
    dirs_only: bool,
    type_filter: Option<&FileFilter>,
    typed_patterns: Option<&[String]>,
    search_query: &str,
    sort_col: SortCol,
    sort_asc: bool,
) -> Vec<DirEntryItem> {
    let q = search_query.trim().to_lowercase();
    let mut items = Vec::with_capacity(64);
    if let Ok(rd) = fs::read_dir(dir) {
        for ent in rd.flatten() {
            let os_name = ent.file_name();
            let Some(name) = os_name.to_str() else {
                continue;
            };
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            let path = ent.path();
            let meta = fs::metadata(&path).or_else(|_| ent.metadata()).ok();
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            if dirs_only && !is_dir {
                continue;
            }
            if !q.is_empty() && !name.to_lowercase().contains(&q) {
                continue;
            }
            if !is_dir {
                if let Some(pats) = typed_patterns {
                    if !pats.is_empty() && !pats.iter().any(|p| glob_match(name, p)) {
                        continue;
                    }
                } else if let Some(flt) = type_filter {
                    if !flt.matches(name) {
                        continue;
                    }
                }
            }
            let (size, mtime) = match meta {
                Some(m) => (if is_dir { 0 } else { m.len() }, m.mtime()),
                None => (0, 0),
            };
            let (type_label, icon_key, fallback_icon) = classify_entry(name, is_dir);
            let mtime_text = format_date_us(mtime);
            let size_text = format_size_kb(size, is_dir);
            items.push(DirEntryItem {
                name: name.to_string(),
                path,
                is_dir,
                size,
                mtime,
                mtime_text,
                type_label,
                size_text,
                icon_key,
                fallback_icon,
            });
        }
    }
    sort_entries(&mut items, sort_col, sort_asc);
    items
}

/// Recursive subfolder search triggered by pressing Enter in the file dialog's search box.
#[allow(clippy::too_many_arguments)]
pub fn search_directory_recursive(
    root: &Path,
    show_hidden: bool,
    dirs_only: bool,
    type_filter: Option<&FileFilter>,
    typed_patterns: Option<&[String]>,
    search_query: &str,
    sort_col: SortCol,
    sort_asc: bool,
) -> Vec<DirEntryItem> {
    let q = search_query.trim().to_lowercase();
    if q.is_empty() {
        return list_directory(
            root,
            show_hidden,
            dirs_only,
            type_filter,
            typed_patterns,
            "",
            sort_col,
            sort_asc,
        );
    }

    const MAX_DEPTH: usize = 8;
    const MAX_RESULTS: usize = 500;
    const MAX_DIRS: usize = 2000;

    let mut items = Vec::with_capacity(64);
    let mut visited: HashSet<(u64, u64)> = HashSet::new();
    if let Ok(m) = fs::symlink_metadata(root) {
        visited.insert((m.dev(), m.ino()));
    }
    let mut queue = std::collections::VecDeque::new();
    queue.push_back((root.to_path_buf(), 0usize));
    let mut dirs_scanned = 0usize;

    while let Some((dir, depth)) = queue.pop_front() {
        if items.len() >= MAX_RESULTS || dirs_scanned >= MAX_DIRS {
            break;
        }
        dirs_scanned += 1;
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            if items.len() >= MAX_RESULTS {
                break;
            }
            let os_name = ent.file_name();
            let Some(name) = os_name.to_str() else {
                continue;
            };
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            let path = ent.path();
            let lmeta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let is_link = lmeta.file_type().is_symlink();
            let meta = if is_link {
                fs::metadata(&path).ok()
            } else {
                Some(lmeta.clone())
            };
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);

            if is_dir && !is_link && depth < MAX_DEPTH {
                if visited.insert((lmeta.dev(), lmeta.ino())) {
                    queue.push_back((path.clone(), depth + 1));
                }
            }

            if dirs_only && !is_dir {
                continue;
            }
            if !name.to_lowercase().contains(&q) {
                continue;
            }
            if !is_dir {
                if let Some(pats) = typed_patterns {
                    if !pats.is_empty() && !pats.iter().any(|p| glob_match(name, p)) {
                        continue;
                    }
                } else if let Some(flt) = type_filter {
                    if !flt.matches(name) {
                        continue;
                    }
                }
            }
            let (size, mtime) = match meta {
                Some(m) => (if is_dir { 0 } else { m.len() }, m.mtime()),
                None => (0, 0),
            };
            let (type_label, icon_key, fallback_icon) = classify_entry(name, is_dir);
            let mtime_text = format_date_us(mtime);
            let size_text = format_size_kb(size, is_dir);
            items.push(DirEntryItem {
                name: name.to_string(),
                path,
                is_dir,
                size,
                mtime,
                mtime_text,
                type_label,
                size_text,
                icon_key,
                fallback_icon,
            });
        }
    }
    sort_entries(&mut items, sort_col, sort_asc);
    items
}

pub fn list_recent_files(
    dirs_only: bool,
    type_filter: Option<&FileFilter>,
    search_query: &str,
) -> Vec<DirEntryItem> {
    if dirs_only {
        return Vec::new();
    }
    let q = search_query.trim().to_lowercase();
    let xbel = paths::xdg_base(XdgKind::Data).join("recently-used.xbel");
    let Ok(txt) = fs::read_to_string(&xbel) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for line in txt.lines() {
        if let Some(idx) = line.find("href=\"file://") {
            let rest = &line[idx + 6..];
            if let Some(end) = rest.find('"') {
                let uri = &rest[..end];
                if let Some(p) = crate::fdcore::path_from_uri(uri) {
                    if p.is_file() && seen.insert(p.clone()) {
                        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                            continue;
                        };
                        if !q.is_empty() && !name.to_lowercase().contains(&q) {
                            continue;
                        }
                        if let Some(flt) = type_filter {
                            if !flt.matches(name) {
                                continue;
                            }
                        }
                        let meta = fs::metadata(&p).ok();
                        let (size, mtime) = meta
                            .as_ref()
                            .map(|m| (m.len(), m.mtime()))
                            .unwrap_or((0, 0));
                        let (type_label, icon_key, fallback_icon) = classify_entry(name, false);
                        out.push(DirEntryItem {
                            name: name.to_string(),
                            path: p,
                            is_dir: false,
                            size,
                            mtime,
                            mtime_text: format_date_us(mtime),
                            type_label,
                            size_text: format_size_kb(size, false),
                            icon_key,
                            fallback_icon,
                        });
                    }
                }
            }
        }
    }
    out.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    out.truncate(80);
    out
}

pub fn list_trash_entries(search_query: &str) -> Vec<DirEntryItem> {
    let files_dir = paths::xdg_base(XdgKind::Data).join("Trash").join("files");
    if !files_dir.is_dir() {
        return Vec::new();
    }
    list_directory(
        &files_dir,
        true,
        false,
        None,
        None,
        search_query,
        SortCol::Name,
        true,
    )
}

pub fn sort_entries(items: &mut [DirEntryItem], col: SortCol, asc: bool) {
    items.sort_by(|a, b| {
        // Folders always come before files
        b.is_dir.cmp(&a.is_dir).then_with(|| {
            let ord = match col {
                SortCol::Name => natural_cmp(&a.name, &b.name),
                SortCol::Date => a
                    .mtime
                    .cmp(&b.mtime)
                    .then_with(|| natural_cmp(&a.name, &b.name)),
                SortCol::Type => a
                    .type_label
                    .to_lowercase()
                    .cmp(&b.type_label.to_lowercase())
                    .then_with(|| natural_cmp(&a.name, &b.name)),
                SortCol::Size => a
                    .size
                    .cmp(&b.size)
                    .then_with(|| natural_cmp(&a.name, &b.name)),
            };
            if asc {
                ord
            } else {
                ord.reverse()
            }
        })
    });
}

// ---------------------------------------------------------------------------
// Drives & Breadcrumbs
// ---------------------------------------------------------------------------

/// Fast mount enumeration from `/proc/mounts` without blocking `statvfs` calls on network mounts.
/// Call [`populate_drive_stats`] lazily only when the user actually navigates to `This PC`.
pub fn list_drives(prefs: &ExplorerPrefs) -> Vec<DriveInfo> {
    let mut local = Vec::new();
    let mut network = Vec::new();
    let Ok(txt) = fs::read_to_string("/proc/mounts") else {
        return local;
    };
    let mut seen = HashSet::new();
    for line in txt.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        let dev = parts[0];
        let mp = parts[1].replace("\\040", " ");
        let fstype = parts[2];
        let is_net = matches!(fstype, "cifs" | "smb3" | "nfs" | "nfs4" | "sshfs");
        let keep = mp == "/"
            || mp.starts_with("/run/media/")
            || mp.starts_with("/media/")
            || mp.starts_with("/mnt/")
            || is_net;
        if !keep
            || matches!(
                fstype,
                "proc"
                    | "sysfs"
                    | "tmpfs"
                    | "devtmpfs"
                    | "autofs"
                    | "squashfs"
                    | "overlay"
                    | "fuse.portal"
            )
        {
            continue;
        }
        if !seen.insert(mp.clone()) {
            continue;
        }

        let raw_name = if mp == "/" {
            "Local Disk".to_string()
        } else {
            Path::new(&mp)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&mp)
                .to_string()
        };

        let letter = prefs
            .letters
            .get(&mp)
            .or_else(|| prefs.letters.get(&raw_name))
            .or_else(|| prefs.letters.get(dev))
            .cloned();

        let drive = DriveInfo {
            label: raw_name,
            letter,
            mount_point: PathBuf::from(&mp),
            is_network: is_net,
            is_os: mp == "/",
            total_bytes: 0,
            avail_bytes: 0,
        };
        if is_net {
            network.push(drive);
        } else {
            local.push(drive);
        }
    }
    // Sort: C: / root first, then by letter or name
    local.sort_by(|a, b| {
        b.is_os
            .cmp(&a.is_os)
            .then_with(|| a.letter.cmp(&b.letter))
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });
    network.sort_by(|a, b| {
        a.letter
            .cmp(&b.letter)
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });
    local.extend(network);
    local
}

/// Lazily query `statvfs` capacity telemetry when entering `This PC` view.
pub fn populate_drive_stats(drives: &mut [DriveInfo]) {
    for d in drives.iter_mut() {
        if d.total_bytes > 0 {
            continue;
        }
        let Ok(cpath) = CString::new(d.mount_point.as_os_str().as_bytes()) else {
            continue;
        };
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } == 0 && st.f_blocks > 0 {
            let fr = st.f_frsize as u64;
            d.total_bytes = (st.f_blocks as u64).saturating_mul(fr);
            d.avail_bytes = (st.f_bavail as u64).saturating_mul(fr);
        }
    }
}

/// Build classic Explorer breadcrumb chain: `[(label, Location)]`.
pub fn build_breadcrumbs(loc: &Location, drives: &[DriveInfo]) -> Vec<(String, Location)> {
    match loc {
        Location::ThisPc => vec![("My PC".to_string(), Location::ThisPc)],
        Location::Recent => vec![("Recent files".to_string(), Location::Recent)],
        Location::Network => vec![("Network".to_string(), Location::Network)],
        Location::Trash => vec![("Recycle Bin".to_string(), Location::Trash)],
        Location::Dir(dir) => {
            let norm = normalize_path(dir);
            // Find deepest matching drive mount point
            let best_drive = drives
                .iter()
                .filter(|d| norm.starts_with(&d.mount_point))
                .max_by_key(|d| d.mount_point.as_os_str().len());
            let mut crumbs = vec![("My PC".to_string(), Location::ThisPc)];
            if let Some(drv) = best_drive {
                crumbs.push((drv.display_name(), Location::Dir(drv.mount_point.clone())));
                if let Ok(rel) = norm.strip_prefix(&drv.mount_point) {
                    let mut acc = drv.mount_point.clone();
                    for comp in rel.components() {
                        // Join the raw name: a lossy label must not become the crumb's path.
                        acc = acc.join(comp.as_os_str());
                        let s = comp.as_os_str().to_string_lossy().into_owned();
                        crumbs.push((s, Location::Dir(acc.clone())));
                    }
                }
            } else {
                crumbs.push(("/".to_string(), Location::Dir(PathBuf::from("/"))));
                let mut acc = PathBuf::from("/");
                for comp in norm.components() {
                    if let std::path::Component::Normal(os) = comp {
                        let s = os.to_string_lossy().into_owned();
                        acc = acc.join(os);
                        crumbs.push((s, Location::Dir(acc.clone())));
                    }
                }
            }
            crumbs
        }
    }
}

pub fn qa_icon_key(path: &Path) -> &'static str {
    let home = paths::home_dir();
    if path == home.join("Desktop") {
        "qa_desktop"
    } else if path == home.join("Downloads") {
        "qa_downloads"
    } else if path == home.join("Documents") {
        "qa_documents"
    } else if path == home.join("Pictures") {
        "qa_pictures"
    } else if path == home.join("Music") {
        "qa_music"
    } else if path == home.join("Videos") {
        "qa_videos"
    } else {
        "folder"
    }
}

pub fn qa_fallback_icon(path: &Path) -> &'static str {
    let home = paths::home_dir();
    if path == home.join("Desktop") {
        "user-desktop"
    } else if path == home.join("Downloads") {
        "folder-download"
    } else if path == home.join("Documents") {
        "folder-documents"
    } else if path == home.join("Pictures") {
        "folder-pictures"
    } else if path == home.join("Music") {
        "folder-music"
    } else if path == home.join("Videos") {
        "folder-videos"
    } else {
        "folder"
    }
}

// ---------------------------------------------------------------------------
// Icon Asset Resolver (Explorer PNG pack + IconLoader XDG fallback)
// ---------------------------------------------------------------------------

pub struct AssetIcons {
    pub loader: IconLoader,
    icon_dirs: Vec<PathBuf>,
    thumbs: HashMap<(PathBuf, u32), Option<IconPixmap>>,
    thumb_pending: HashSet<(PathBuf, u32)>,
    thumb_tx: mpsc::Sender<(PathBuf, u32)>,
    /// Notified after every decoded thumbnail so the dialog loop can block in poll().
    thumb_wake: crate::wake::Wake,
    thumb_rx: mpsc::Receiver<((PathBuf, u32), Option<IconPixmap>)>,
}

impl AssetIcons {
    pub fn new() -> Self {
        let mut icon_dirs = Vec::new();
        if let Ok(v) = env::var("NFUA_FILEDIALOG_ICONS") {
            if !v.is_empty() {
                icon_dirs.push(PathBuf::from(v));
            }
        }
        if let Ok(v) = env::var("NFUA_FILEDIALOG_EXPLORER") {
            if !v.is_empty() {
                icon_dirs.push(PathBuf::from(v).join("icons"));
            }
        }
        let data_home = paths::xdg_base(XdgKind::Data);
        icon_dirs.push(data_home.join("nfua").join("explorer").join("icons"));
        icon_dirs.push(PathBuf::from("/usr/local/share/nfua/explorer/icons"));
        icon_dirs.push(PathBuf::from("/usr/share/nfua/explorer/icons"));

        // Discover sibling nfua-explorer/icons relative to the running binary's workspace parent
        if let Ok(exe) = env::current_exe() {
            let mut cur = exe.parent();
            for _ in 0..5 {
                if let Some(dir) = cur {
                    let sib = dir.join("nfua-explorer").join("icons");
                    if sib.is_dir() && !icon_dirs.contains(&sib) {
                        icon_dirs.push(sib);
                        break;
                    }
                    cur = dir.parent();
                } else {
                    break;
                }
            }
        }
        icon_dirs.retain(|d| d.is_dir());

        let (req_tx, req_rx) = mpsc::channel::<(PathBuf, u32)>();
        let (res_tx, res_rx) = mpsc::channel::<((PathBuf, u32), Option<IconPixmap>)>();
        let thumb_wake = crate::wake::Wake::new();
        let thread_wake = thumb_wake.clone();
        let _ = thread::Builder::new()
            .name("fd-thumbs".into())
            .spawn(move || {
                while let Ok((path, max_px)) = req_rx.recv() {
                    let pix = decode_image_thumb(&path, max_px);
                    if res_tx.send(((path, max_px), pix)).is_err() {
                        break;
                    }
                    thread_wake.notify();
                }
            });

        Self {
            loader: IconLoader::new(),
            icon_dirs,
            thumbs: HashMap::new(),
            thumb_pending: HashSet::new(),
            thumb_tx: req_tx,
            thumb_wake,
            thumb_rx: res_rx,
        }
    }

    pub fn is_thumb_ext(path: &Path) -> bool {
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return false;
        };
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "ico"
        )
    }

    /// Readable when a thumbnail finished decoding.
    pub fn thumb_wake(&self) -> &crate::wake::Wake {
        &self.thumb_wake
    }

    pub fn poll_thumbs(&mut self) -> bool {
        self.thumb_wake.drain();
        let mut got = false;
        while let Ok((key, pix)) = self.thumb_rx.try_recv() {
            self.thumb_pending.remove(&key);
            if self.thumbs.len() >= 320 {
                self.thumbs.clear();
            }
            self.thumbs.insert(key, pix);
            got = true;
        }
        got
    }

    pub fn get_thumbnail(&mut self, path: &Path, max_px: u32) -> Option<&IconPixmap> {
        let sz = max_px.clamp(32, 256);
        let key = (path.to_path_buf(), sz);
        if self.thumbs.contains_key(&key) {
            return self.thumbs.get(&key).and_then(|o| o.as_ref());
        }
        if !self.thumb_pending.contains(&key) {
            let ok_size = fs::metadata(path)
                .map(|m| m.is_file() && m.len() > 0 && m.len() <= 32 * 1024 * 1024)
                .unwrap_or(false);
            if ok_size {
                self.thumb_pending.insert(key.clone());
                let _ = self.thumb_tx.send(key);
            } else {
                self.thumbs.insert(key, None);
            }
        }
        None
    }

    pub fn load(&mut self, asset_key: &str, fallback_xdg: &str, size_px: u32) -> Option<&IconPixmap> {
        let sz = size_px.clamp(16, 256);
        if let Some(path) = self.find_asset_png(asset_key, sz) {
            let p_str = path.to_string_lossy().into_owned();
            if self.loader.load(&p_str, sz).is_some() {
                return self.loader.load(&p_str, sz);
            }
        }
        self.loader.load(fallback_xdg, sz)
    }

    fn find_asset_png(&self, key: &str, target_px: u32) -> Option<PathBuf> {
        const SIZES: &[u32] = &[16, 20, 24, 32, 40, 48, 64, 96, 128, 192, 256];
        let best_sz = SIZES
            .iter()
            .copied()
            .find(|&s| s >= target_px)
            .unwrap_or(256);
        let alt_sz = if best_sz == 32 { 48 } else { 32 };

        for root in &self.icon_dirs {
            if key == "folder" {
                let classic = root.join("folders").join("classic");
                for name in ["folder_full", "folder"] {
                    for s in [best_sz, alt_sz, 32, 48, 64] {
                        let p = classic.join(format!("{name}_{s}.png"));
                        if p.is_file() {
                            return Some(p);
                        }
                    }
                }
            }
            for s in [best_sz, alt_sz, 32, 48, 24, 16] {
                let p = root.join(format!("{key}_{s}.png"));
                if p.is_file() {
                    return Some(p);
                }
            }
        }
        None
    }
}

fn decode_image_thumb(path: &Path, max_px: u32) -> Option<IconPixmap> {
    let img = image::open(path).ok()?;
    let thumb = img.thumbnail(max_px, max_px).to_rgba8();
    let (w, h) = thumb.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    Some(IconPixmap {
        w,
        h,
        rgba: thumb.into_raw(),
    })
}

/// Create a uniquely named new folder (`New folder`, `New folder (2)`, ...) in `dir`.
pub fn create_new_folder(dir: &Path) -> std::io::Result<PathBuf> {
    let mut cand = dir.join("New folder");
    let mut n = 2usize;
    while cand.symlink_metadata().is_ok() {
        cand = dir.join(format!("New folder ({n})"));
        n += 1;
    }
    fs::create_dir(&cand)?;
    Ok(cand)
}

/// Move a file or directory to `$XDG_DATA_HOME/Trash/{files,info}` (safe delete).
pub fn move_to_trash(src: &Path) -> std::io::Result<PathBuf> {
    let trash_root = paths::xdg_base(XdgKind::Data).join("Trash");
    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    fs::create_dir_all(&files_dir)?;
    fs::create_dir_all(&info_dir)?;

    let base = src
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("item");
    let mut dest_name = base.to_string();
    let mut n = 2usize;
    while files_dir.join(&dest_name).symlink_metadata().is_ok() {
        dest_name = format!("{base}.{n}");
        n += 1;
    }
    let dest = files_dir.join(&dest_name);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&now, &mut tm);
    }
    let stamp = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    let encoded_src = percent_encode_path(src);
    let info_txt = format!("[Trash Info]\nPath={encoded_src}\nDeletionDate={stamp}\n");
    fs::write(info_dir.join(format!("{dest_name}.trashinfo")), info_txt)?;
    if fs::rename(src, &dest).is_err() {
        if src.is_dir() {
            copy_recursive(src, &dest)?;
            fs::remove_dir_all(src)?;
        } else {
            fs::copy(src, &dest)?;
            fs::remove_file(src)?;
        }
    }
    Ok(dest)
}

pub fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        fs::create_dir_all(dst)?;
        for ent in fs::read_dir(src)? {
            let ent = ent?;
            copy_recursive(&ent.path(), &dst.join(ent.file_name()))?;
        }
    } else {
        fs::copy(src, dst)?;
    }
    Ok(())
}

fn percent_encode_path(path: &Path) -> String {
    let mut out = String::new();
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn breadcrumbs_keep_raw_non_utf8_names_in_their_paths() {
        // A folder named with invalid UTF-8 shows a lossy label, but clicking the crumb must
        // navigate to the real folder, not to a path containing U+FFFD.
        let raw = OsStr::from_bytes(b"bad\xffname");
        let dir = PathBuf::from("/srv").join(raw).join("inner");
        let drives = vec![DriveInfo {
            label: "Data".into(),
            letter: None,
            mount_point: PathBuf::from("/srv"),
            is_network: false,
            is_os: false,
            total_bytes: 0,
            avail_bytes: 0,
        }];
        let crumbs = build_breadcrumbs(&Location::Dir(dir.clone()), &drives);
        let labels: Vec<&str> = crumbs.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, ["My PC", "Data", "bad\u{fffd}name", "inner"]);
        assert_eq!(crumbs[2].1, Location::Dir(PathBuf::from("/srv").join(raw)));
        assert_eq!(crumbs[3].1, Location::Dir(dir.clone()));
        // Same without a matching drive (falls back to "/")
        let crumbs = build_breadcrumbs(&Location::Dir(dir.clone()), &[]);
        assert_eq!(crumbs.last().map(|c| &c.1), Some(&Location::Dir(dir)));
        assert!(!crumbs.is_empty());
    }

    #[test]
    fn size_formatting_and_natural_sort_survive_extremes() {
        assert_eq!(format_with_commas(0), "0");
        assert_eq!(format_with_commas(1_234_567), "1,234,567");
        assert_eq!(format_with_commas(u64::MAX), "18,446,744,073,709,551,615");
        assert_eq!(format_size_kb(0, false), "0 KB");
        assert_eq!(format_size_kb(1, false), "1 KB");
        assert!(!format_size_kb(u64::MAX, false).is_empty());
        assert_eq!(format_size_kb(5, true), "");
        assert!(format_bytes_compact(u64::MAX).ends_with(" TB"));
        use std::cmp::Ordering::*;
        assert_eq!(natural_cmp("file2", "file10"), Less);
        assert_eq!(natural_cmp("", ""), Equal);
        assert_eq!(natural_cmp("", "a"), Less);
        // 60-digit runs saturate instead of overflowing
        let big = "9".repeat(60);
        assert_eq!(natural_cmp(&big, &big), Equal);
        assert_eq!(natural_cmp(&format!("{big}0"), &big), Greater);
        assert_eq!(natural_cmp("Ünïcode", "ünïcode"), Equal);
    }
}
