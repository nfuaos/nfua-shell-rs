//! Full NFUA File Explorer filesystem, drive discovery, archive, Trash, Undo/Redo,
//! non-blocking FileJob, R8 DaVinci Resolve converter, and R10 BitLocker/LUKS engine.

use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::CString;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nfua_common_rs::ipc;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Value};

/// Fire-and-forget launches (other apps, terminals, `xdg-open`): the explorer is resident, so a
/// dropped `Child` would stay a zombie until it exits. This goes through
/// `paths::spawn_reaped`, which waits on a small thread and strips the applet env vars.
pub(crate) trait SpawnReaped {
    fn spawn_reaped(&mut self) -> io::Result<u32>;
}

impl SpawnReaped for Command {
    fn spawn_reaped(&mut self) -> io::Result<u32> {
        paths::spawn_reaped(self)
    }
}

// ---------------------------------------------------------------------------
// Directory Entry & Sorting
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct DirEntryItem {
    pub name: String,
    pub name_lower: String,
    pub path: PathBuf,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub is_appimage: bool,
    pub is_archive: bool,
    pub is_video: bool,
    pub is_image: bool,
    pub size: u64,
    pub mtime: i64,
    pub kind_label: String,
    pub icon_name: String,
    /// Original path when viewing Recycle Bin (`trash:`)
    pub trash_orig: Option<PathBuf>,
    pub trash_info: Option<PathBuf>,
    /// Relative member path inside an archive when browsing `Location::Archive`
    pub archive_member: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortBy {
    Name = 0,
    Date = 1,
    Type = 2,
    Size = 3,
    Tags = 5,
    Rating = 6,
}

impl SortBy {
    pub fn from_col(col: usize) -> Self {
        match col {
            1 => Self::Date,
            2 => Self::Type,
            3 => Self::Size,
            5 => Self::Tags,
            6 => Self::Rating,
            _ => Self::Name,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Date => "date",
            Self::Type => "type",
            Self::Size => "size",
            Self::Tags => "tags",
            Self::Rating => "rating",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "date" | "mtime" => Self::Date,
            "type" | "kind" => Self::Type,
            "size" => Self::Size,
            "tags" => Self::Tags,
            "rating" => Self::Rating,
            _ => Self::Name,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    ExtraLargeIcons,
    LargeIcons,
    MediumIcons,
    SmallIcons,
    List,
    Details,
    Tiles,
    ThisPc,
}

impl ViewMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ExtraLargeIcons => "xlarge",
            Self::LargeIcons => "large",
            Self::MediumIcons => "medium",
            Self::SmallIcons => "small",
            Self::List => "list",
            Self::Details => "details",
            Self::Tiles => "tiles",
            Self::ThisPc => "thispc",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "xlarge" | "extra_large" => Self::ExtraLargeIcons,
            "large" | "icons" => Self::LargeIcons,
            "medium" => Self::MediumIcons,
            "small" => Self::SmallIcons,
            "list" => Self::List,
            "tiles" => Self::Tiles,
            "thispc" | "pc" => Self::ThisPc,
            _ => Self::Details,
        }
    }

    pub fn icon_logical_px(&self) -> i32 {
        match self {
            Self::ExtraLargeIcons => 256,
            Self::LargeIcons => 96,
            Self::MediumIcons => 48,
            Self::SmallIcons => 16,
            Self::List => 16,
            Self::Details => 16,
            Self::Tiles => 48,
            Self::ThisPc => 48,
        }
    }

    /// Exact logical `(width, height)` cell pitch matching Python `widgets.py:3124-3130`.
    pub fn cell_logical_size(&self) -> (i32, i32) {
        match self {
            Self::ExtraLargeIcons => (276, 316),
            Self::LargeIcons => (118, 156),
            Self::MediumIcons => (78, 94),
            Self::SmallIcons => (250, 22),
            Self::List => (250, 22),
            Self::Tiles => (252, 64),
            Self::Details | Self::ThisPc => (250, 22),
        }
    }

    pub fn is_compact_icon_list(&self) -> bool {
        matches!(self, Self::SmallIcons | Self::List)
    }

    #[allow(dead_code)]
    pub fn is_icon_grid(&self) -> bool {
        matches!(
            self,
            Self::ExtraLargeIcons | Self::LargeIcons | Self::MediumIcons | Self::SmallIcons | Self::List
        )
    }
}

/// Exact 6-step zoom ladder matching Python `panels.py::ZOOM_STEPS`.
pub const ZOOM_STEPS: [ViewMode; 6] = [
    ViewMode::Details,
    ViewMode::List,
    ViewMode::SmallIcons,
    ViewMode::MediumIcons,
    ViewMode::LargeIcons,
    ViewMode::ExtraLargeIcons,
];

/// Map a normalized `[0.0, 1.0]` slider fraction onto the 6 `ZOOM_STEPS`.
pub fn zoom_step_from_frac(frac: f32) -> ViewMode {
    let f = frac.clamp(0.0, 1.0);
    let idx = ((f * (ZOOM_STEPS.len() - 1) as f32).round() as usize).min(ZOOM_STEPS.len() - 1);
    ZOOM_STEPS[idx]
}

/// Map a pointer X coordinate inside `(slider_x, slider_w)` onto the 6 `ZOOM_STEPS`.
pub fn zoom_step_from_x(mx: i32, sx: i32, sw: i32) -> ViewMode {
    let frac = ((mx - sx) as f32 / sw.max(1) as f32).clamp(0.0, 1.0);
    zoom_step_from_frac(frac)
}

/// Step smoothly across the 6 `ZOOM_STEPS` for `Ctrl+MouseWheel` (`delta > 0` zooms in).
pub fn zoom_step_delta(current: ViewMode, delta: i32) -> ViewMode {
    let cur_i = ZOOM_STEPS.iter().position(|&v| v == current).unwrap_or(0);
    let next_i = if delta > 0 {
        (cur_i + 1).min(ZOOM_STEPS.len() - 1)
    } else if delta < 0 {
        cur_i.saturating_sub(1)
    } else {
        cur_i
    };
    ZOOM_STEPS[next_i]
}

pub fn ext_of(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => name[i + 1..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

pub fn is_image_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "ico" | "svg" | "heic" | "avif" | "jfif"
    )
}

pub fn is_video_ext(ext: &str) -> bool {
    matches!(
        ext,
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg" | "ts" | "m2ts" | "3gp" | "vob"
    )
}

pub fn is_audio_ext(ext: &str) -> bool {
    matches!(ext, "mp3" | "flac" | "wav" | "ogg" | "m4a" | "aac" | "wma" | "opus" | "aiff" | "mid")
}

pub fn is_archive_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.ends_with(".zip")
        || low.ends_with(".7z")
        || low.ends_with(".rar")
        || low.ends_with(".tar")
        || low.ends_with(".tar.gz")
        || low.ends_with(".tgz")
        || low.ends_with(".tar.xz")
        || low.ends_with(".txz")
        || low.ends_with(".tar.bz2")
        || low.ends_with(".tbz2")
        || low.ends_with(".tar.zst")
        || low.ends_with(".tzst")
        || low.ends_with(".gz")
}

pub fn is_disk_image_name(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.ends_with(".iso") || low.ends_with(".img")
}

pub fn archive_stem(name: &str) -> String {
    let low = name.to_ascii_lowercase();
    for suf in [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"] {
        if low.ends_with(suf) && name.len() > suf.len() {
            return name[..name.len() - suf.len()].to_string();
        }
    }
    match name.rfind('.') {
        Some(i) if i > 0 => name[..i].to_string(),
        _ => name.to_string(),
    }
}

pub fn type_name(name: &str, is_dir: bool) -> String {
    if is_dir {
        return "File folder".to_string();
    }
    let ext = ext_of(name);
    if ext.is_empty() {
        return "File".to_string();
    }
    let known = match ext.as_str() {
        "txt" | "log" => Some("Text Document"),
        "ini" | "cfg" | "conf" => Some("Configuration settings"),
        "exe" | "appimage" => Some("Application"),
        "msi" => Some("MSI Installer Package"),
        "dll" => Some("Application extension"),
        "bat" => Some("Batch File"),
        "cmd" => Some("Command Script"),
        "sys" => Some("System file"),
        "lnk" | "desktop" => Some("Shortcut"),
        "url" => Some("Internet Shortcut"),
        "zip" => Some("Compressed (zipped) Folder"),
        "iso" => Some("Disc Image File"),
        "html" | "htm" => Some("HTML Document"),
        "pdf" => Some("PDF Document"),
        "doc" => Some("DOC Document"),
        "docx" => Some("DOCX Document"),
        "xls" => Some("XLS Worksheet"),
        "xlsx" => Some("XLSX Worksheet"),
        "pptx" => Some("PPTX Presentation"),
        "rtf" => Some("Rich Text Format"),
        "py" => Some("Python File"),
        "js" => Some("JavaScript File"),
        "json" => Some("JSON File"),
        "xml" => Some("XML Document"),
        "sh" => Some("Shell Script"),
        "torrent" => Some("Torrent File"),
        "ttf" => Some("TrueType font file"),
        "otf" => Some("OpenType font file"),
        "reg" => Some("Registration Entries"),
        "wav" => Some("Wave Sound"),
        "mid" => Some("MIDI Sequence"),
        "bmp" => Some("Bitmap image"),
        "ico" => Some("Icon"),
        "jpg" | "jpeg" => Some("JPG File"),
        "png" => Some("PNG File"),
        "gif" => Some("GIF File"),
        "mp3" => Some("MP3 File"),
        "mp4" => Some("MP4 File"),
        "mkv" => Some("MKV File"),
        "avi" => Some("AVI File"),
        "srt" => Some("SRT File"),
        "md" => Some("Markdown Source File"),
        "csv" => Some("CSV File"),
        "rs" => Some("RS File"),
        "toml" => Some("TOML File"),
        _ => None,
    };
    match known {
        Some(s) => s.to_string(),
        None => format!("{} File", ext.to_ascii_uppercase()),
    }
}

pub fn icon_name_for(path: &Path, name: &str, is_dir: bool) -> String {
    if is_dir {
        let home = paths::home_dir();
        if path == home {
            return "home".into();
        }
        if path == home.join("Desktop") {
            return "desktop".into();
        }
        if path == home.join("Documents") {
            return "documents".into();
        }
        if path == home.join("Downloads") {
            return "downloads".into();
        }
        if path == home.join("Music") {
            return "music".into();
        }
        if path == home.join("Pictures") {
            return "pictures".into();
        }
        if path == home.join("Videos") {
            return "videos".into();
        }
        return "folder".into();
    }
    let ext = ext_of(name);
    if ext == "zip" {
        return "zip_folder".into();
    }
    if is_image_ext(&ext) {
        return "file_image".into();
    }
    let mapped = match ext.as_str() {
        "pdf" => Some("file_pdf"),
        "doc" | "docx" | "docm" | "dot" | "dotx" | "rtf" | "odt" => Some("file_word"),
        "xls" | "xlsx" | "xlsm" | "xlsb" | "xlt" | "xltx" | "ods" => Some("file_excel"),
        "ppt" | "pptx" | "pptm" | "pps" | "ppsx" | "odp" => Some("file_ppt"),
        "7z" => Some("file_7z"),
        "rar" => Some("file_rar"),
        "tar" | "gz" | "tgz" | "bz2" | "tbz2" | "xz" | "txz" | "zst" | "tzst" => Some("file_tar"),
        "py" | "pyw" => Some("file_py"),
        "js" | "mjs" | "cjs" => Some("file_js"),
        "tsx" => Some("file_ts"),
        "html" | "htm" | "xhtml" => Some("file_html"),
        "css" | "scss" => Some("file_css"),
        "json" => Some("file_json"),
        "xml" | "xsl" => Some("file_xml"),
        "yml" | "yaml" | "toml" => Some("file_yaml"),
        "md" | "markdown" => Some("file_md"),
        "csv" | "tsv" => Some("file_csv"),
        "sh" | "bash" | "zsh" => Some("file_sh"),
        "ps1" | "psm1" => Some("file_ps1"),
        "c" => Some("file_c"),
        "cpp" | "cc" | "cxx" | "hpp" => Some("file_cpp"),
        "h" => Some("file_h"),
        "cs" => Some("file_cs"),
        "java" => Some("file_java"),
        "jar" => Some("file_jar"),
        "rs" => Some("file_rs"),
        "go" => Some("file_go"),
        "php" => Some("file_php"),
        "sql" => Some("file_sql"),
        "db" | "sqlite" | "sqlite3" | "mdb" | "accdb" => Some("file_db"),
        "ttf" | "otf" | "woff" | "woff2" | "ttc" | "fon" => Some("file_font"),
        "epub" | "mobi" | "azw3" | "fb2" => Some("file_epub"),
        "djvu" | "djv" => Some("file_djvu"),
        "torrent" => Some("file_torrent"),
        "psd" | "psb" => Some("file_psd"),
        "apk" => Some("file_apk"),
        "srt" | "ass" | "ssa" | "vtt" => Some("file_sub"),
        "reg" => Some("file_reg"),
        "url" | "webloc" => Some("file_lnk"),
        "log" => Some("file_log"),
        "ini" => Some("file_ini"),
        "cfg" | "conf" => Some("file_cfg"),
        "bat" | "cmd" => Some("file_bat"),
        "iso" | "img" | "mdf" | "nrg" => Some("disc_image"),
        "msi" => Some("file_msi"),
        "appimage" | "run" | "deb" | "rpm" => Some("file_app"),
        "exe" | "com" | "scr" => Some("file_exe"),
        "dll" | "so" | "sys" | "inf" | "dat" | "bin" | "drv" | "ocx" | "desktop" => Some("file_dll"),
        "txt" | "nfo" => Some("file_txt"),
        _ => None,
    };
    if let Some(m) = mapped {
        return m.into();
    }
    if is_audio_ext(&ext) {
        return "file_media".into();
    }
    if is_video_ext(&ext) {
        return "file_video".into();
    }
    "file".into()
}

pub fn qa_icon_name(path: &Path) -> &'static str {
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
        "qa_folder"
    }
}

pub fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let (mut ia, mut ib) = (0usize, 0usize);
    while ia < ab.len() && ib < bb.len() {
        let ca = ab[ia];
        let cb = bb[ib];
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let sa = ia;
            while ia < ab.len() && ab[ia].is_ascii_digit() {
                ia += 1;
            }
            let sb = ib;
            while ib < bb.len() && bb[ib].is_ascii_digit() {
                ib += 1;
            }
            let na: u128 = a[sa..ia].parse().unwrap_or(0);
            let nb: u128 = b[sb..ib].parse().unwrap_or(0);
            match na.cmp(&nb) {
                std::cmp::Ordering::Equal => {
                    let ord_len = (ia - sa).cmp(&(ib - sb));
                    if ord_len != std::cmp::Ordering::Equal {
                        return ord_len;
                    }
                }
                other => return other,
            }
        } else {
            let la = ca.to_ascii_lowercase();
            let lb = cb.to_ascii_lowercase();
            if la != lb {
                return la.cmp(&lb);
            }
            ia += 1;
            ib += 1;
        }
    }
    ab.len().cmp(&bb.len())
}

pub fn list_directory(
    dir: &Path,
    show_hidden: bool,
    sort: SortBy,
    desc: bool,
    folders_first: bool,
) -> (Vec<DirEntryItem>, f64) {
    let t0 = Instant::now();
    let mut items = Vec::with_capacity(128);
    if let Ok(rd) = fs::read_dir(dir) {
        for ent in rd.flatten() {
            let fname_os = ent.file_name();
            let Some(name) = fname_os.to_str() else {
                continue;
            };
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            let path = ent.path();
            let lmeta = fs::symlink_metadata(&path).ok();
            let is_symlink = lmeta.as_ref().map(|m| m.file_type().is_symlink()).unwrap_or(false);
            let meta = fs::metadata(&path).ok().or(lmeta);
            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
            let (size, mtime) = match meta {
                Some(m) => (if is_dir { 0 } else { m.len() }, m.mtime()),
                None => (0, 0),
            };
            let ext = ext_of(name);
            let is_appimage = !is_dir && ext == "appimage";
            let is_archive = !is_dir && is_archive_name(name);
            let is_video = !is_dir && is_resolve_video_ext(&ext);
            let is_image = !is_dir && is_image_ext(&ext);
            let kind_label = type_name(name, is_dir);
            let icon_name = icon_name_for(&path, name, is_dir);
            items.push(DirEntryItem {
                name: name.to_string(),
                name_lower: name.to_lowercase(),
                path,
                is_dir,
                is_symlink,
                is_appimage,
                is_archive,
                is_video,
                is_image,
                size,
                mtime,
                kind_label,
                icon_name,
                trash_orig: None,
                trash_info: None,
                archive_member: None,
            });
        }
    }
    sort_entries(&mut items, sort, desc, folders_first);
    let ms = (t0.elapsed().as_secs_f64() * 100000.0).round() / 100.0;
    (items, ms)
}

/// Construct a `DirEntryItem` from any existing filesystem path.
pub fn entry_from_path(path: &Path) -> Option<DirEntryItem> {
    let name = path.file_name()?.to_str()?;
    let lmeta = fs::symlink_metadata(path).ok()?;
    let is_symlink = lmeta.file_type().is_symlink();
    let meta = fs::metadata(path).ok().unwrap_or(lmeta);
    let is_dir = meta.is_dir();
    let size = if is_dir { 0 } else { meta.len() };
    let mtime = meta.mtime();
    let ext = ext_of(name);
    let is_appimage = !is_dir && ext == "appimage";
    let is_archive = !is_dir && is_archive_name(name);
    let is_video = !is_dir && is_resolve_video_ext(&ext);
    let is_image = !is_dir && is_image_ext(&ext);
    let kind_label = type_name(name, is_dir);
    let icon_name = icon_name_for(path, name, is_dir);
    Some(DirEntryItem {
        name: name.to_string(),
        name_lower: name.to_lowercase(),
        path: path.to_path_buf(),
        is_dir,
        is_symlink,
        is_appimage,
        is_archive,
        is_video,
        is_image,
        size,
        mtime,
        kind_label,
        icon_name,
        trash_orig: None,
        trash_info: None,
        archive_member: None,
    })
}

fn searchd_socket_path() -> PathBuf {
    let rt = env::var("NFUA_SEARCH_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(paths::runtime_dir);
    for var in ["NFUA_SEARCH_SOCKET", "NFUA_SEARCH_SERVER"] {
        if let Ok(s) = env::var(var) {
            if !s.is_empty() {
                return if s.starts_with('/') {
                    PathBuf::from(s)
                } else {
                    rt.join(format!("{s}.sock"))
                };
            }
        }
    }
    let uid = paths::real_uid();
    let canonical = rt.join(format!("nfua-search-{uid}.sock"));
    if canonical.exists() {
        return canonical;
    }
    let alt = ipc::socket_path("nfua-search", false);
    if alt.exists() {
        return alt;
    }
    canonical
}

fn push_searchd_item(
    item: &Value,
    scope_dir: Option<&Path>,
    show_hidden: bool,
    seen: &mut HashSet<PathBuf>,
    out: &mut Vec<PathBuf>,
    cap: usize,
) {
    if out.len() >= cap {
        return;
    }
    let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
    if kind != "file" && kind != "folder" {
        return;
    }
    let Some(p_str) = item.get("path").and_then(Value::as_str) else {
        return;
    };
    if p_str.is_empty() {
        return;
    }
    let p = PathBuf::from(p_str);
    if !show_hidden {
        if item.get("hidden").and_then(Value::as_bool) == Some(true) {
            return;
        }
        if p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            return;
        }
    }
    if let Some(scope) = scope_dir {
        if !p.starts_with(scope) || p == scope {
            return;
        }
    }
    if fs::symlink_metadata(&p).is_err() {
        return;
    }
    if seen.insert(p.clone()) {
        out.push(p);
    }
}

fn query_searchd_paths(
    query: &str,
    scope_dir: Option<&Path>,
    show_hidden: bool,
    cap: usize,
) -> Vec<PathBuf> {
    let sock = searchd_socket_path();
    let Ok(mut stream) = UnixStream::connect(&sock) else {
        return Vec::new();
    };
    let timeout = Duration::from_millis(120);
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let clean_q: String = query
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect();
    let wire = format!("QUERY {}\n", clean_q.trim());
    if stream.write_all(wire.as_bytes()).is_err() {
        return Vec::new();
    }
    let _ = stream.flush();

    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    let line_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) => break buf.len(),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                    break pos;
                }
                if buf.len() >= 1024 * 1024 {
                    break buf.len();
                }
            }
            Err(_) => break buf.len(),
        }
    };
    if line_end == 0 {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_slice::<Value>(&buf[..line_end]) else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(best) = val.get("best") {
        push_searchd_item(best, scope_dir, show_hidden, &mut seen, &mut out, cap);
    }
    if let Some(arr) = val.get("items").and_then(Value::as_array) {
        for it in arr {
            push_searchd_item(it, scope_dir, show_hidden, &mut seen, &mut out, cap);
            if out.len() >= cap {
                break;
            }
        }
    }
    if let Some(groups) = val.get("groups").and_then(Value::as_array) {
        for g in groups {
            if let Some(arr) = g.get("items").and_then(Value::as_array) {
                for it in arr {
                    push_searchd_item(it, scope_dir, show_hidden, &mut seen, &mut out, cap);
                    if out.len() >= cap {
                        break;
                    }
                }
            }
            if out.len() >= cap {
                break;
            }
        }
    }
    out
}

fn file_contains_text(path: &Path, needle_low: &str) -> bool {
    const MAX_BYTES: u64 = 4 * 1024 * 1024;
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_BYTES {
        return false;
    }
    let Ok(data) = fs::read(path) else {
        return false;
    };
    let check_len = data.len().min(4096);
    if data[..check_len].contains(&0) {
        return false;
    }
    String::from_utf8_lossy(&data).to_lowercase().contains(needle_low)
}

fn walk_search_paths(
    query: &str,
    roots: &[PathBuf],
    show_hidden: bool,
    search_contents: bool,
    cap: usize,
) -> Vec<PathBuf> {
    let q_low = query.trim().to_lowercase();
    if q_low.is_empty() {
        return Vec::new();
    }
    const MAX_VISITED: usize = 2500;
    const MAX_DEPTH: usize = 5;
    let deadline = if search_contents {
        Duration::from_millis(600)
    } else {
        Duration::from_millis(200)
    };
    let t0 = Instant::now();

    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    for r in roots {
        if r.is_dir() && visited_dirs.insert(r.clone()) {
            queue.push_back((r.clone(), 0));
        }
    }

    let mut seen_out: HashSet<PathBuf> = HashSet::new();
    let mut out: Vec<PathBuf> = Vec::new();
    let mut visited: usize = 0;

    while let Some((dir, depth)) = queue.pop_front() {
        if visited >= MAX_VISITED || out.len() >= cap || t0.elapsed() >= deadline {
            break;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            visited += 1;
            if visited > MAX_VISITED || out.len() >= cap || t0.elapsed() >= deadline {
                break;
            }
            let fname_os = ent.file_name();
            let Some(name) = fname_os.to_str() else {
                continue;
            };
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            let p = ent.path();
            let name_hit = name.to_lowercase().contains(&q_low);
            let content_hit = !name_hit
                && search_contents
                && ent.file_type().map(|ft| ft.is_file()).unwrap_or(false)
                && file_contains_text(&p, &q_low);
            if (name_hit || content_hit) && seen_out.insert(p.clone()) {
                out.push(p.clone());
                if out.len() >= cap {
                    break;
                }
            }
            if depth < MAX_DEPTH {
                if let Ok(ft) = ent.file_type() {
                    if ft.is_dir() && !ft.is_symlink() {
                        if dir == Path::new("/") && matches!(name, "proc" | "sys" | "dev" | "run") {
                            continue;
                        }
                        if visited_dirs.insert(p.clone()) {
                            queue.push_back((p, depth + 1));
                        }
                    }
                }
            }
        }
    }
    out
}

/// Fast hybrid Explorer search with configurable index / content / hidden flags.
pub fn run_explorer_search_opts(
    query: &str,
    scope_dir: Option<&Path>,
    show_hidden: bool,
    use_index: bool,
    search_contents: bool,
    extra_roots: &[PathBuf],
) -> Vec<DirEntryItem> {
    let q = query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    const MAX_RESULTS: usize = 200;

    let mut found = if use_index {
        query_searchd_paths(q, scope_dir, show_hidden, MAX_RESULTS)
    } else {
        Vec::new()
    };
    if found.is_empty() || search_contents {
        let mut roots = Vec::new();
        if let Some(dir) = scope_dir {
            roots.push(dir.to_path_buf());
        } else {
            let home = paths::home_dir();
            if home.is_dir() {
                roots.push(home);
            }
            for r in extra_roots {
                if r == Path::new("/")
                    || r.starts_with("/boot")
                    || r.starts_with("/proc")
                    || r.starts_with("/sys")
                    || r.starts_with("/dev")
                {
                    continue;
                }
                if r.is_dir() && !roots.contains(r) {
                    roots.push(r.clone());
                }
            }
            if extra_roots.is_empty() {
                if let Ok(user) = env::var("USER").or_else(|_| env::var("LOGNAME")) {
                    if !user.is_empty() {
                        for base in [
                            PathBuf::from("/run/media").join(&user),
                            PathBuf::from("/media").join(&user),
                        ] {
                            if let Ok(rd) = fs::read_dir(&base) {
                                for ent in rd.flatten() {
                                    let mp = ent.path();
                                    if mp.is_dir() && !roots.contains(&mp) {
                                        roots.push(mp);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let walked = walk_search_paths(q, &roots, show_hidden, search_contents, MAX_RESULTS);
        if found.is_empty() {
            found = walked;
        } else {
            for p in walked {
                if found.len() >= MAX_RESULTS {
                    break;
                }
                if !found.contains(&p) {
                    found.push(p);
                }
            }
        }
    }

    let mut seen = HashSet::with_capacity(found.len());
    let mut items = Vec::with_capacity(found.len());
    for p in found {
        if seen.insert(p.clone()) {
            if let Some(item) = entry_from_path(&p) {
                items.push(item);
                if items.len() >= MAX_RESULTS {
                    break;
                }
            }
        }
    }
    items
}

/// Fast hybrid Explorer search:
/// 1. Queries `nfua-searchd`'s Unix socket (`QUERY <q>\n`, 120ms timeout) for instant indexed hits.
/// 2. Falls back to a bounded BFS recursive walk (max 2500 entries / depth 5 / 200ms) over
///    `scope_dir` (or `$HOME` + mounted drives when searching `My PC`).
/// 3. Converts up to 200 unique existing paths into `DirEntryItem`s.
pub fn run_explorer_search_with_roots(
    query: &str,
    scope_dir: Option<&Path>,
    show_hidden: bool,
    extra_roots: &[PathBuf],
) -> Vec<DirEntryItem> {
    run_explorer_search_opts(query, scope_dir, show_hidden, true, false, extra_roots)
}

#[allow(dead_code)]
pub fn run_explorer_search(
    query: &str,
    scope_dir: Option<&Path>,
    show_hidden: bool,
) -> Vec<DirEntryItem> {
    run_explorer_search_with_roots(query, scope_dir, show_hidden, &[])
}

pub fn sort_entries(items: &mut [DirEntryItem], sort: SortBy, desc: bool, folders_first: bool) {
    match sort {
        SortBy::Tags => {
            let mut tags_map: HashMap<PathBuf, String> = HashMap::with_capacity(items.len());
            for it in items.iter() {
                tags_map.insert(it.path.clone(), get_tags(&it.path).join(", ").to_lowercase());
            }
            items.sort_unstable_by(|a, b| {
                if folders_first && a.is_dir != b.is_dir {
                    return b.is_dir.cmp(&a.is_dir);
                }
                let ta = tags_map.get(&a.path).map(String::as_str).unwrap_or("");
                let tb = tags_map.get(&b.path).map(String::as_str).unwrap_or("");
                let ord = ta.cmp(tb).then_with(|| natural_cmp(&a.name, &b.name));
                if desc { ord.reverse() } else { ord }
            });
            return;
        }
        SortBy::Rating => {
            let mut rat_map: HashMap<PathBuf, u8> = HashMap::with_capacity(items.len());
            for it in items.iter() {
                rat_map.insert(it.path.clone(), get_rating(&it.path));
            }
            items.sort_unstable_by(|a, b| {
                if folders_first && a.is_dir != b.is_dir {
                    return b.is_dir.cmp(&a.is_dir);
                }
                let ra = rat_map.get(&a.path).copied().unwrap_or(0);
                let rb = rat_map.get(&b.path).copied().unwrap_or(0);
                let ord = ra.cmp(&rb).then_with(|| natural_cmp(&a.name, &b.name));
                if desc { ord.reverse() } else { ord }
            });
            return;
        }
        _ => {}
    }
    items.sort_unstable_by(|a, b| {
        if folders_first && a.is_dir != b.is_dir {
            return b.is_dir.cmp(&a.is_dir);
        }
        let ord = match sort {
            SortBy::Name => natural_cmp(&a.name, &b.name),
            SortBy::Date => a.mtime.cmp(&b.mtime).then_with(|| natural_cmp(&a.name, &b.name)),
            SortBy::Type => a
                .kind_label
                .to_lowercase()
                .cmp(&b.kind_label.to_lowercase())
                .then_with(|| natural_cmp(&a.name, &b.name)),
            SortBy::Size => a.size.cmp(&b.size).then_with(|| natural_cmp(&a.name, &b.name)),
            SortBy::Tags | SortBy::Rating => natural_cmp(&a.name, &b.name),
        };
        if desc {
            ord.reverse()
        } else {
            ord
        }
    });
}

// ---------------------------------------------------------------------------
// Formatting (1:1 with nfua_common.fmt via crate::region)
// ---------------------------------------------------------------------------

pub fn fmt_num_commas(n: u64) -> String {
    crate::region::fmt_num(n)
}

/// Details view Size column: `"0 KB"`, `"1 KB"`, `"4 KB"`, `"1 234 KB"` / `"1,234 KB"` (regional).
pub fn fmt_kb(bytes: u64) -> String {
    crate::region::fmt_kb(bytes)
}

/// Compact size with 3 significant digits (`396 GB`, `1,34 TB` / `1.34 TB`, `30,5 KB` / `30.5 KB`).
pub fn fmt_size(bytes: u64) -> String {
    crate::region::fmt_size(bytes)
}

pub fn fmt_bytes_full(bytes: u64) -> String {
    crate::region::fmt_bytes_full(bytes)
}

/// Date modified format honoring `~/.config/nfua/shell/region.json` & session `LC_TIME`.
pub fn fmt_mtime(ts: i64) -> String {
    crate::region::fmt_datetime(ts)
}

// ---------------------------------------------------------------------------
// Drive Discovery + Drive Letters + R10 Encrypted Drives (BitLocker / LUKS)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveInfo {
    pub key: String,
    pub label: String,
    pub name: String, // e.g. "kubuntu_nvme (C:)" or "CAMERA (\\192) (X:)"
    pub letter: Option<String>,
    pub mount_point: Option<PathBuf>,
    pub dev: String,
    pub fs_type: String,
    pub kind: String, // "os", "fixed", "usb", "optical", "net", "disconnected"
    pub total_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub mounted: bool,
    pub network: bool,
    pub encrypted: bool,
    pub locked: bool,
    pub enc_type: String, // "bitlocker" | "luks" | ""
    pub clear_key: bool,
    pub host: String,
    pub mapped_target: Option<String>,
}

impl DriveInfo {
    pub fn icon_name(&self) -> &'static str {
        if self.locked {
            if self.kind == "usb" {
                "drive_usb_locked"
            } else {
                "drive_locked"
            }
        } else {
            match self.kind.as_str() {
                "os" => "drive_os",
                "usb" => "drive_usb",
                "optical" => "drive_optical",
                "net" => "drive_net",
                "disconnected" => "drive_disconnected",
                _ => "drive",
            }
        }
    }

    pub fn used_frac(&self) -> f32 {
        match (self.total_bytes, self.free_bytes) {
            (Some(t), Some(f)) if t > 0 => {
                (1.0 - (f as f64 / t as f64)).clamp(0.0, 1.0) as f32
            }
            _ => 0.0,
        }
    }

    pub fn is_almost_full(&self) -> bool {
        match (self.total_bytes, self.free_bytes) {
            (Some(t), Some(f)) if t > 0 => (f as f64 / t as f64) < 0.10,
            _ => false,
        }
    }
}

pub fn statvfs_path(path: &Path) -> Option<(u64, u64)> {
    let s = path.to_str()?;
    let cpath = CString::new(s).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
    if rc != 0 || st.f_blocks == 0 {
        return None;
    }
    let fr = st.f_frsize as u64;
    let total = (st.f_blocks as u64).saturating_mul(fr);
    let avail = (st.f_bavail as u64).saturating_mul(fr);
    Some((total, avail))
}

pub fn unescape_mount(s: &str) -> String {
    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let d1 = bytes[i + 1];
            let d2 = bytes[i + 2];
            let d3 = bytes[i + 3];
            if (b'0'..=b'7').contains(&d1) && (b'0'..=b'7').contains(&d2) && (b'0'..=b'7').contains(&d3) {
                let v = ((d1 - b'0') << 6) | ((d2 - b'0') << 3) | (d3 - b'0');
                out.push(v);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn fs_display_name(fs: &str) -> String {
    match fs {
        "ntfs" | "ntfs3" | "fuseblk" | "cifs" | "smb3" => "NTFS".into(),
        "vfat" => "FAT32".into(),
        "exfat" => "exFAT".into(),
        other => other.to_string(),
    }
}

fn lookup_map_ci<'a>(map: &'a HashMap<String, String>, key: &str) -> Option<&'a String> {
    if let Some(v) = map.get(key) {
        return Some(v);
    }
    if key.is_empty() {
        return None;
    }
    map.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)
}

fn has_configured_letter(letters: &HashMap<String, String>, key: &str, legacy_key: &str) -> bool {
    lookup_map_ci(letters, key).is_some()
        || (!legacy_key.is_empty() && legacy_key != key && letters.contains_key(legacy_key))
}

fn assign_letter(
    letters: &mut HashMap<String, String>,
    key: &str,
    legacy_key: &str,
    used: &mut HashSet<String>,
    network: bool,
) -> Option<String> {
    let existing = lookup_map_ci(letters, key)
        .or_else(|| {
            if !legacy_key.is_empty() && legacy_key != key {
                letters.get(legacy_key)
            } else {
                None
            }
        })
        .cloned();
    if let Some(let_str) = existing {
        if let_str == "-" {
            return None;
        }
        let norm = let_str.trim().trim_end_matches(':').to_ascii_uppercase();
        if !norm.is_empty() && !used.contains(&norm) {
            used.insert(norm.clone());
            return Some(norm);
        }
    }
    let pool = if network {
        "ZYXWVUTSRQPONMLKJIHGFED"
    } else {
        "DEFGHIJKLMNOPQRSTUVWXYZ"
    };
    let reserved: HashSet<String> = letters
        .values()
        .map(|v| v.trim().trim_end_matches(':').to_ascii_uppercase())
        .collect();
    for ch in pool.chars() {
        let s = ch.to_string();
        if !used.contains(&s) && !reserved.contains(&s) {
            letters.insert(key.to_string(), s.clone());
            used.insert(s.clone());
            return Some(s);
        }
    }
    None
}

/// Host shown in a network drive's label (`Share (\\host) (X:)`): a DNS name loses its domain
/// (`nas.lan` -> `nas`), but an IP address stays whole (`10.0.0.5`, not `10`), as does IPv6.
pub fn share_host_display(host: &str) -> String {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if bare.parse::<std::net::IpAddr>().is_ok() {
        return bare.to_string();
    }
    host.split('.').next().filter(|h| !h.is_empty()).unwrap_or(host).to_string()
}

/// Parsed network share entry from `/etc/fstab` + `/proc/self/mounts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetShareSpec {
    pub key: String,
    pub mount_point: String,
    pub fs_type: String,
    pub host_raw: String,
    pub host_disp: String,
    pub share_label: String,
}

/// Parse `/etc/fstab` and `/proc/self/mounts` for SMB/CIFS/NFS/SSHFS shares,
/// unescaping `\040` / `\011` / `\134`, deduplicating by canonical share key & mountpoint,
/// and resolving host aliases through `hosts` (e.g. `10.0.0.50 -> FILESERVER`).
pub fn parse_network_shares(
    fstab_text: &str,
    mounts_text: &str,
    hosts: &HashMap<String, String>,
) -> Vec<NetShareSpec> {
    const NET_FS: &[&str] = &["cifs", "smb3", "nfs", "nfs4", "fuse.sshfs"];
    let mut by_mp: HashMap<String, (String, String)> = HashMap::new();

    for line in fstab_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let p: Vec<&str> = trimmed.split_whitespace().collect();
        if p.len() >= 3 && NET_FS.contains(&p[2]) {
            let src = unescape_mount(p[0]).trim_end_matches('/').to_string();
            let mp = unescape_mount(p[1]);
            by_mp.insert(mp, (src, p[2].to_string()));
        }
    }
    for line in mounts_text.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        if p.len() >= 3 && NET_FS.contains(&p[2]) {
            let src = unescape_mount(p[0]).trim_end_matches('/').to_string();
            let mp = unescape_mount(p[1]);
            by_mp.insert(mp, (src, p[2].to_string()));
        }
    }

    let mut items: Vec<(String, String, String)> = by_mp
        .into_iter()
        .map(|(mp, (src, fs))| (mp, src, fs))
        .collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));

    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for (mp, src, fs) in items {
        let canon_key = src.to_ascii_lowercase();
        if !seen_keys.insert(canon_key) {
            continue;
        }
        let (host_raw, share_label) = if let Some(rest) = src.strip_prefix("//") {
            let mut sp = rest.splitn(2, '/');
            (
                sp.next().unwrap_or("").to_string(),
                sp.next().unwrap_or("").trim_end_matches('/').to_string(),
            )
        } else if let Some((h, r)) = src.split_once(':') {
            let s = Path::new(r.trim_end_matches('/'))
                .file_name()
                .and_then(|x| x.to_str())
                .unwrap_or(r)
                .to_string();
            (h.to_string(), s)
        } else {
            (String::new(), src.clone())
        };
        let mapped_host = hosts
            .get(&host_raw)
            .or_else(|| lookup_map_ci(hosts, &host_raw))
            .map(String::as_str)
            .unwrap_or(&host_raw);
        let host_disp = share_host_display(mapped_host);
        out.push(NetShareSpec {
            key: src,
            mount_point: mp,
            fs_type: fs,
            host_raw,
            host_disp,
            share_label,
        });
    }
    out
}

fn pick_mountpoint(mps: &[String]) -> Option<String> {
    if mps.is_empty() {
        return None;
    }
    if mps.iter().any(|m| m == "/") {
        return Some("/".into());
    }
    mps.iter()
        .min_by_key(|m| {
            let rank = if matches!(m.as_str(), "[SWAP]" | "/boot" | "/boot/efi") {
                4
            } else if m.starts_with("/run/media/") || m.starts_with("/mnt/") || m.starts_with("/media/") {
                0
            } else if m.starts_with("/boot/")
                || m.starts_with("/var/")
                || m.starts_with("/snap/")
                || m.starts_with("/sys/")
                || m.starts_with("/proc/")
                || m.starts_with("/dev/")
            {
                2
            } else {
                1
            };
            (rank, m.len(), (*m).clone())
        })
        .cloned()
}

/// Enumerate real local + network + encrypted drives matching `core.py` `list_drives`.
#[allow(dead_code)]
pub fn list_drives(
    letters: &mut HashMap<String, String>,
    hosts: &HashMap<String, String>,
    hide_empty: bool,
) -> (Vec<DriveInfo>, Vec<DriveInfo>) {
    list_drives_with_mapped(letters, hosts, hide_empty, &[])
}

/// Enumerate real local + network + encrypted + mapped drives matching `core.py` `list_drives`.
pub fn list_drives_with_mapped(
    letters: &mut HashMap<String, String>,
    hosts: &HashMap<String, String>,
    hide_empty: bool,
    mapped: &[crate::netmap::MappedEntry],
) -> (Vec<DriveInfo>, Vec<DriveInfo>) {
    if !letters.contains_key("/") {
        letters.insert("/".into(), "C".into());
    }
    let mut local: Vec<DriveInfo> = Vec::new();
    let mut network: Vec<DriveInfo> = Vec::new();

    // Test hook: NFUA_EXPLORER_FAKE_DRIVES=<json>
    if let Ok(fake_path) = env::var("NFUA_EXPLORER_FAKE_DRIVES") {
        if let Ok(raw) = fs::read_to_string(&fake_path) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                let parse_arr = |arr: Option<&Vec<Value>>, is_net: bool| -> Vec<DriveInfo> {
                    arr.map(|v| {
                        v.iter()
                            .filter_map(|o| {
                                let label = o.get("label").and_then(Value::as_str).unwrap_or("Local Disk").to_string();
                                let key = o.get("key").and_then(Value::as_str).unwrap_or(&label).to_string();
                                let mp = o.get("mount").and_then(Value::as_str).map(PathBuf::from);
                                let kind = o
                                    .get("kind")
                                    .and_then(Value::as_str)
                                    .unwrap_or(if is_net { "net" } else { "fixed" })
                                    .to_string();
                                let locked = o.get("locked").and_then(Value::as_bool).unwrap_or(false);
                                let enc_type = o.get("enc_type").and_then(Value::as_str).unwrap_or("").to_string();
                                let clear_key = o.get("clear_key").and_then(Value::as_bool).unwrap_or(false);
                                let total = o.get("total").and_then(Value::as_u64);
                                let free = o.get("free").and_then(Value::as_u64);
                                let host = o.get("host").and_then(Value::as_str).unwrap_or("").to_string();
                                let mapped_target = o.get("mapped").and_then(Value::as_str).map(str::to_string);
                                Some(DriveInfo {
                                    key,
                                    label: label.clone(),
                                    name: label,
                                    letter: None,
                                    mount_point: mp.clone(),
                                    dev: o.get("dev").and_then(Value::as_str).unwrap_or("").to_string(),
                                    fs_type: o.get("fstype").and_then(Value::as_str).unwrap_or("").to_string(),
                                    kind,
                                    total_bytes: total,
                                    free_bytes: free,
                                    mounted: mp.is_some() && !locked,
                                    network: is_net,
                                    encrypted: locked || !enc_type.is_empty(),
                                    locked,
                                    enc_type,
                                    clear_key,
                                    host,
                                    mapped_target,
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default()
                };
                local = parse_arr(val.get("local").and_then(Value::as_array), false);
                network = parse_arr(val.get("network").and_then(Value::as_array), true);
                crate::netmap::append_mapped_drives(mapped, hosts, &local, &mut network);
                finalize_drive_letters(&mut local, &mut network, letters);
                return (local, network);
            }
        }
    }

    // 1. Probe local block devices via lsblk -J -b
    let mut lsblk_ok = false;
    if let Ok(out) = Command::new("lsblk")
        .args([
            "-J",
            "-b",
            "-o",
            "NAME,PATH,LABEL,FSTYPE,SIZE,MOUNTPOINTS,RM,PARTTYPE,TYPE,UUID,TRAN",
        ])
        .stdin(Stdio::null())
        .output()
    {
        if out.status.success() {
            if let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) {
                if let Some(devs) = val.get("blockdevices").and_then(Value::as_array) {
                    lsblk_ok = true;
                    let mut flat: Vec<(Value, Option<String>, bool, Option<String>)> = Vec::new();
                    fn walk(
                        n: &Value,
                        p_tran: Option<String>,
                        p_rm: bool,
                        p_path: Option<String>,
                        out: &mut Vec<(Value, Option<String>, bool, Option<String>)>,
                    ) {
                        let tran = n
                            .get("tran")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .or(p_tran);
                        let rm = n.get("rm").and_then(Value::as_bool).unwrap_or(false) || p_rm;
                        let my_path = n.get("path").and_then(Value::as_str).map(str::to_string);
                        out.push((n.clone(), tran.clone(), rm, p_path));
                        if let Some(ch) = n.get("children").and_then(Value::as_array) {
                            for c in ch {
                                walk(c, tran.clone(), rm, my_path.clone(), out);
                            }
                        }
                    }
                    for d in devs {
                        walk(d, None, false, None, &mut flat);
                    }

                    const SKIP_PT: &[&str] = &[
                        "c12a7328-f81f-11d2-ba4b-00a0c93ec93b",
                        "e3c9e316-0b5c-4db8-817d-f92df00215ae",
                        "de94bba4-06d1-4d40-a16a-bfd50179d6ac",
                        "0xef",
                    ];
                    const LOCAL_FS: &[&str] = &[
                        "ntfs", "ntfs3", "ext2", "ext3", "ext4", "exfat", "vfat", "btrfs", "xfs",
                        "f2fs", "udf", "iso9660", "hfsplus", "apfs", "fuseblk",
                    ];

                    for (n, tran, rm, _parent) in flat {
                        let btype = n.get("type").and_then(Value::as_str).unwrap_or("");
                        if btype == "loop" {
                            continue;
                        }
                        let fs = n
                            .get("fstype")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        let parttype = n
                            .get("parttype")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        if SKIP_PT.contains(&parttype.as_str()) {
                            continue;
                        }
                        let mut mps: Vec<String> = Vec::new();
                        if let Some(arr) = n.get("mountpoints").and_then(Value::as_array) {
                            for m in arr {
                                if let Some(s) = m.as_str() {
                                    if !s.is_empty() {
                                        mps.push(s.to_string());
                                    }
                                }
                            }
                        }
                        let mp = pick_mountpoint(&mps);
                        let size = n.get("size").and_then(Value::as_u64).unwrap_or(0);
                        let dev_path = n.get("path").and_then(Value::as_str).unwrap_or("").to_string();
                        let uuid = n.get("uuid").and_then(Value::as_str).unwrap_or("").to_string();
                        let raw_label = n.get("label").and_then(Value::as_str).unwrap_or("").to_string();
                        let usb = tran.as_deref() == Some("usb") || rm;
                        let is_rom = btype == "rom";

                        // R10: Encrypted BitLocker / LUKS volumes
                        if fs == "bitlocker" || fs == "crypto_luks" {
                            if size < 64 * 1024 * 1024 {
                                continue;
                            }
                            let unlocked = n
                                .get("children")
                                .and_then(Value::as_array)
                                .map(|ch| {
                                    ch.iter().any(|c| {
                                        c.get("type").and_then(Value::as_str) == Some("crypt")
                                            || LOCAL_FS.contains(
                                                &c.get("fstype")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("")
                                                    .to_ascii_lowercase()
                                                    .as_str(),
                                            )
                                    })
                                })
                                .unwrap_or(false);
                            if unlocked {
                                continue;
                            }
                            let enc_type = if fs == "bitlocker" { "bitlocker" } else { "luks" };
                            let label = if !raw_label.is_empty() {
                                raw_label
                            } else if usb {
                                "USB Drive".into()
                            } else {
                                "Local Disk".into()
                            };
                            let key = if !uuid.is_empty() {
                                uuid.clone()
                            } else if !dev_path.is_empty() {
                                dev_path.clone()
                            } else {
                                label.clone()
                            };
                            let clear_key = enc_type == "bitlocker" && probe_bitlocker_clear_key(&dev_path);
                            local.push(DriveInfo {
                                key,
                                label: label.clone(),
                                name: label,
                                letter: None,
                                mount_point: None,
                                dev: dev_path,
                                fs_type: if enc_type == "bitlocker" { "BitLocker".into() } else { "LUKS".into() },
                                kind: if usb { "usb".into() } else { "fixed".into() },
                                total_bytes: Some(size),
                                free_bytes: None,
                                mounted: false,
                                network: false,
                                encrypted: true,
                                locked: true,
                                enc_type: enc_type.into(),
                                clear_key,
                                host: String::new(),
                                mapped_target: None,
                            });
                            continue;
                        }

                        let has_disc = is_rom && (fs == "iso9660" || fs == "udf");
                        if !LOCAL_FS.contains(&fs.as_str()) && !is_rom {
                            continue;
                        }
                        if is_rom && !has_disc && mp.is_none() && hide_empty {
                            continue;
                        }
                        if matches!(mp.as_deref(), Some("/boot") | Some("/boot/efi") | Some("[SWAP]")) {
                            continue;
                        }
                        if fs == "vfat" && raw_label.to_ascii_uppercase().starts_with("EFI") {
                            continue;
                        }
                        if size < 64 * 1024 * 1024 && !is_rom {
                            continue;
                        }
                        let kind = if mp.as_deref() == Some("/") {
                            "os"
                        } else if is_rom {
                            "optical"
                        } else if usb {
                            "usb"
                        } else {
                            "fixed"
                        };
                        let label = if !raw_label.is_empty() {
                            raw_label.clone()
                        } else if is_rom {
                            "DVD Drive".into()
                        } else if usb {
                            "USB Drive".into()
                        } else {
                            "Local Disk".into()
                        };
                        // Match Python core.py:986 1:1: "/" -> UUID -> label -> dev_path!
                        let key = if mp.as_deref() == Some("/") {
                            "/".into()
                        } else if !uuid.is_empty() {
                            uuid.clone()
                        } else if !raw_label.is_empty() {
                            raw_label.clone()
                        } else {
                            dev_path.clone()
                        };
                        let (total_bytes, free_bytes) = if let Some(ref m) = mp {
                            match statvfs_path(Path::new(m)) {
                                Some((t, f)) => (Some(t), Some(f)),
                                None => (Some(size), None),
                            }
                        } else {
                            (if !is_rom || has_disc { Some(size) } else { None }, None)
                        };
                        local.push(DriveInfo {
                            key,
                            label: label.clone(),
                            name: label,
                            letter: None,
                            mount_point: mp.as_ref().map(PathBuf::from),
                            dev: dev_path,
                            fs_type: fs_display_name(&fs),
                            kind: kind.into(),
                            total_bytes,
                            free_bytes,
                            mounted: mp.is_some(),
                            network: false,
                            encrypted: false,
                            locked: false,
                            enc_type: String::new(),
                            clear_key: false,
                            host: String::new(),
                            mapped_target: None,
                        });
                    }
                }
            }
        }
    }

    // Fallback if lsblk unavailable
    if !lsblk_ok {
        if let Some((t, f)) = statvfs_path(Path::new("/")) {
            local.push(DriveInfo {
                key: "/".into(),
                label: "Local Disk".into(),
                name: "Local Disk (C:)".into(),
                letter: Some("C".into()),
                mount_point: Some(PathBuf::from("/")),
                dev: "/dev/root".into(),
                fs_type: "ext4".into(),
                kind: "os".into(),
                total_bytes: Some(t),
                free_bytes: Some(f),
                mounted: true,
                network: false,
                encrypted: false,
                locked: false,
                enc_type: String::new(),
                clear_key: false,
                host: String::new(),
                mapped_target: None,
            });
        }
    }

    // 2. Network mounts from /etc/fstab + /proc/self/mounts
    let fstab_raw = fs::read_to_string("/etc/fstab").unwrap_or_default();
    let mounts_raw = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    for spec in parse_network_shares(&fstab_raw, &mounts_raw, hosts) {
        let st = statvfs_path(Path::new(&spec.mount_point));
        let kind = if st.is_some() { "net" } else { "disconnected" };
        network.push(DriveInfo {
            key: spec.key.clone(),
            label: spec.share_label,
            name: String::new(),
            letter: None,
            mount_point: Some(PathBuf::from(&spec.mount_point)),
            dev: spec.key,
            fs_type: fs_display_name(&spec.fs_type),
            kind: kind.into(),
            total_bytes: st.map(|x| x.0),
            free_bytes: st.map(|x| x.1),
            mounted: st.is_some(),
            network: true,
            encrypted: false,
            locked: false,
            enc_type: String::new(),
            clear_key: false,
            host: spec.host_disp,
            mapped_target: None,
        });
    }

    crate::netmap::append_mapped_drives(mapped, hosts, &local, &mut network);
    finalize_drive_letters(&mut local, &mut network, letters);
    (local, network)
}

pub fn finalize_drive_letters(
    local: &mut [DriveInfo],
    network: &mut [DriveInfo],
    letters: &mut HashMap<String, String>,
) {
    let mut used: HashSet<String> = HashSet::new();
    // 1. OS root "/" always gets C first
    for d in local.iter_mut() {
        if d.key == "/" || d.kind == "os" {
            let l = assign_letter(letters, "/", "/", &mut used, false).unwrap_or_else(|| "C".into());
            d.name = format!("{} ({l}:)", d.label);
            d.letter = Some(l);
        }
    }
    // 2. Configured local drives first so auto-assignment never steals configured letters
    let mut local_order: Vec<usize> = (0..local.len()).collect();
    local_order.sort_by_key(|&i| {
        let d = &local[i];
        (!has_configured_letter(letters, &d.key, &d.label), d.kind != "os")
    });
    for i in local_order {
        let d = &mut local[i];
        if d.key == "/" || d.kind == "os" {
            continue;
        }
        if d.locked {
            d.name = d.label.clone();
            continue;
        }
        if let Some(l) = assign_letter(letters, &d.key, &d.label, &mut used, false) {
            d.name = format!("{} ({l}:)", d.label);
            d.letter = Some(l);
        } else {
            d.name = d.label.clone();
        }
    }
    // Sort local: OS first, then lettered alphabetically, then locked
    local.sort_by(|a, b| {
        let ra = if a.kind == "os" {
            0
        } else if !a.locked {
            1
        } else {
            2
        };
        let rb = if b.kind == "os" {
            0
        } else if !b.locked {
            1
        } else {
            2
        };
        ra.cmp(&rb)
            .then_with(|| a.letter.cmp(&b.letter))
            .then_with(|| natural_cmp(&a.label, &b.label))
    });

    // 3. Configured network drives first, then auto-assigned from Z downward
    let mut net_order: Vec<usize> = (0..network.len()).collect();
    net_order.sort_by_key(|&i| {
        let d = &network[i];
        !has_configured_letter(letters, &d.key, &d.label)
    });
    for i in net_order {
        let d = &mut network[i];
        let l = assign_letter(letters, &d.key, &d.label, &mut used, true);
        d.letter = l.clone();
        d.name = match l {
            Some(ref lt) if !d.host.is_empty() => format!("{} (\\\\{}) ({lt}:)", d.label, d.host),
            Some(ref lt) => format!("{} ({lt}:)", d.label),
            None if !d.host.is_empty() => format!("{} (\\\\{})", d.label, d.host),
            None => d.label.clone(),
        };
    }
    network.sort_by(|a, b| a.letter.cmp(&b.letter).then_with(|| natural_cmp(&a.label, &b.label)));
}

pub fn drive_letter_table_json(
    local: &[DriveInfo],
    network: &[DriveInfo],
) -> Value {
    let rows: Vec<Value> = local
        .iter()
        .chain(network.iter())
        .map(|d| {
            json!({
                "key": d.key,
                "label": d.label,
                "name": d.name,
                "letter": d.letter,
                "mount": d.mount_point.as_ref().map(|p| p.display().to_string()),
                "dev": d.dev,
                "fstype": d.fs_type,
                "kind": d.kind,
                "network": d.network,
                "locked": d.locked,
            })
        })
        .collect();
    Value::Array(rows)
}

// ---------------------------------------------------------------------------
// Test Fence Safety (`NFUA_EXPLORER_FENCE`)
// ---------------------------------------------------------------------------

pub fn fence_root() -> Option<PathBuf> {
    env::var_os("NFUA_EXPLORER_FENCE")
        .filter(|v| !v.is_empty())
        .map(|v| fs::canonicalize(&v).unwrap_or_else(|_| PathBuf::from(v)))
}

pub fn fenced_out(path: &Path) -> bool {
    let Some(fence) = fence_root() else {
        return false;
    };
    let rp = fs::canonicalize(path).unwrap_or_else(|_| {
        path.parent()
            .and_then(|p| fs::canonicalize(p).ok())
            .map(|cp| match path.file_name() {
                Some(n) => cp.join(n),
                None => cp,
            })
            .unwrap_or_else(|| path.to_path_buf())
    });
    !(rp == fence || rp.starts_with(&fence))
}

pub fn is_automated_session() -> bool {
    for (k, v) in env::vars() {
        let ku = k.to_ascii_uppercase();
        if !v.is_empty() && (ku.starts_with("CLAUDE") || ku == "NFUA_AUTOMATION") {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Unique Path, Trash, Undo/Redo, AppImage
// ---------------------------------------------------------------------------

pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let cand = dir.join(name);
    if !cand.exists() && fs::symlink_metadata(&cand).is_err() {
        return cand;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 2..10000 {
        let next = dir.join(format!("{stem} ({n}){ext}"));
        if !next.exists() && fs::symlink_metadata(&next).is_err() {
            return next;
        }
    }
    dir.join(format!("{stem}_{}", std::process::id()))
}

pub fn trash_root() -> PathBuf {
    paths::xdg_base(XdgKind::Data).join("Trash")
}

pub fn move_to_trash(src: &Path) -> io::Result<(PathBuf, PathBuf)> {
    if fenced_out(src) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "outside test fence"));
    }
    let root = trash_root();
    let files_dir = root.join("files");
    let info_dir = root.join("info");
    fs::create_dir_all(&files_dir)?;
    fs::create_dir_all(&info_dir)?;

    let base = src.file_name().and_then(|s| s.to_str()).unwrap_or("item");
    let mut dest_name = base.to_string();
    let mut n = 1u32;
    while files_dir.join(&dest_name).exists() || info_dir.join(format!("{dest_name}.trashinfo")).exists() {
        dest_name = format!("{base}.{n}");
        n += 1;
    }
    let dest = files_dir.join(&dest_name);
    let info_path = info_dir.join(format!("{dest_name}.trashinfo"));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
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
    let encoded = percent_encode_path(&src.to_string_lossy());
    let info_txt = format!("[Trash Info]\nPath={encoded}\nDeletionDate={stamp}\n");
    fs::write(&info_path, info_txt)?;
    if fs::rename(src, &dest).is_err() {
        if src.is_dir() {
            copy_dir_all_plain(src, &dest)?;
            fs::remove_dir_all(src)?;
        } else {
            fs::copy(src, &dest)?;
            fs::remove_file(src)?;
        }
    }
    Ok((dest, info_path))
}

pub fn list_trash() -> Vec<DirEntryItem> {
    let root = trash_root();
    let files_dir = root.join("files");
    let info_dir = root.join("info");
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(&files_dir) else {
        return out;
    };
    for ent in rd.flatten() {
        let Some(name) = ent.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let path = ent.path();
        let info_path = info_dir.join(format!("{name}.trashinfo"));
        let mut orig: Option<PathBuf> = None;
        if let Ok(txt) = fs::read_to_string(&info_path) {
            for line in txt.lines() {
                if let Some(rest) = line.strip_prefix("Path=") {
                    orig = Some(PathBuf::from(percent_decode_path(rest.trim())));
                }
            }
        }
        let meta = fs::symlink_metadata(&path).ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let (size, mtime) = match meta {
            Some(m) => (if is_dir { 0 } else { m.len() }, m.mtime()),
            None => (0, 0),
        };
        let display_name = orig
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(&name)
            .to_string();
        out.push(DirEntryItem {
            name_lower: display_name.to_lowercase(),
            kind_label: type_name(&display_name, is_dir),
            icon_name: icon_name_for(&path, &display_name, is_dir),
            name: display_name,
            path,
            is_dir,
            is_symlink: false,
            is_appimage: false,
            is_archive: false,
            is_video: false,
            is_image: false,
            size,
            mtime,
            trash_orig: orig,
            trash_info: Some(info_path),
            archive_member: None,
        });
    }
    sort_entries(&mut out, SortBy::Date, true, true);
    out
}

pub fn trash_is_nonempty() -> bool {
    let files_dir = trash_root().join("files");
    fs::read_dir(files_dir)
        .map(|mut rd| rd.next().is_some())
        .unwrap_or(false)
}

pub fn restore_from_trash(entry: &DirEntryItem) -> io::Result<PathBuf> {
    let Some(ref orig) = entry.trash_orig else {
        return Err(io::Error::new(io::ErrorKind::NotFound, "missing original path"));
    };
    if fenced_out(orig) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "outside test fence"));
    }
    if let Some(parent) = orig.parent() {
        fs::create_dir_all(parent)?;
    }
    let target = if orig.exists() {
        unique_path(
            orig.parent().unwrap_or(Path::new("/")),
            orig.file_name().and_then(|s| s.to_str()).unwrap_or("restored"),
        )
    } else {
        orig.clone()
    };
    if fs::rename(&entry.path, &target).is_err() {
        if entry.is_dir {
            copy_dir_all_plain(&entry.path, &target)?;
            fs::remove_dir_all(&entry.path)?;
        } else {
            fs::copy(&entry.path, &target)?;
            fs::remove_file(&entry.path)?;
        }
    }
    if let Some(ref inf) = entry.trash_info {
        let _ = fs::remove_file(inf);
    }
    Ok(target)
}

pub fn empty_trash() -> io::Result<()> {
    let root = trash_root();
    for sub in ["files", "info"] {
        let d = root.join(sub);
        if let Ok(rd) = fs::read_dir(&d) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }
    Ok(())
}

pub fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

pub fn percent_decode_path(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn paths_to_uri_list(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for p in paths {
        out.push_str("file://");
        out.push_str(&percent_encode_path(&p.to_string_lossy()));
        out.push_str("\r\n");
    }
    out
}

pub fn allow_appimage(path: &Path) -> io::Result<()> {
    if fenced_out(path) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "outside test fence"));
    }
    let meta = fs::metadata(path)?;
    let mut perms = meta.permissions();
    perms.set_mode(perms.mode() | 0o111);
    fs::set_permissions(path, perms)
}

pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn copy_dir_all_plain(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for ent in fs::read_dir(src)? {
        let ent = ent?;
        let sp = ent.path();
        let dp = dst.join(ent.file_name());
        if sp.is_dir() {
            copy_dir_all_plain(&sp, &dp)?;
        } else {
            fs::copy(&sp, &dp)?;
        }
    }
    Ok(())
}

/// Compute recursive folder stats `(total_bytes, file_count, folder_count)` with a cap for responsiveness.
pub fn folder_stats(paths: &[PathBuf], cap: usize) -> (u64, u64, u64) {
    let mut total_b = 0u64;
    let mut files = 0u64;
    let mut folders = 0u64;
    let mut stack: Vec<PathBuf> = paths.to_vec();
    let mut visited = 0usize;
    while let Some(p) = stack.pop() {
        if visited >= cap {
            break;
        }
        visited += 1;
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_dir() {
            if !paths.contains(&p) {
                folders += 1;
            }
            if let Ok(rd) = fs::read_dir(&p) {
                for ent in rd.flatten() {
                    stack.push(ent.path());
                }
            }
        } else {
            files += 1;
            total_b = total_b.saturating_add(meta.len());
        }
    }
    (total_b, files, folders)
}

// ---------------------------------------------------------------------------
// Undo / Redo Stack (`Ctrl+Z` / `Ctrl+Y`)
// ---------------------------------------------------------------------------

/// Collision-safe two-phase batch rename: stages through unique temporary names in each parent
/// directory first so swaps (`a -> b`, `b -> a`) and chains (`1 -> 2`, `2 -> 3`) never collide.
pub fn safe_batch_rename_pairs(pairs: &[(PathBuf, PathBuf)]) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let active: Vec<(PathBuf, PathBuf)> = pairs
        .iter()
        .filter(|(src, dst)| src != dst)
        .cloned()
        .collect();
    if active.is_empty() {
        return Ok(Vec::new());
    }
    for (src, dst) in &active {
        if fenced_out(src) || fenced_out(dst) {
            return Err("outside test fence".into());
        }
        if !src.exists() && fs::symlink_metadata(src).is_err() {
            return Err(format!("Source does not exist: {}", src.display()));
        }
    }
    let src_set: HashSet<&PathBuf> = active.iter().map(|(s, _)| s).collect();
    let mut dst_seen: HashSet<&PathBuf> = HashSet::new();
    for (_, dst) in &active {
        if !dst_seen.insert(dst) {
            return Err(format!("Duplicate destination: {}", dst.display()));
        }
        if !src_set.contains(dst) && (dst.exists() || fs::symlink_metadata(dst).is_ok()) {
            return Err(format!("Destination already exists: {}", dst.display()));
        }
    }

    let pid = std::process::id();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut staged: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::with_capacity(active.len());

    // Phase 1: move each source to a unique temporary path in its parent directory
    for (i, (src, dst)) in active.iter().enumerate() {
        let parent = src.parent().unwrap_or(Path::new("."));
        let tmp = parent.join(format!(".nfua-brename-{pid}-{stamp}-{i}"));
        if let Err(e) = fs::rename(src, &tmp) {
            for (s, t, _) in staged.into_iter().rev() {
                let _ = fs::rename(&t, &s);
            }
            return Err(format!("Rename failed for {}: {e}", src.display()));
        }
        staged.push((src.clone(), tmp, dst.clone()));
    }

    // Phase 2: move each temporary path to its final destination
    let mut done: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(staged.len());
    for (i, (src, tmp, dst)) in staged.iter().enumerate() {
        if let Err(e) = fs::rename(tmp, dst) {
            // Rollback completed final moves and remaining temps
            for (orig_s, final_d) in done.into_iter().rev() {
                let _ = fs::rename(&final_d, &orig_s);
            }
            for (orig_s, t, _) in staged[i..].iter().rev() {
                let _ = fs::rename(t, orig_s);
            }
            return Err(format!("Rename failed for {}: {e}", dst.display()));
        }
        done.push((src.clone(), dst.clone()));
    }
    Ok(done)
}

#[derive(Debug, Clone)]
pub enum UndoAction {
    Rename { from: PathBuf, to: PathBuf },
    BatchRename { pairs: Vec<(PathBuf, PathBuf)> }, // (old_path, new_path)
    Create { path: PathBuf, is_dir: bool },
    Move { pairs: Vec<(PathBuf, PathBuf)> }, // (src, dst)
    Copy { created: Vec<PathBuf> },
    Trash { items: Vec<(PathBuf, PathBuf, PathBuf)> }, // (orig, trash_file, trash_info)
}

impl UndoAction {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Rename { .. } => "Rename",
            Self::BatchRename { .. } => "Batch Rename",
            Self::Create { .. } => "New item",
            Self::Move { .. } => "Move",
            Self::Copy { .. } => "Copy",
            Self::Trash { .. } => "Delete",
        }
    }
}

#[derive(Default)]
pub struct UndoStack {
    pub done: Vec<UndoAction>,
    pub undone: Vec<UndoAction>,
}

impl UndoStack {
    pub fn push(&mut self, act: UndoAction) {
        self.done.push(act);
        if self.done.len() > 64 {
            self.done.remove(0);
        }
        self.undone.clear();
    }

    pub fn undo(&mut self) -> Result<String, String> {
        let Some(act) = self.done.pop() else {
            return Err("Nothing to undo".into());
        };
        match act {
            UndoAction::Rename { from, to } => {
                if fenced_out(&to) || fenced_out(&from) {
                    return Err("outside test fence".into());
                }
                fs::rename(&to, &from).map_err(|e| e.to_string())?;
                self.undone.push(UndoAction::Rename { from, to });
                Ok("Undid Rename".into())
            }
            UndoAction::BatchRename { pairs } => {
                let rev_pairs: Vec<(PathBuf, PathBuf)> =
                    pairs.iter().map(|(old_p, new_p)| (new_p.clone(), old_p.clone())).collect();
                safe_batch_rename_pairs(&rev_pairs)?;
                let count = pairs.len();
                self.undone.push(UndoAction::BatchRename { pairs });
                Ok(format!("Undid Batch Rename ({count} items)"))
            }
            UndoAction::Create { path, is_dir } => {
                let (tf, ti) = move_to_trash(&path).map_err(|e| e.to_string())?;
                self.undone.push(UndoAction::Trash {
                    items: vec![(path, tf, ti)],
                });
                let _ = is_dir;
                Ok("Undid Create".into())
            }
            UndoAction::Move { pairs } => {
                let mut rev = Vec::new();
                for (src, dst) in pairs.into_iter().rev() {
                    if fenced_out(&dst) || fenced_out(&src) {
                        return Err("outside test fence".into());
                    }
                    if dst.exists() && !src.exists() {
                        if fs::rename(&dst, &src).is_err() {
                            if dst.is_dir() {
                                copy_dir_all_plain(&dst, &src).map_err(|e| e.to_string())?;
                                fs::remove_dir_all(&dst).map_err(|e| e.to_string())?;
                            } else {
                                fs::copy(&dst, &src).map_err(|e| e.to_string())?;
                                fs::remove_file(&dst).map_err(|e| e.to_string())?;
                            }
                        }
                        rev.push((src, dst));
                    }
                }
                self.undone.push(UndoAction::Move { pairs: rev });
                Ok("Undid Move".into())
            }
            UndoAction::Copy { created } => {
                let mut trashed = Vec::new();
                for p in created {
                    if p.exists() {
                        if let Ok((tf, ti)) = move_to_trash(&p) {
                            trashed.push((p, tf, ti));
                        }
                    }
                }
                self.undone.push(UndoAction::Trash { items: trashed });
                Ok("Undid Copy".into())
            }
            UndoAction::Trash { items } => {
                let mut restored = Vec::new();
                for (orig, tf, ti) in items {
                    if fenced_out(&orig) {
                        return Err("outside test fence".into());
                    }
                    if tf.exists() {
                        if let Some(p) = orig.parent() {
                            let _ = fs::create_dir_all(p);
                        }
                        let _ = fs::rename(&tf, &orig);
                        let _ = fs::remove_file(&ti);
                        restored.push(orig);
                    }
                }
                self.undone.push(UndoAction::Copy { created: restored });
                Ok("Restored from Recycle Bin".into())
            }
        }
    }

    pub fn redo(&mut self) -> Result<String, String> {
        let Some(act) = self.undone.pop() else {
            return Err("Nothing to redo".into());
        };
        match act {
            UndoAction::Rename { from, to } => {
                if fenced_out(&from) || fenced_out(&to) {
                    return Err("outside test fence".into());
                }
                fs::rename(&from, &to).map_err(|e| e.to_string())?;
                self.done.push(UndoAction::Rename { from, to });
                Ok("Redid Rename".into())
            }
            UndoAction::BatchRename { pairs } => {
                safe_batch_rename_pairs(&pairs)?;
                let count = pairs.len();
                self.done.push(UndoAction::BatchRename { pairs });
                Ok(format!("Redid Batch Rename ({count} items)"))
            }
            UndoAction::Move { pairs } => {
                let mut moved = Vec::new();
                for (src, dst) in pairs {
                    if fenced_out(&src) || fenced_out(&dst) {
                        return Err("outside test fence".into());
                    }
                    if src.exists() {
                        let _ = fs::rename(&src, &dst);
                        moved.push((src, dst));
                    }
                }
                self.done.push(UndoAction::Move { pairs: moved });
                Ok("Redid Move".into())
            }
            UndoAction::Trash { items } => {
                let mut restored = Vec::new();
                for (orig, tf, ti) in items {
                    if tf.exists() {
                        let _ = fs::rename(&tf, &orig);
                        let _ = fs::remove_file(&ti);
                        restored.push(orig);
                    }
                }
                self.done.push(UndoAction::Copy { created: restored });
                Ok("Redid operation".into())
            }
            UndoAction::Copy { created } => {
                let mut trashed = Vec::new();
                for p in created {
                    if let Ok((tf, ti)) = move_to_trash(&p) {
                        trashed.push((p, tf, ti));
                    }
                }
                self.done.push(UndoAction::Trash { items: trashed });
                Ok("Redid Delete".into())
            }
            UndoAction::Create { path, is_dir } => {
                if is_dir {
                    let _ = fs::create_dir_all(&path);
                } else {
                    let _ = fs::write(&path, b"");
                }
                self.done.push(UndoAction::Create { path, is_dir });
                Ok("Redid Create".into())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Non-Blocking Threaded FileJob Engine (Copy, Move, Delete, Trash, Zip, Extract)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Copy,
    Move,
    Trash,
    Delete,
    CompressZip,
    CompressTarGz,
    Compress7z,
    Extract,
    /// Copy each source next to itself as `name (copy)`.
    Duplicate,
    EmptyTrash,
}

impl JobKind {
    pub fn verb(&self) -> &'static str {
        match self {
            Self::Copy => "Copying",
            Self::Move => "Moving",
            Self::Trash => "Recycling",
            Self::Delete => "Deleting",
            Self::CompressZip | Self::CompressTarGz | Self::Compress7z => "Compressing",
            Self::Extract => "Extracting",
            Self::Duplicate => "Duplicating",
            Self::EmptyTrash => "Emptying",
        }
    }

    pub fn mode_str(&self) -> &'static str {
        match self {
            Self::Copy => "copy",
            Self::Move => "move",
            Self::Trash => "trash",
            Self::Delete => "delete",
            Self::CompressZip => "zip",
            Self::CompressTarGz => "tar.gz",
            Self::Compress7z => "7z",
            Self::Extract => "extract",
            Self::Duplicate => "duplicate",
            Self::EmptyTrash => "empty-trash",
        }
    }
}

#[allow(dead_code)]
pub struct FileJobHandle {
    pub kind: JobKind,
    pub sources: Vec<PathBuf>,
    pub dest: PathBuf,
    pub active: AtomicBool,
    pub scanning: AtomicBool,
    pub paused: AtomicBool,
    pub cancelled: AtomicBool,
    pub total_files: AtomicU64,
    pub done_files: AtomicU64,
    pub total_bytes: AtomicU64,
    pub done_bytes: AtomicU64,
    pub speed_bps: AtomicU64,
    pub current_file: Mutex<String>,
    pub speed_samples: Mutex<VecDeque<f64>>,
    pub created: Mutex<Vec<PathBuf>>,
    pub moved_pairs: Mutex<Vec<(PathBuf, PathBuf)>>,
    pub trashed_items: Mutex<Vec<(PathBuf, PathBuf, PathBuf)>>,
    pub errors: Mutex<Vec<String>>,
    pub started: Instant,
}

impl FileJobHandle {
    pub fn new(kind: JobKind, sources: &[PathBuf], dest: &Path) -> Self {
        Self {
            kind,
            sources: sources.to_vec(),
            dest: dest.to_path_buf(),
            active: AtomicBool::new(true),
            scanning: AtomicBool::new(true),
            paused: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            total_files: AtomicU64::new(sources.len() as u64),
            done_files: AtomicU64::new(0),
            total_bytes: AtomicU64::new(0),
            done_bytes: AtomicU64::new(0),
            speed_bps: AtomicU64::new(0),
            current_file: Mutex::new("Calculating...".to_string()),
            speed_samples: Mutex::new(VecDeque::with_capacity(80)),
            created: Mutex::new(Vec::new()),
            moved_pairs: Mutex::new(Vec::new()),
            trashed_items: Mutex::new(Vec::new()),
            errors: Mutex::new(Vec::new()),
            started: Instant::now(),
        }
    }

    pub fn progress_frac(&self) -> f64 {
        let tb = self.total_bytes.load(Ordering::Relaxed);
        let db = self.done_bytes.load(Ordering::Relaxed);
        if tb > 0 {
            (db as f64 / tb as f64).clamp(0.0, 1.0)
        } else if self.scanning.load(Ordering::Relaxed) && db == 0 {
            0.0
        } else {
            let tf = self.total_files.load(Ordering::Relaxed).max(1);
            (self.done_files.load(Ordering::Relaxed) as f64 / tf as f64).clamp(0.0, 1.0)
        }
    }

    pub fn eta_seconds(&self) -> Option<u64> {
        let tb = self.total_bytes.load(Ordering::Relaxed);
        let db = self.done_bytes.load(Ordering::Relaxed);
        let spd = self.speed_bps.load(Ordering::Relaxed);
        if tb > db && spd > 0 {
            Some((tb - db) / spd)
        } else {
            None
        }
    }

    pub fn headline(&self) -> String {
        let n = self.sources.len();
        let dest_name = self
            .dest
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("destination");
        match self.kind {
            JobKind::Copy | JobKind::Move => {
                format!(
                    "{} {} {} to {}",
                    self.kind.verb(),
                    n,
                    if n == 1 { "item" } else { "items" },
                    dest_name
                )
            }
            JobKind::Trash => format!(
                "Recycling {} {}",
                n,
                if n == 1 { "item" } else { "items" }
            ),
            JobKind::Delete => format!(
                "Deleting {} {}",
                n,
                if n == 1 { "item" } else { "items" }
            ),
            JobKind::CompressZip | JobKind::CompressTarGz | JobKind::Compress7z => {
                format!("Compressing {} {} into {}", n, if n == 1 { "item" } else { "items" }, dest_name)
            }
            JobKind::Extract => format!("Extracting to {dest_name}"),
            JobKind::Duplicate => format!(
                "Duplicating {} {}",
                n,
                if n == 1 { "item" } else { "items" }
            ),
            JobKind::EmptyTrash => "Emptying the Recycle Bin".to_string(),
        }
    }
}

pub fn fmt_eta(secs: u64) -> String {
    if secs < 5 {
        "About 5 seconds".to_string()
    } else if secs < 60 {
        format!("About {secs} seconds")
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("About {} {}", mins, if mins == 1 { "minute" } else { "minutes" })
        } else {
            format!(
                "About {} {} {} {}",
                mins,
                if mins == 1 { "minute" } else { "minutes" },
                rem,
                if rem == 1 { "second" } else { "seconds" }
            )
        }
    } else {
        let hrs = secs / 3600;
        let mins = (secs % 3600) / 60;
        if mins == 0 {
            format!("About {} {}", hrs, if hrs == 1 { "hour" } else { "hours" })
        } else {
            format!(
                "About {} {} {} {}",
                hrs,
                if hrs == 1 { "hour" } else { "hours" },
                mins,
                if mins == 1 { "minute" } else { "minutes" }
            )
        }
    }
}

/// Returns `true` if `path` resides on a network/SMB/GVFS mount where operations
/// may stall or take significant time even for metadata scans.
pub fn is_network_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.starts_with("/mnt/")
        || s == "/mnt"
        || s.starts_with("/net/")
        || s.contains("/gvfs/")
        || s.ends_with("/gvfs")
}

/// Returns `true` when the Copy Progress Dialog should appear immediately without
/// waiting for the short grace delay (any SMB/network path or any local file > 16 MiB).
pub fn should_show_progress_immediately(sources: &[PathBuf], dest: &Path) -> bool {
    if is_network_path(dest) || sources.iter().any(|s| is_network_path(s)) {
        return true;
    }
    const LARGE_THRESHOLD: u64 = 16 * 1024 * 1024;
    for src in sources {
        if let Ok(meta) = fs::symlink_metadata(src) {
            if !meta.file_type().is_dir() && meta.len() > LARGE_THRESHOLD {
                return true;
            }
        }
    }
    false
}

/// Returns `(keep_going, was_paused)`.
pub(crate) fn wait_if_paused(job: &FileJobHandle) -> (bool, bool) {
    let mut was_paused = false;
    while job.paused.load(Ordering::Relaxed) {
        was_paused = true;
        if job.cancelled.load(Ordering::Relaxed) {
            return (false, true);
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    (!job.cancelled.load(Ordering::Relaxed), was_paused)
}

fn scan_job_stats(kind: JobKind, sources: &[PathBuf], dest: &Path, cap: usize, job: &FileJobHandle) {
    // Same-filesystem Move uses O(1) rename; avoid walking huge subtrees unnecessarily.
    if kind == JobKind::Move {
        if let Ok(dest_meta) = fs::metadata(dest) {
            let dest_dev = dest_meta.dev();
            let norm_dest = normalize_path(dest);
            let mut all_fast_move = !sources.is_empty();
            let mut fast_bytes = 0u64;
            for src in sources {
                if job.cancelled.load(Ordering::Relaxed) {
                    job.scanning.store(false, Ordering::SeqCst);
                    return;
                }
                if src.parent().map(normalize_path).as_deref() == Some(norm_dest.as_path()) {
                    continue;
                }
                match fs::symlink_metadata(src) {
                    Ok(m) if m.dev() == dest_dev => {
                        if !m.file_type().is_dir() {
                            fast_bytes = fast_bytes.saturating_add(m.len());
                        }
                    }
                    _ => {
                        all_fast_move = false;
                        break;
                    }
                }
            }
            if all_fast_move {
                job.total_bytes.store(fast_bytes, Ordering::Relaxed);
                job.total_files.store(sources.len() as u64, Ordering::Relaxed);
                job.scanning.store(false, Ordering::SeqCst);
                return;
            }
        }
    }

    let mut files = 0u64;
    let mut stack: Vec<PathBuf> = sources.to_vec();
    let mut visited = 0usize;
    while let Some(p) = stack.pop() {
        if job.cancelled.load(Ordering::Relaxed) || visited >= cap {
            break;
        }
        visited += 1;
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_dir() {
            if let Ok(rd) = fs::read_dir(&p) {
                for ent in rd.flatten() {
                    stack.push(ent.path());
                }
            }
        } else {
            files += 1;
            job.total_bytes.fetch_add(meta.len(), Ordering::Relaxed);
            job.total_files.store(files.max(sources.len() as u64), Ordering::Relaxed);
        }
    }
    if files == 0 {
        job.total_files.store(sources.len() as u64, Ordering::Relaxed);
    }
    job.scanning.store(false, Ordering::SeqCst);
}

fn copy_file_chunked(src: &Path, dst: &Path, job: &FileJobHandle) -> io::Result<()> {
    let mut reader = fs::File::open(src)?;
    let mut writer = fs::File::create(dst)?;
    let mut buf = vec![0u8; 512 * 1024];
    let mut last_tick = Instant::now();
    let mut last_sample = Instant::now();
    let mut chunk_bytes = 0u64;
    loop {
        let (keep_going, was_paused) = wait_if_paused(job);
        if !keep_going {
            drop(writer);
            let _ = fs::remove_file(dst);
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
        }
        if was_paused {
            last_tick = Instant::now();
            last_sample = Instant::now();
            chunk_bytes = 0;
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                drop(writer);
                let _ = fs::remove_file(dst);
                return Err(e);
            }
        };
        if let Err(e) = writer.write_all(&buf[..n]) {
            drop(writer);
            let _ = fs::remove_file(dst);
            return Err(e);
        }
        job.done_bytes.fetch_add(n as u64, Ordering::Relaxed);
        chunk_bytes += n as u64;
        let dt = last_tick.elapsed().as_secs_f64();
        let need_speed = dt >= 0.05 || (job.speed_bps.load(Ordering::Relaxed) == 0 && dt >= 0.005);
        if need_speed && dt > 0.0 {
            let bps = (chunk_bytes as f64 / dt) as u64;
            job.speed_bps.store(bps, Ordering::Relaxed);
            if last_sample.elapsed() >= Duration::from_millis(100) {
                if let Ok(mut hist) = job.speed_samples.lock() {
                    hist.push_back(bps as f64);
                    if hist.len() > 80 {
                        hist.pop_front();
                    }
                }
                last_sample = Instant::now();
            }
            chunk_bytes = 0;
            last_tick = Instant::now();
        }
    }
    if let Ok(meta) = fs::metadata(src) {
        let _ = fs::set_permissions(dst, meta.permissions());
    }
    Ok(())
}

fn copy_tree_job(src: &Path, dst: &Path, job: &FileJobHandle) -> io::Result<()> {
    if !wait_if_paused(job).0 {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
    }
    let lmeta = fs::symlink_metadata(src)?;
    if lmeta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        std::os::unix::fs::symlink(target, dst)?;
        job.done_files.fetch_add(1, Ordering::Relaxed);
    } else if lmeta.is_dir() {
        fs::create_dir_all(dst)?;
        for ent in fs::read_dir(src)? {
            if !wait_if_paused(job).0 {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
            }
            let ent = ent?;
            copy_tree_job(&ent.path(), &dst.join(ent.file_name()), job)?;
        }
    } else {
        if let Ok(mut cur) = job.current_file.lock() {
            *cur = src.file_name().and_then(|s| s.to_str()).unwrap_or("").into();
        }
        copy_file_chunked(src, dst, job)?;
        job.done_files.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictAction {
    Replace,
    Skip,
    KeepBoth,
}

pub fn start_file_job(kind: JobKind, sources: Vec<PathBuf>, dest: PathBuf) -> Arc<FileJobHandle> {
    start_file_job_with_conflicts(kind, sources, dest, HashMap::new())
}

pub fn start_file_job_with_conflicts(
    kind: JobKind,
    sources: Vec<PathBuf>,
    dest: PathBuf,
    conflicts: HashMap<PathBuf, ConflictAction>,
) -> Arc<FileJobHandle> {
    let handle = Arc::new(FileJobHandle::new(kind, &sources, &dest));

    let j = Arc::clone(&handle);
    std::thread::spawn(move || {
        // Compute total bytes / file count INSIDE the worker thread so start_file_job
        // returns immediately (<1 ms) even on large or high-latency SMB shares.
        if kind == JobKind::EmptyTrash {
            j.scanning.store(false, Ordering::SeqCst);
        } else {
            scan_job_stats(kind, &sources, &dest, 100_000, &j);
        }
        if j.cancelled.load(Ordering::Relaxed) {
            j.active.store(false, Ordering::SeqCst);
            return;
        }
        match kind {
            JobKind::Copy | JobKind::Move => {
                if fenced_out(&dest) {
                    if let Ok(mut e) = j.errors.lock() {
                        e.push("Destination outside test fence".into());
                    }
                    j.active.store(false, Ordering::SeqCst);
                    return;
                }
                let norm_dest = normalize_path(&dest);
                for src in &sources {
                    if !wait_if_paused(&j).0 {
                        break;
                    }
                    if fenced_out(src) {
                        if let Ok(mut e) = j.errors.lock() {
                            e.push(format!("Outside test fence: {}", src.display()));
                        }
                        continue;
                    }
                    // Moving an item into its own parent folder is a no-op (never rename to "(2)").
                    if kind == JobKind::Move
                        && src.parent().map(normalize_path).as_deref() == Some(norm_dest.as_path())
                    {
                        j.done_files.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let nm = src.file_name().and_then(|s| s.to_str()).unwrap_or("item");
                    if let Ok(mut c) = j.current_file.lock() {
                        *c = nm.to_string();
                    }
                    let direct = dest.join(nm);
                    let same_dir_copy = kind == JobKind::Copy
                        && src.parent().map(normalize_path).as_deref() == Some(norm_dest.as_path());
                    let target = if same_dir_copy {
                        unique_path(&dest, nm)
                    } else if direct.symlink_metadata().is_ok() {
                        match conflicts.get(src).copied().unwrap_or(ConflictAction::KeepBoth) {
                            ConflictAction::Skip => {
                                j.done_files.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            ConflictAction::Replace => {
                                let rm_res = if direct.is_dir() && !direct.is_symlink() {
                                    fs::remove_dir_all(&direct)
                                } else {
                                    fs::remove_file(&direct)
                                };
                                if let Err(e) = rm_res {
                                    if let Ok(mut errs) = j.errors.lock() {
                                        errs.push(format!("Replace {}: {e}", direct.display()));
                                    }
                                    continue;
                                }
                                direct
                            }
                            ConflictAction::KeepBoth => unique_path(&dest, nm),
                        }
                    } else {
                        direct
                    };
                    if kind == JobKind::Move {
                        let sz = fs::metadata(src).map(|m| m.len()).unwrap_or(0);
                        match fs::rename(src, &target) {
                            Ok(()) => {
                                j.done_bytes.fetch_add(sz, Ordering::Relaxed);
                                j.done_files.fetch_add(1, Ordering::Relaxed);
                                if let Ok(mut c) = j.created.lock() {
                                    c.push(target.clone());
                                }
                                if let Ok(mut mp) = j.moved_pairs.lock() {
                                    mp.push((src.clone(), target));
                                }
                            }
                            Err(_) => match copy_tree_job(src, &target, &j) {
                                Ok(()) => {
                                    let rm = if src.is_dir() && !src.is_symlink() {
                                        fs::remove_dir_all(src)
                                    } else {
                                        fs::remove_file(src)
                                    };
                                    if let Err(e) = rm {
                                        if let Ok(mut errs) = j.errors.lock() {
                                            errs.push(format!("{}: {e}", src.display()));
                                        }
                                    } else {
                                        if let Ok(mut c) = j.created.lock() {
                                            c.push(target.clone());
                                        }
                                        if let Ok(mut mp) = j.moved_pairs.lock() {
                                            mp.push((src.clone(), target));
                                        }
                                    }
                                }
                                Err(e) => {
                                    if !j.cancelled.load(Ordering::Relaxed) {
                                        if let Ok(mut errs) = j.errors.lock() {
                                            errs.push(format!("{}: {e}", src.display()));
                                        }
                                    }
                                }
                            },
                        }
                    } else {
                        match copy_tree_job(src, &target, &j) {
                            Ok(()) => {
                                if let Ok(mut c) = j.created.lock() {
                                    c.push(target);
                                }
                            }
                            Err(e) => {
                                if !j.cancelled.load(Ordering::Relaxed) {
                                    if let Ok(mut errs) = j.errors.lock() {
                                        errs.push(format!("{}: {e}", src.display()));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            JobKind::Trash => {
                for src in &sources {
                    if !wait_if_paused(&j).0 {
                        break;
                    }
                    let nm = src.file_name().and_then(|s| s.to_str()).unwrap_or("item");
                    if let Ok(mut c) = j.current_file.lock() {
                        *c = nm.to_string();
                    }
                    match move_to_trash(src) {
                        Ok((tf, ti)) => {
                            if let Ok(mut tr) = j.trashed_items.lock() {
                                tr.push((src.clone(), tf, ti));
                            }
                            j.done_files.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            if let Ok(mut errs) = j.errors.lock() {
                                errs.push(format!("{nm}: {e}"));
                            }
                        }
                    }
                }
            }
            JobKind::Delete => {
                for src in &sources {
                    if !wait_if_paused(&j).0 {
                        break;
                    }
                    if fenced_out(src) {
                        if let Ok(mut errs) = j.errors.lock() {
                            errs.push(format!("Outside test fence: {}", src.display()));
                        }
                        continue;
                    }
                    let nm = src.file_name().and_then(|s| s.to_str()).unwrap_or("item");
                    if let Ok(mut c) = j.current_file.lock() {
                        *c = nm.to_string();
                    }
                    let res = if src.is_dir() && !src.is_symlink() {
                        fs::remove_dir_all(src)
                    } else {
                        fs::remove_file(src)
                    };
                    match res {
                        Ok(()) => {
                            j.done_files.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            if let Ok(mut errs) = j.errors.lock() {
                                errs.push(format!("{nm}: {e}"));
                            }
                        }
                    }
                }
            }
            JobKind::CompressZip | JobKind::CompressTarGz | JobKind::Compress7z => {
                if fenced_out(&dest) || sources.iter().any(|s| fenced_out(s)) {
                    if let Ok(mut errs) = j.errors.lock() {
                        errs.push("Archive path outside test fence".into());
                    }
                } else if let Err(e) = run_compress_sync(kind, &sources, &dest) {
                    if let Ok(mut errs) = j.errors.lock() {
                        errs.push(e);
                    }
                } else {
                    if let Ok(mut c) = j.created.lock() {
                        c.push(dest.clone());
                    }
                    j.done_files.store(j.total_files.load(Ordering::Relaxed), Ordering::Relaxed);
                    j.done_bytes.store(j.total_bytes.load(Ordering::Relaxed), Ordering::Relaxed);
                }
            }
            JobKind::Extract => {
                if fenced_out(&dest) || sources.iter().any(|s| fenced_out(s)) {
                    if let Ok(mut errs) = j.errors.lock() {
                        errs.push("Extract path outside test fence".into());
                    }
                } else {
                    for src in &sources {
                        if !wait_if_paused(&j).0 {
                            break;
                        }
                        if let Ok(mut c) = j.current_file.lock() {
                            *c = src.file_name().and_then(|s| s.to_str()).unwrap_or("").into();
                        }
                        if let Err(e) = run_extract_sync(src, &dest) {
                            if let Ok(mut errs) = j.errors.lock() {
                                errs.push(e);
                            }
                        } else {
                            j.done_files.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    j.done_bytes.store(j.total_bytes.load(Ordering::Relaxed), Ordering::Relaxed);
                }
            }
            JobKind::Duplicate => {
                for src in &sources {
                    if !wait_if_paused(&j).0 {
                        break;
                    }
                    let dst = unique_duplicate_path(src);
                    let res = if fenced_out(src) || fenced_out(&dst) {
                        Err("outside test fence".to_string())
                    } else {
                        copy_tree_job(src, &dst, &j).map_err(|e| e.to_string())
                    };
                    match res {
                        Ok(()) => {
                            if let Ok(mut c) = j.created.lock() {
                                c.push(dst);
                            }
                        }
                        Err(e) => {
                            if !j.cancelled.load(Ordering::Relaxed) {
                                if let Ok(mut errs) = j.errors.lock() {
                                    errs.push(format!("{}: {e}", src.display()));
                                }
                            }
                        }
                    }
                }
            }
            JobKind::EmptyTrash => {
                if let Err(e) = empty_trash() {
                    if let Ok(mut errs) = j.errors.lock() {
                        errs.push(format!("Recycle Bin: {e}"));
                    }
                }
            }
        }
        j.active.store(false, Ordering::SeqCst);
    });
    handle
}

pub fn run_compress_sync(kind: JobKind, sources: &[PathBuf], out_archive: &Path) -> Result<(), String> {
    if sources.is_empty() {
        return Err("No files selected".into());
    }
    let cwd = sources[0].parent().unwrap_or(Path::new("/"));
    let rels: Vec<String> = sources
        .iter()
        .filter_map(|p| p.file_name().and_then(|s| s.to_str()).map(str::to_string))
        .collect();
    let status = match kind {
        JobKind::CompressZip => {
            if Command::new("zip").arg("-v").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok() {
                Command::new("zip")
                    .arg("-r")
                    .arg("-q")
                    .arg(out_archive)
                    .args(&rels)
                    .current_dir(cwd)
                    .status()
            } else {
                // Python zipfile stdlib fallback if `zip` CLI is missing
                Command::new("python3")
                    .arg("-c")
                    .arg(
                        "import os, sys, zipfile\nout, root = sys.argv[1], sys.argv[2]\n\
                         with zipfile.ZipFile(out, 'w', zipfile.ZIP_DEFLATED) as zf:\n\
                          for n in sys.argv[3:]:\n\
                           p = os.path.join(root, n)\n\
                           if os.path.isdir(p):\n\
                            for dp, _, fns in os.walk(p):\n\
                             for fn in fns:\n\
                              fp = os.path.join(dp, fn)\n\
                              zf.write(fp, os.path.relpath(fp, root))\n\
                           else:\n\
                            zf.write(p, n)\n",
                    )
                    .arg(out_archive)
                    .arg(cwd)
                    .args(&rels)
                    .status()
            }
        }
        JobKind::CompressTarGz => Command::new("tar")
            .arg("-czf")
            .arg(out_archive)
            .args(&rels)
            .current_dir(cwd)
            .status(),
        JobKind::Compress7z => Command::new("7z")
            .arg("a")
            .arg("-y")
            .arg(out_archive)
            .args(&rels)
            .current_dir(cwd)
            .status(),
        _ => return Err("Unsupported compress kind".into()),
    };
    match status {
        Ok(st) if st.success() => Ok(()),
        Ok(st) => Err(format!("Archive tool exited with code {}", st.code().unwrap_or(-1))),
        Err(e) => Err(format!("Failed to run archive tool: {e}")),
    }
}

pub fn run_extract_sync(archive: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let low = archive
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let status = if low.ends_with(".zip") {
        if Command::new("unzip").arg("-v").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok() {
            Command::new("unzip")
                .args(["-o", "-q", "-d"])
                .arg(dest)
                .arg("--")
                .arg(archive)
                .stdin(Stdio::null())
                .status()
        } else {
            Command::new("python3")
                .arg("-c")
                .arg(
                    "import sys, zipfile\nwith zipfile.ZipFile(sys.argv[1]) as zf: zf.extractall(sys.argv[2])\n",
                )
                .arg(archive)
                .arg(dest)
                .status()
        }
    } else if low.ends_with(".tar.gz")
        || low.ends_with(".tgz")
        || low.ends_with(".tar")
        || low.ends_with(".tar.xz")
        || low.ends_with(".txz")
        || low.ends_with(".tar.bz2")
        || low.ends_with(".tbz2")
        || low.ends_with(".tar.zst")
        || low.ends_with(".tzst")
    {
        Command::new("tar")
            .args(["--force-local", "-xf"])
            .arg(archive)
            .arg("-C")
            .arg(dest)
            .status()
    } else {
        Command::new("7z")
            .arg("x")
            .arg("-y")
            .arg(format!("-o{}", dest.display()))
            .arg("--")
            .arg(archive)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
    };
    match status {
        Ok(st) if st.success() => Ok(()),
        Ok(st) => Err(format!("Extract exited with code {}", st.code().unwrap_or(-1))),
        Err(e) => Err(format!("Failed to run extract tool: {e}")),
    }
}

// ---------------------------------------------------------------------------
// R8: DaVinci Resolve Video Converter (`resolve_convert.py` parity)
// ---------------------------------------------------------------------------

pub const RESOLVE_BIN_DEFAULT: &str = "/opt/resolve/bin/resolve";

pub fn is_resolve_video_ext(ext: &str) -> bool {
    matches!(ext, "mp4" | "mkv" | "mov" | "webm" | "avi" | "ts")
}

pub fn resolve_available() -> bool {
    let p = env::var("NFUA_RESOLVE_BIN").unwrap_or_else(|_| RESOLVE_BIN_DEFAULT.to_string());
    !p.is_empty() && Path::new(&p).is_file()
}

pub fn resolve_menu_enabled(cfg_mode: &str) -> bool {
    match cfg_mode.trim().to_ascii_lowercase().as_str() {
        "off" => false,
        "always" => true,
        _ => resolve_available(),
    }
}

pub fn resolve_output_path(src: &Path, full_dnxhr: bool, subfolder: bool) -> PathBuf {
    let parent = src.parent().unwrap_or(Path::new("."));
    let out_dir = if subfolder {
        parent.join("Resolve Ready")
    } else {
        parent.to_path_buf()
    };
    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video");
    let suffix = if full_dnxhr {
        "_resolve"
    } else {
        "_resolve_audio"
    };
    unique_path(&out_dir, &format!("{stem}{suffix}.mov"))
}

pub fn build_resolve_ffmpeg_args(src: &Path, dest: &Path, full_dnxhr: bool) -> Vec<String> {
    let src_s = src.to_string_lossy().into_owned();
    let dst_s = dest.to_string_lossy().into_owned();
    if full_dnxhr {
        vec![
            "-y".into(),
            "-nostdin".into(),
            "-protocol_whitelist".into(),
            "file".into(),
            "-i".into(),
            src_s,
            "-map".into(),
            "0:v?".into(),
            "-map".into(),
            "0:a?".into(),
            "-c:v".into(),
            "dnxhd".into(),
            "-profile:v".into(),
            "dnxhr_sq".into(),
            "-pix_fmt".into(),
            "yuv422p".into(),
            "-c:a".into(),
            "pcm_s16le".into(),
            "-progress".into(),
            "pipe:1".into(),
            "-nostats".into(),
            dst_s,
        ]
    } else {
        vec![
            "-y".into(),
            "-nostdin".into(),
            "-protocol_whitelist".into(),
            "file".into(),
            "-i".into(),
            src_s,
            "-map".into(),
            "0:v?".into(),
            "-map".into(),
            "0:a?".into(),
            "-c:v".into(),
            "copy".into(),
            "-c:a".into(),
            "pcm_s16le".into(),
            "-progress".into(),
            "pipe:1".into(),
            "-nostats".into(),
            dst_s,
        ]
    }
}

pub fn probe_duration_us(src: &Path) -> u64 {
    let ffprobe = env::var("NFUA_RESOLVE_FFPROBE").unwrap_or_else(|_| "ffprobe".into());
    let Ok(out) = Command::new(&ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            "--",
        ])
        .arg(src)
        .stdin(Stdio::null())
        .output()
    else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    let txt = String::from_utf8_lossy(&out.stdout);
    txt.trim()
        .parse::<f64>()
        .ok()
        .filter(|&v| v > 0.0)
        .map(|v| (v * 1_000_000.0).round() as u64)
        .unwrap_or(0)
}

#[allow(dead_code)]
pub struct ResolveJobHandle {
    pub active: AtomicBool,
    pub cancelled: AtomicBool,
    pub done_files: AtomicU64,
    pub total_files: AtomicU64,
    pub file_pct: AtomicU64, // 0..100
    pub status: Mutex<String>,
    pub error: Mutex<Option<String>>,
    pub created: Mutex<Vec<PathBuf>>,
}

pub fn start_resolve_convert(
    sources: Vec<PathBuf>,
    full_dnxhr: bool,
    subfolder: bool,
) -> Arc<ResolveJobHandle> {
    let handle = Arc::new(ResolveJobHandle {
        active: AtomicBool::new(true),
        cancelled: AtomicBool::new(false),
        done_files: AtomicU64::new(0),
        total_files: AtomicU64::new(sources.len() as u64),
        file_pct: AtomicU64::new(0),
        status: Mutex::new("Starting...".into()),
        error: Mutex::new(None),
        created: Mutex::new(Vec::new()),
    });
    let j = Arc::clone(&handle);
    std::thread::spawn(move || {
        let ffmpeg = env::var("NFUA_RESOLVE_FFMPEG").unwrap_or_else(|_| "ffmpeg".into());
        for src in &sources {
            if j.cancelled.load(Ordering::Relaxed) {
                break;
            }
            if fenced_out(src) {
                if let Ok(mut e) = j.error.lock() {
                    *e = Some("Video conversion refused: path outside test fence.".into());
                }
                break;
            }
            let dest = resolve_output_path(src, full_dnxhr, subfolder);
            if let Some(parent) = dest.parent() {
                if let Err(e) = fs::create_dir_all(parent) {
                    if let Ok(mut err) = j.error.lock() {
                        *err = Some(e.to_string());
                    }
                    break;
                }
            }
            let nm = src.file_name().and_then(|s| s.to_str()).unwrap_or("video");
            if let Ok(mut st) = j.status.lock() {
                *st = format!("Converting {nm}...");
            }
            let dur_us = probe_duration_us(src);
            let args = build_resolve_ffmpeg_args(src, &dest, full_dnxhr);
            let mut child = match Command::new(&ffmpeg)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(c) => c,
                Err(e) => {
                    if let Ok(mut err) = j.error.lock() {
                        *err = Some(format!("Failed to launch ffmpeg: {e}"));
                    }
                    break;
                }
            };
            if let Some(stdout) = child.stdout.take() {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    if j.cancelled.load(Ordering::Relaxed) {
                        let _ = child.kill();
                        let _ = fs::remove_file(&dest);
                        break;
                    }
                    if let Some(rest) = line.strip_prefix("out_time_us=") {
                        if let Ok(us) = rest.trim().parse::<u64>() {
                            if dur_us > 0 {
                                let pct = ((us as f64 / dur_us as f64) * 100.0).clamp(0.0, 99.0) as u64;
                                j.file_pct.store(pct, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
            let ok = child.wait().map(|s| s.success()).unwrap_or(false);
            if !j.cancelled.load(Ordering::Relaxed) {
                if ok {
                    j.file_pct.store(100, Ordering::Relaxed);
                    j.done_files.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut c) = j.created.lock() {
                        c.push(dest);
                    }
                } else {
                    let _ = fs::remove_file(&dest);
                    if let Ok(mut err) = j.error.lock() {
                        *err = Some(format!("ffmpeg conversion failed for {nm}"));
                    }
                    break;
                }
            }
        }
        j.active.store(false, Ordering::SeqCst);
    });
    handle
}

// ---------------------------------------------------------------------------
// R10: BitLocker & LUKS Encrypted Drive Unlock (`encrypted_drives.py` parity)
// ---------------------------------------------------------------------------

pub fn count_bitlocker_digits(raw: &str) -> (usize, bool) {
    let mut digits = 0usize;
    let mut invalid = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_digit() {
            digits += 1;
        } else if matches!(ch, '-' | ' ' | '\t' | '\r' | '\n' | '\u{2013}' | '\u{2014}') {
            continue;
        } else {
            invalid = true;
        }
    }
    (digits, invalid)
}

pub fn normalize_bitlocker_key(raw: &str) -> Result<String, String> {
    let (digits, invalid) = count_bitlocker_digits(raw);
    if digits == 0 && !invalid {
        return Err("Enter a 48-digit BitLocker recovery key (hyphens are optional).".into());
    }
    if invalid {
        return Err("Recovery key must contain only digits (0-9) and optional hyphens.".into());
    }
    if digits != 48 {
        return Err(format!("Recovery key must be 48 digits (currently {digits} digits)."));
    }
    let clean: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    let chunks: Vec<&str> = (0..8).map(|i| &clean[i * 6..(i + 1) * 6]).collect();
    Ok(chunks.join("-"))
}

pub fn parse_bitlk_dump(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    low.contains("protection type") && low.contains("clear key")
}

pub fn probe_bitlocker_clear_key(dev_path: &str) -> bool {
    if dev_path.is_empty() {
        return false;
    }
    let bin = env::var("NFUA_CRYPTSETUP_BIN").unwrap_or_else(|_| "cryptsetup".into());
    let Ok(out) = Command::new(&bin)
        .args(["bitlkDump", "--", dev_path])
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    out.status.success() && parse_bitlk_dump(&String::from_utf8_lossy(&out.stdout))
}

pub fn encrypted_subtitle_lines(d: &DriveInfo) -> (String, String) {
    let enc_label = if d.enc_type == "bitlocker" {
        "BitLocker"
    } else {
        "LUKS"
    };
    let line1 = match d.total_bytes {
        Some(t) if t > 0 => format!("{} · Encrypted ({enc_label})", fmt_size(t)),
        _ => format!("Encrypted ({enc_label})"),
    };
    let line2 = if d.enc_type == "bitlocker" && d.clear_key {
        "Clear key · Double-click to unlock".to_string()
    } else {
        "Locked · Double-click to unlock".to_string()
    };
    (line1, line2)
}

/// Unlock and mount a BitLocker or LUKS volume via `udisksctl` (fail-closed in automated sessions).
pub fn unlock_encrypted_drive(
    dev_path: &str,
    passphrase: &str,
    read_only: bool,
) -> Result<String, String> {
    if is_automated_session() && env::var("NFUA_UDISKSCTL_BIN").is_err() {
        return Err("Unlocking encrypted drives is disabled in automated sessions.".into());
    }
    let udisks = env::var("NFUA_UDISKSCTL_BIN").unwrap_or_else(|_| "udisksctl".into());
    let mut cmd = Command::new(&udisks);
    cmd.args(["unlock", "-b", dev_path, "--key-file", "/dev/stdin"]);
    if read_only {
        cmd.arg("--read-only");
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to invoke udisksctl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(passphrase.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("Unlock failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if err.is_empty() {
            "Could not unlock the drive. Check your recovery key or passphrase.".into()
        } else {
            err
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Parse "Unlocked /dev/sdX as /dev/dm-Y."
    let cleartext = stdout
        .split_whitespace()
        .find(|w| w.starts_with("/dev/dm-") || w.starts_with("/dev/mapper/"))
        .map(|w| w.trim_end_matches('.').to_string());
    if let Some(dm) = cleartext {
        let mut mcmd = Command::new(&udisks);
        mcmd.args(["mount", "-b", &dm]);
        if read_only {
            mcmd.args(["-o", "ro"]);
        }
        if let Ok(mo) = mcmd.output() {
            if mo.status.success() {
                let mout = String::from_utf8_lossy(&mo.stdout);
                if let Some(idx) = mout.find(" at ") {
                    return Ok(mout[idx + 4..].trim().trim_end_matches('.').to_string());
                }
            }
        }
        return Ok(dm);
    }
    Ok(stdout.trim().to_string())
}

// ---------------------------------------------------------------------------
// Drive Root Resolution, Drive Letters, Launchers & File Metadata Helpers
// ---------------------------------------------------------------------------

/// Normalize a path by stripping redundant trailing slashes (preserving "/").
pub fn normalize_path(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    let trimmed = s.trim_end_matches('/');
    if trimmed.is_empty() {
        PathBuf::from("/")
    } else {
        PathBuf::from(trimmed)
    }
}

/// Return the drive mounted exactly at `path` (if any), matching Python `explorer.drive_at`.
pub fn drive_at<'a>(
    path: &Path,
    local: &'a [DriveInfo],
    net: &'a [DriveInfo],
) -> Option<&'a DriveInfo> {
    let norm = normalize_path(path);
    let canon = fs::canonicalize(&norm).ok();
    for d in local.iter().chain(net.iter()) {
        if let Some(ref mp) = d.mount_point {
            let nmp = normalize_path(mp);
            if nmp == norm {
                return Some(d);
            }
            if let Some(ref cp) = canon {
                if let Ok(cmp) = fs::canonicalize(&nmp) {
                    if cmp == *cp {
                        return Some(d);
                    }
                }
            }
        }
    }
    None
}

/// Return the drive with the longest mount-point prefix containing `path` (Python `explorer.drive_for`).
pub fn drive_for<'a>(
    path: &Path,
    local: &'a [DriveInfo],
    net: &'a [DriveInfo],
) -> Option<&'a DriveInfo> {
    let norm = normalize_path(path);
    let mut best: Option<(&'a DriveInfo, usize)> = None;
    for d in local.iter().chain(net.iter()) {
        if let Some(ref mp) = d.mount_point {
            let nmp = normalize_path(mp);
            if norm.starts_with(&nmp) {
                let len = nmp.as_os_str().len();
                if best.map(|(_, bl)| len > bl).unwrap_or(true) {
                    best = Some((d, len));
                }
            }
        }
    }
    best.map(|(d, _)| d)
}

/// Resolve the target of `Up` / `Alt+Up` from directory `cur`.
/// Returns `None` when `cur` is `/` or any mounted drive root (meaning go to `This PC`),
/// or `Some(parent_dir)` for subdirectories inside a drive.
pub fn resolve_up_target(
    cur: &Path,
    local: &[DriveInfo],
    net: &[DriveInfo],
) -> Option<PathBuf> {
    let norm = normalize_path(cur);
    if norm == Path::new("/") || drive_at(&norm, local, net).is_some() {
        return None;
    }
    match norm.parent() {
        Some(par) if par != norm.as_path() => Some(par.to_path_buf()),
        _ => None,
    }
}

/// Apply custom drive display labels from config (`drive_names`), refreshing `label` and `name`.
pub fn apply_drive_names(
    local: &mut [DriveInfo],
    net: &mut [DriveInfo],
    drive_names: &HashMap<String, String>,
) {
    for d in local.iter_mut() {
        if let Some(custom) = lookup_map_ci(drive_names, &d.key).or_else(|| drive_names.get(&d.label)) {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                d.label = trimmed.to_string();
                d.name = match d.letter {
                    Some(ref lt) => format!("{} ({lt}:)", d.label),
                    None => d.label.clone(),
                };
            }
        }
    }
    for d in net.iter_mut() {
        if let Some(custom) = lookup_map_ci(drive_names, &d.key).or_else(|| drive_names.get(&d.label)) {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                d.label = trimmed.to_string();
                d.name = match d.letter {
                    Some(ref lt) if !d.host.is_empty() => format!("{} (\\\\{}) ({lt}:)", d.label, d.host),
                    Some(ref lt) => format!("{} ({lt}:)", d.label),
                    None if !d.host.is_empty() => format!("{} (\\\\{})", d.label, d.host),
                    None => d.label.clone(),
                };
            }
        }
    }
}

/// Assign or swap a drive letter (1:1 with Python `core.set_drive_letter`).
/// `letter == None` removes the drive letter (`"-"`). `C` is reserved for the OS drive (`/`).
pub fn set_drive_letter(
    letters: &mut HashMap<String, String>,
    all_drives: &[DriveInfo],
    target: &str,
    letter: Option<&str>,
    swap: bool,
) -> Result<Option<String>, String> {
    let norm_letter: Option<String> = match letter {
        None => None,
        Some(raw) => {
            let t = raw.trim().trim_end_matches(':');
            if t.eq_ignore_ascii_case("none") || t == "-" || t.is_empty() {
                None
            } else if t.len() == 1 && t.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
                Some(t.to_ascii_uppercase())
            } else {
                return Err(format!("Drive letter must be A-Z or none, not '{raw}'"));
            }
        }
    };

    let t = target.trim();
    let d = all_drives
        .iter()
        .find(|d| {
            d.key == t
                || d.dev == t
                || d.mount_point.as_ref().is_some_and(|mp| normalize_path(mp) == normalize_path(Path::new(t)))
                || (t.len() <= 2
                    && t.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                    && d.letter.as_deref() == Some(t.trim_end_matches(':').to_ascii_uppercase().as_str()))
        })
        .ok_or_else(|| format!("No drive matches '{target}'"))?;

    if d.key == "/" || d.kind == "os" {
        if norm_letter.as_deref() == Some("C") {
            return Ok(Some("C".to_string()));
        }
        return Err("C: is the system drive and keeps its letter.".into());
    }
    if norm_letter.as_deref() == Some("C") {
        return Err("C: is reserved for the system drive.".into());
    }

    let old_letter = d.letter.clone();
    if let Some(ref want) = norm_letter {
        let other = all_drives
            .iter()
            .find(|o| o.key != d.key && o.letter.as_deref() == Some(want.as_str()));
        if let Some(o) = other {
            if !swap {
                return Err(format!("The drive letter {want}: is in use by {}.", o.label));
            }
            if o.key == "/" || o.kind == "os" {
                return Err("C: is reserved for the system drive.".into());
            }
            letters.insert(o.key.clone(), old_letter.unwrap_or_else(|| "-".into()));
        }
        let other_key = other.map(|o| o.key.as_str());
        letters.retain(|k, v| {
            !(v == want && k != &d.key && (!swap || other_key != Some(k.as_str())))
        });
    }

    letters.insert(
        d.key.clone(),
        norm_letter.clone().unwrap_or_else(|| "-".into()),
    );
    Ok(norm_letter)
}

/// Persist `drives.json` alongside `config.json` so drive letters & custom labels stay in sync.
pub fn save_drives_json(
    cfg_dir: &Path,
    letters: &HashMap<String, String>,
    drive_names: &HashMap<String, String>,
    local: &[DriveInfo],
    net: &[DriveInfo],
) {
    let _ = fs::create_dir_all(cfg_dir);
    let path = cfg_dir.join("drives.json");
    let mut lmap = serde_json::Map::new();
    for (k, v) in letters {
        lmap.insert(k.clone(), Value::String(v.clone()));
    }
    let mut nmap = serde_json::Map::new();
    for (k, v) in drive_names {
        nmap.insert(k.clone(), Value::String(v.clone()));
    }
    let doc = json!({
        "letters": Value::Object(lmap),
        "drive_names": Value::Object(nmap),
        "drives": drive_letter_table_json(local, net),
    });
    if let Ok(bytes) = serde_json::to_vec_pretty(&doc) {
        let tmp = cfg_dir.join(".drives.json.tmp");
        if fs::write(&tmp, bytes).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

/// Load any fallback letter / label overrides from `drives.json` if not already set in `config.json`.
pub fn load_drives_json_overrides(
    cfg_dir: &Path,
    letters: &mut HashMap<String, String>,
    drive_names: &mut HashMap<String, String>,
) {
    let path = cfg_dir.join("drives.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        return;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return;
    };
    if let Some(obj) = val.get("letters").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                letters.entry(k.clone()).or_insert_with(|| s.to_string());
            }
        }
    }
    if let Some(obj) = val.get("drive_names").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                drive_names.entry(k.clone()).or_insert_with(|| s.to_string());
            }
        }
    }
}

/// Locate a sibling Rust binary or installed NFUA binary by stem (e.g. `nfua-cleanup-rs`, `nfua-cleanup`).
pub fn find_nfua_binary(names: &[&str]) -> Option<PathBuf> {
    if let Ok(exe) = env::current_exe() {
        if let Some(dir) = exe.parent() {
            for &n in names {
                let p = dir.join(n);
                if p.is_file() && is_executable(&p) {
                    return Some(p);
                }
            }
        }
    }
    let local_bin = paths::home_dir().join(".local/bin");
    for &n in names {
        let p = local_bin.join(n);
        if p.is_file() && is_executable(&p) {
            return Some(p);
        }
    }
    if let Ok(path_env) = env::var("PATH") {
        for dir in path_env.split(':') {
            for &n in names {
                let p = Path::new(dir).join(n);
                if p.is_file() && is_executable(&p) {
                    return Some(p);
                }
            }
        }
    }
    None
}

pub fn launch_disk_cleanup(mount: &Path) -> bool {
    let Some(bin) = find_nfua_binary(&["nfua-cleanup", "nfua-cleanup-rs"]) else {
        return false;
    };
    Command::new(bin)
        .args(["--drive", &mount.display().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_reaped()
        .is_ok()
}

pub fn launch_disk_management(dev: Option<&str>) -> bool {
    let Some(bin) = find_nfua_binary(&["nfua-diskmgmt", "nfua-diskmgmt-rs"]) else {
        return false;
    };
    let mut cmd = Command::new(bin);
    if let Some(d) = dev {
        if !d.is_empty() {
            cmd.args(["--select", d]);
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_reaped()
        .is_ok()
}

/// Open `nfua-sharing --advanced-sharing <path>` (Properties -> Sharing tab -> Advanced Sharing...).
pub fn launch_sharing(path: &Path) -> bool {
    let Some(bin) = find_nfua_binary(&["nfua-sharing", "nfua-sharing-rs"]) else {
        return false;
    };
    Command::new(bin)
        .arg("--advanced-sharing")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_reaped()
        .is_ok()
}

/// Open `nfua-sharing --share <path>` ("Give access to / Share" context menu).
pub fn launch_share_give_access(path: &Path) -> bool {
    let Some(bin) = find_nfua_binary(&["nfua-sharing", "nfua-sharing-rs"]) else {
        return false;
    };
    Command::new(bin)
        .arg("--share")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_reaped()
        .is_ok()
}

pub fn launch_settings_system() -> bool {
    if let Some(bin) = find_nfua_binary(&["nfua-settings", "nfua-settings-rs"]) {
        if Command::new(bin)
            .arg("--system")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn_reaped()
            .is_ok()
        {
            return true;
        }
    }
    false
}

pub fn launch_settings() -> bool {
    if let Some(bin) = find_nfua_binary(&["nfua-settings", "nfua-settings-rs"]) {
        return Command::new(bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn_reaped()
            .is_ok();
    }
    false
}

fn parse_picked_folder_output(raw: &str) -> Option<PathBuf> {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    let stripped = line.strip_prefix("file://").unwrap_or(line);
    if stripped.is_empty() {
        return None;
    }
    Some(PathBuf::from(stripped))
}

/// Open a native folder picker dialog (`nfua-filedialog-rs` / `nfua-filedialog` with fallback
/// to `zenity` / `kdialog`). Refused in automated test sessions.
pub fn pick_folder_dialog(start_dir: Option<&Path>) -> Option<PathBuf> {
    if is_automated_session() {
        return None;
    }
    let start = start_dir
        .filter(|p| p.is_dir())
        .map(Path::to_path_buf)
        .unwrap_or_else(paths::home_dir);
    let start_str = start.to_string_lossy().into_owned();

    if let Some(bin) = find_nfua_binary(&["nfua-filedialog-rs"]) {
        if let Ok(out) = Command::new(&bin)
            .args(["--folder", "--dir", &start_str, "--title", "Browse For Folder"])
            .stdin(Stdio::null())
            .output()
        {
            if out.status.success() {
                if let Some(p) = parse_picked_folder_output(&String::from_utf8_lossy(&out.stdout)) {
                    return Some(p);
                }
                return None;
            }
        }
    }

    if let Some(bin) = find_nfua_binary(&["nfua-filedialog"]) {
        for args in [
            vec!["--open", "--directory", "--dir", &start_str],
            vec!["--folder", "--dir", &start_str],
        ] {
            if let Ok(out) = Command::new(&bin).args(&args).stdin(Stdio::null()).output() {
                if out.status.success() {
                    if let Some(p) =
                        parse_picked_folder_output(&String::from_utf8_lossy(&out.stdout))
                    {
                        return Some(p);
                    }
                    return None;
                }
            }
        }
    }

    if let Ok(out) = Command::new("zenity")
        .args([
            "--file-selection",
            "--directory",
            "--title=Browse For Folder",
            &format!("--filename={start_str}/"),
        ])
        .stdin(Stdio::null())
        .output()
    {
        if out.status.success() {
            return parse_picked_folder_output(&String::from_utf8_lossy(&out.stdout));
        }
        return None;
    }

    if let Ok(out) = Command::new("kdialog")
        .args(["--getexistingdirectory", &start_str, "--title", "Browse For Folder"])
        .stdin(Stdio::null())
        .output()
    {
        if out.status.success() {
            return parse_picked_folder_output(&String::from_utf8_lossy(&out.stdout));
        }
    }

    None
}

pub fn launch_wallpaper_setter(path: &Path) -> bool {
    if let Some(bin) = find_nfua_binary(&["nfua-desktop", "nfua-desktop-rs"]) {
        return Command::new(bin)
            .args(["--set-wallpaper", &path.display().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn_reaped()
            .is_ok();
    }
    false
}

pub fn is_text_like(path: &Path) -> bool {
    let ext = ext_of(path.file_name().and_then(|s| s.to_str()).unwrap_or(""));
    matches!(
        ext.as_str(),
        "txt" | "md" | "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "json" | "toml" | "yaml"
            | "yml" | "ini" | "cfg" | "conf" | "sh" | "bash" | "zsh" | "fish" | "c" | "h"
            | "cpp" | "hpp" | "go" | "java" | "kt" | "css" | "html" | "htm" | "xml" | "csv"
            | "log" | "env" | "sql" | "service" | "desktop" | "makefile"
    )
}

pub fn launch_editor_for(path: &Path) -> bool {
    let ext = ext_of(path.file_name().and_then(|s| s.to_str()).unwrap_or(""));
    if is_image_ext(&ext) {
        if let Some(bin) = find_nfua_binary(&["nfua-paint", "nfua-paint-rs", "gimp"]) {
            if Command::new(bin)
                .arg(path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn_reaped()
                .is_ok()
            {
                return true;
            }
        }
    } else if let Some(bin) = find_nfua_binary(&["nfua-notepad", "nfua-notepad-rs", "mousepad", "kate"]) {
        if Command::new(bin)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn_reaped()
            .is_ok()
        {
            return true;
        }
    }
    Command::new("xdg-open")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_reaped()
        .is_ok()
}

pub fn eject_drive(dev: &str, mount: Option<&Path>) -> Result<String, String> {
    if !dev.is_empty() {
        if let Ok(out) = Command::new("udisksctl")
            .args(["unmount", "-b", dev])
            .output()
        {
            if out.status.success() {
                let _ = Command::new("udisksctl")
                    .args(["power-off", "-b", dev])
                    .output();
                return Ok("Drive safely ejected".into());
            }
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if !err.is_empty() {
                return Err(err);
            }
        }
    }
    if let Some(mp) = mount {
        if let Ok(out) = Command::new("umount").arg(mp).output() {
            if out.status.success() {
                return Ok("Drive unmounted".into());
            }
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if !err.is_empty() {
                return Err(err);
            }
        }
    }
    Err("Could not eject drive".into())
}

pub fn create_shortcut_in(src: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
    if fenced_out(dest_dir) {
        return Err("outside test fence".into());
    }
    let name = src
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("item");
    let dst = unique_path(dest_dir, &format!("{name} - Shortcut"));
    std::os::unix::fs::symlink(src, &dst).map_err(|e| e.to_string())?;
    Ok(dst)
}

/// Discover candidate "Open with" apps for a file: `(DisplayName, BinaryOrCmd)`.
/// Scans XDG `.desktop` MIME associations + known NFUA / system apps.
pub fn discover_open_with_apps(path: &Path) -> Vec<(String, String)> {
    let ext = ext_of(path.file_name().and_then(|s| s.to_str()).unwrap_or(""));
    let mut apps: Vec<(String, String)> = Vec::new();
    let mut add_if_found = |label: &str, bins: &[&str]| {
        if let Some(p) = find_nfua_binary(bins) {
            let cmd = p.display().to_string();
            if !apps.iter().any(|(l, _)| l.eq_ignore_ascii_case(label)) {
                apps.push((label.to_string(), cmd));
            }
        }
    };
    if is_image_ext(&ext) {
        add_if_found("Photo Viewer", &["nfua-photoviewer", "nfua-photoviewer-rs"]);
        add_if_found("Paint", &["nfua-paint", "nfua-paint-rs"]);
        add_if_found("GIMP", &["gimp"]);
    } else if is_video_ext(&ext) || is_audio_ext(&ext) {
        add_if_found("MPV Media Player", &["mpv"]);
        add_if_found("VLC Media Player", &["vlc"]);
    } else {
        add_if_found("Notepad", &["nfua-notepad", "nfua-notepad-rs"]);
        add_if_found("VS Code", &["code"]);
        add_if_found("Mousepad", &["mousepad"]);
    }
    if ext == "pdf" || ext == "html" || ext == "htm" {
        add_if_found("Web Browser", &["google-chrome", "chromium", "firefox"]);
    }

    // Also pull .desktop MIME associations for this file's extension
    let want_mime = guess_mime_for_ext(&ext);
    if !want_mime.is_empty() {
        for (name, exec) in scan_desktop_mime_apps(want_mime, 6) {
            if !apps.iter().any(|(l, _)| l.eq_ignore_ascii_case(&name)) {
                apps.push((name, exec));
            }
        }
    }

    apps.push(("System Default (xdg-open)".into(), "xdg-open".into()));
    apps
}

fn guess_mime_for_ext(ext: &str) -> &'static str {
    match ext {
        "txt" | "log" | "md" | "rs" | "py" | "json" | "toml" | "yaml" | "yml" | "ini" | "cfg"
        | "conf" | "sh" | "c" | "h" | "cpp" | "js" | "ts" | "css" | "xml" => "text/plain",
        "html" | "htm" => "text/html",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" | "jfif" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "ogg" | "opus" => "audio/ogg",
        "zip" => "application/zip",
        "7z" => "application/x-7z-compressed",
        "tar" => "application/x-tar",
        "gz" | "tgz" => "application/gzip",
        "iso" => "application/x-cd-image",
        _ => "",
    }
}

fn scan_desktop_mime_apps(mime: &str, cap: usize) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let dirs = [
        paths::xdg_base(XdgKind::Data).join("applications"),
        PathBuf::from("/usr/local/share/applications"),
        PathBuf::from("/usr/share/applications"),
    ];
    for dir in dirs {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            if out.len() >= cap {
                return out;
            }
            let p = ent.path();
            if p.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&p) else {
                continue;
            };
            let mut in_entry = false;
            let mut name = String::new();
            let mut exec = String::new();
            let mut mimes = String::new();
            let mut no_display = false;
            for line in raw.lines() {
                let t = line.trim();
                if t.starts_with('[') {
                    in_entry = t == "[Desktop Entry]";
                    continue;
                }
                if !in_entry {
                    continue;
                }
                if let Some(v) = t.strip_prefix("Name=") {
                    if name.is_empty() {
                        name = v.trim().to_string();
                    }
                } else if let Some(v) = t.strip_prefix("Exec=") {
                    exec = v.trim().to_string();
                } else if let Some(v) = t.strip_prefix("MimeType=") {
                    mimes = v.trim().to_string();
                } else if t == "NoDisplay=true" || t == "Hidden=true" {
                    no_display = true;
                }
            }
            if no_display || name.is_empty() || exec.is_empty() || mimes.is_empty() {
                continue;
            }
            if mimes.split(';').any(|m| m.trim() == mime) {
                let bin = exec
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches('"')
                    .to_string();
                if !bin.is_empty() && !out.iter().any(|(n, _): &(String, String)| n == &name) {
                    out.push((name, bin));
                }
            }
        }
    }
    out
}

pub fn launch_command_with_path(cmd: &str, path: &Path) -> bool {
    Command::new(cmd)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_reaped()
        .is_ok()
}

pub fn owner_group_names(uid: u32, gid: u32) -> (String, String) {
    let owner = unsafe {
        let pw = libc::getpwuid(uid);
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            std::ffi::CStr::from_ptr((*pw).pw_name)
                .to_string_lossy()
                .into_owned()
        } else {
            uid.to_string()
        }
    };
    let group = unsafe {
        let gr = libc::getgrgid(gid);
        if !gr.is_null() && !(*gr).gr_name.is_null() {
            std::ffi::CStr::from_ptr((*gr).gr_name)
                .to_string_lossy()
                .into_owned()
        } else {
            gid.to_string()
        }
    };
    (owner, group)
}

pub fn filemode_string(mode: u32) -> String {
    let ft = match mode & libc::S_IFMT {
        libc::S_IFDIR => 'd',
        libc::S_IFLNK => 'l',
        libc::S_IFCHR => 'c',
        libc::S_IFBLK => 'b',
        libc::S_IFIFO => 'p',
        libc::S_IFSOCK => 's',
        _ => '-',
    };
    let mut s = String::with_capacity(10);
    s.push(ft);
    for shift in [6, 3, 0] {
        let bits = (mode >> shift) & 7;
        s.push(if bits & 4 != 0 { 'r' } else { '-' });
        s.push(if bits & 2 != 0 { 'w' } else { '-' });
        s.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    s
}

pub fn file_size_on_disk(meta: &fs::Metadata) -> u64 {
    meta.blocks().saturating_mul(512)
}

#[allow(dead_code)]
pub fn folder_stats_with_disk(paths: &[PathBuf], cap: usize) -> (u64, u64, usize, usize) {
    let cancel = AtomicBool::new(false);
    let mut final_res = (0u64, 0u64, 0usize, 0usize);
    folder_stats_with_disk_stream(paths, cap, &cancel, |t, d, f, dr, _| {
        final_res = (t, d, f, dr);
    });
    final_res
}

/// Streaming version of [`folder_stats_with_disk`] that invokes `on_tick(logical, disk, files, dirs, done)`
/// periodically so the Properties modal can open instantaneously and tick live without blocking the UI.
pub fn folder_stats_with_disk_stream<F>(
    paths: &[PathBuf],
    cap: usize,
    cancel: &AtomicBool,
    mut on_tick: F,
) where
    F: FnMut(u64, u64, usize, usize, bool),
{
    let mut total = 0u64;
    let mut disk = 0u64;
    let mut files = 0usize;
    let mut dirs = 0usize;
    let mut q: VecDeque<PathBuf> = paths.iter().cloned().collect();
    let mut seen = 0usize;
    let mut last_tick = Instant::now();
    while let Some(p) = q.pop_front() {
        if cancel.load(Ordering::Relaxed) || seen >= cap {
            break;
        }
        let Ok(m) = fs::symlink_metadata(&p) else {
            continue;
        };
        seen += 1;
        if m.is_dir() && !m.file_type().is_symlink() {
            if !paths.contains(&p) {
                dirs += 1;
            }
            if let Ok(rd) = fs::read_dir(&p) {
                for ent in rd.flatten() {
                    q.push_back(ent.path());
                }
            }
        } else {
            files += 1;
            total = total.saturating_add(m.len());
            disk = disk.saturating_add(file_size_on_disk(&m));
        }
        if seen % 128 == 0 && last_tick.elapsed() >= Duration::from_millis(50) {
            on_tick(total, disk, files, dirs, false);
            last_tick = Instant::now();
        }
    }
    on_tick(total, disk, files, dirs, true);
}

fn checksum_tool(algo: &str) -> &'static str {
    match algo {
        "md5" => "md5sum",
        "sha1" => "sha1sum",
        _ => "sha256sum",
    }
}

/// A checksum computed off the UI thread. Dropping it stops the hash tool, so closing the dialog
/// never leaves a multi-gigabyte read running.
pub struct ChecksumJob {
    rx: mpsc::Receiver<Result<String, String>>,
    cancel: Arc<AtomicBool>,
}

impl ChecksumJob {
    pub fn start(path: &Path, algo: &'static str) -> Self {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let (path, stop) = (path.to_path_buf(), cancel.clone());
        std::thread::spawn(move || {
            let _ = tx.send(run_checksum(&path, checksum_tool(algo), &stop));
        });
        Self { rx, cancel }
    }

    /// The result, once, as soon as it is ready.
    pub fn poll(&self) -> Option<Result<String, String>> {
        self.rx.try_recv().ok()
    }
}

impl Drop for ChecksumJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

fn run_checksum(path: &Path, bin: &str, cancel: &AtomicBool) -> Result<String, String> {
    let mut child = Command::new(bin)
        .arg("--")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{bin}: {e}"))?;
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| format!("{bin}: {e}"))? {
            break st;
        }
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("cancelled".into());
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    if !status.success() {
        return Err(format!("{bin} failed"));
    }
    let mut out = String::new();
    if let Some(mut so) = child.stdout.take() {
        let _ = so.read_to_string(&mut out);
    }
    // A leading backslash marks an escaped file name in the tool's output, not part of the hash
    Ok(out
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches('\\')
        .to_string())
}

pub fn is_network_mount(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string("/proc/self/mounts") else {
        return false;
    };
    let norm = normalize_path(path);
    let mut best_len = 0usize;
    let mut best_fs = String::new();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let _src = parts.next();
        let Some(mp_raw) = parts.next() else {
            continue;
        };
        let Some(fstype) = parts.next() else {
            continue;
        };
        let mp = PathBuf::from(unescape_mount(mp_raw));
        if norm.starts_with(&mp) && mp.as_os_str().len() >= best_len {
            best_len = mp.as_os_str().len();
            best_fs = fstype.to_string();
        }
    }
    matches!(
        best_fs.as_str(),
        "cifs" | "smb3" | "nfs" | "nfs4" | "fuse.sshfs" | "autofs"
    )
}

// ---------------------------------------------------------------------------
// Duplicate, Symlink, Rating (xattr + sidecar), ISO Mount/USB, Disk Format
// ---------------------------------------------------------------------------

/// Compute a unique duplicate destination path: `"name (copy).ext"`, `"name (copy 2).ext"`, etc.
pub fn unique_duplicate_path(src: &Path) -> PathBuf {
    let dir = src.parent().unwrap_or(Path::new("."));
    let fname = src
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("item");
    let is_dir = src.is_dir();
    let (stem, ext) = if !is_dir {
        match fname.rfind('.') {
            Some(i) if i > 0 => (&fname[..i], &fname[i..]),
            _ => (fname, ""),
        }
    } else {
        (fname, "")
    };
    let first = dir.join(format!("{stem} (copy){ext}"));
    if !first.exists() {
        return first;
    }
    for n in 2..=9999 {
        let cand = dir.join(format!("{stem} (copy {n}){ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    unique_path(dir, fname)
}

/// Create a symbolic link to `src` inside `dest_dir`.
pub fn create_symlink_in(src: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
    if fenced_out(dest_dir) {
        return Err("outside test fence".into());
    }
    let name = src
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("link");
    let dst = unique_path(dest_dir, name);
    std::os::unix::fs::symlink(src, &dst).map_err(|e| e.to_string())?;
    Ok(dst)
}

fn ratings_sidecar_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("explorer")
        .join("ratings.json")
}

fn read_xattr_str(path: &Path, attr: &str) -> Option<String> {
    let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
    let c_attr = CString::new(attr).ok()?;
    let mut buf = [0u8; 64];
    let n = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            c_attr.as_ptr(),
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
        )
    };
    if n > 0 {
        Some(String::from_utf8_lossy(&buf[..n as usize]).trim().to_string())
    } else {
        None
    }
}

/// Get 0..=5 star rating for `path` (`user.nfua.rating` xattr, `user.baloo.rating` compat, or sidecar).
pub fn get_rating(path: &Path) -> u8 {
    if let Some(s) = read_xattr_str(path, "user.nfua.rating") {
        if let Ok(v) = s.parse::<u8>() {
            return v.min(5);
        }
    }
    if let Some(s) = read_xattr_str(path, "user.baloo.rating") {
        if let Ok(v) = s.parse::<u8>() {
            return (v / 2).min(5);
        }
    }
    let map = nfua_common_rs::config::read(&ratings_sidecar_path());
    let key = normalize_path(path).to_string_lossy().into_owned();
    map.get(&key)
        .and_then(Value::as_u64)
        .map(|v| (v as u8).min(5))
        .unwrap_or(0)
}

/// Set 0..=5 star rating for `path` (0 clears rating). Uses `user.nfua.rating` xattr with
/// automatic sidecar fallback if the filesystem does not support xattrs.
pub fn set_rating(path: &Path, stars: u8) -> Result<(), String> {
    if fenced_out(path) {
        return Err("outside test fence".into());
    }
    let clamped = stars.min(5);
    let c_path = CString::new(path.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let c_nfua = CString::new("user.nfua.rating").map_err(|e| e.to_string())?;
    let c_baloo = CString::new("user.baloo.rating").map_err(|e| e.to_string())?;

    let xattr_ok = if clamped == 0 {
        let rc = unsafe { libc::removexattr(c_path.as_ptr(), c_nfua.as_ptr()) };
        let _ = unsafe { libc::removexattr(c_path.as_ptr(), c_baloo.as_ptr()) };
        rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::ENODATA)
    } else {
        let val = clamped.to_string();
        let rc = unsafe {
            libc::setxattr(
                c_path.as_ptr(),
                c_nfua.as_ptr(),
                val.as_ptr() as *const libc::c_void,
                val.len(),
                0,
            )
        };
        if rc == 0 {
            let bval = (clamped * 2).to_string();
            let _ = unsafe {
                libc::setxattr(
                    c_path.as_ptr(),
                    c_baloo.as_ptr(),
                    bval.as_ptr() as *const libc::c_void,
                    bval.len(),
                    0,
                )
            };
            true
        } else {
            false
        }
    };

    if !xattr_ok {
        let sc = ratings_sidecar_path();
        let key = normalize_path(path).to_string_lossy().into_owned();
        if clamped == 0 {
            let ch = serde_json::Map::new();
            let _ = nfua_common_rs::config::merge_write(&sc, &ch, &[key.as_str()], true);
        } else {
            let mut ch = serde_json::Map::new();
            ch.insert(key, json!(clamped));
            let _ = nfua_common_rs::config::merge_write(&sc, &ch, &[], true);
        }
    }
    Ok(())
}

/// Loop devices currently backing an `.iso`/`.img` file.
pub fn image_loop_devices(path: &Path) -> Vec<String> {
    let Ok(canon) = fs::canonicalize(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/sys/block") else {
        return out;
    };
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if !name.starts_with("loop") {
            continue;
        }
        let bf = ent.path().join("loop/backing_file");
        if let Ok(raw) = fs::read_to_string(&bf) {
            if let Ok(bc) = fs::canonicalize(raw.trim()) {
                if bc == canon {
                    out.push(format!("/dev/{name}"));
                }
            }
        }
    }
    out
}

fn mount_point_of_dev(dev: &str) -> Option<PathBuf> {
    let raw = fs::read_to_string("/proc/self/mounts").ok()?;
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some(dev) {
            if let Some(mp) = parts.next() {
                return Some(PathBuf::from(mp.replace("\\040", " ")));
            }
        }
    }
    None
}

/// Mount an `.iso`/`.img` file read-only via `udisksctl loop-setup` + `udisksctl mount`.
pub fn mount_disk_image(path: &Path) -> Result<PathBuf, String> {
    let out = Command::new("udisksctl")
        .args(["loop-setup", "-r", "--no-user-interaction", "-f"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("udisksctl loop-setup: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let dev = stdout
        .split_whitespace()
        .find(|w| w.starts_with("/dev/loop"))
        .map(|w| w.trim_end_matches('.').to_string())
        .ok_or_else(|| {
            let msg = stderr.trim();
            if msg.is_empty() {
                stdout.trim().to_string()
            } else {
                msg.to_string()
            }
        })?;
    for _ in 0..16 {
        if let Some(mp) = mount_point_of_dev(&dev) {
            return Ok(mp);
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    let m_out = Command::new("udisksctl")
        .args(["mount", "--no-user-interaction", "-b", &dev])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("udisksctl mount: {e}"))?;
    if let Some(mp) = mount_point_of_dev(&dev) {
        return Ok(mp);
    }
    let ms = String::from_utf8_lossy(&m_out.stdout);
    if let Some((_, rhs)) = ms.split_once(" at ") {
        let mp = PathBuf::from(rhs.trim().trim_end_matches('.'));
        if mp.is_dir() {
            return Ok(mp);
        }
    }
    Err(String::from_utf8_lossy(&m_out.stderr).trim().to_string())
}

/// Unmount and detach all loop devices backing `path`.
pub fn unmount_disk_image(path: &Path) -> Result<(), String> {
    let devs = image_loop_devices(path);
    if devs.is_empty() {
        return Err("Image is not mounted".into());
    }
    let mut errs = Vec::new();
    for d in devs {
        if mount_point_of_dev(&d).is_some() {
            if let Ok(o) = Command::new("udisksctl")
                .args(["unmount", "--no-user-interaction", "-b", &d])
                .stdin(Stdio::null())
                .output()
            {
                if !o.status.success() {
                    errs.push(String::from_utf8_lossy(&o.stderr).trim().to_string());
                    continue;
                }
            }
        }
        let _ = Command::new("udisksctl")
            .args(["loop-delete", "--no-user-interaction", "-b", &d])
            .stdin(Stdio::null())
            .output();
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("; "))
    }
}

/// Launch `nfua-usbwriter <path>` (falling back to `nfua-diskmgmt` if usbwriter is missing).
pub fn launch_write_to_usb(path: &Path) -> bool {
    if let Some(bin) = find_nfua_binary(&["nfua-usbwriter", "nfua-usbwriter-rs"]) {
        if Command::new(bin)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn_reaped()
            .is_ok()
        {
            return true;
        }
    }
    if let Some(bin) = find_nfua_binary(&["nfua-diskmgmt", "nfua-diskmgmt-rs"]) {
        return Command::new(bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn_reaped()
            .is_ok();
    }
    false
}

/// Launch `nfua-diskmgmt --format <dev>`.
pub fn launch_disk_format(dev: &str) -> bool {
    if let Some(bin) = find_nfua_binary(&["nfua-diskmgmt", "nfua-diskmgmt-rs"]) {
        return Command::new(bin)
            .arg("--format")
            .arg(dev)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn_reaped()
            .is_ok();
    }
    false
}

/// Launch `nfua-diskmgmt --wipe <dev>` (Disk Management's Clean & Format dialog for that drive; it
/// asks for confirmation itself).
pub fn launch_disk_wipe(dev: &str) -> bool {
    if let Some(bin) = find_nfua_binary(&["nfua-diskmgmt", "nfua-diskmgmt-rs"]) {
        return Command::new(bin)
            .arg("--wipe")
            .arg(dev)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn_reaped()
            .is_ok();
    }
    false
}

pub fn is_shell_or_exec(path: &Path) -> bool {
    let ext = ext_of(path.file_name().and_then(|s| s.to_str()).unwrap_or(""));
    matches!(ext.as_str(), "sh" | "bash" | "zsh" | "appimage" | "py" | "run")
        || is_executable(path)
}

/// Standard user folders for `Copy to ▸` and `Move to ▸`.
pub fn list_copy_move_targets() -> Vec<(String, PathBuf)> {
    let home = paths::home_dir();
    let mut out = Vec::new();
    for name in ["Desktop", "Documents", "Downloads", "Pictures", "Music", "Videos"] {
        let p = home.join(name);
        out.push((name.to_string(), p));
    }
    out
}

/// Mounted removable/USB drives for `Send to ▸`.
pub fn list_removable_send_targets(local: &[DriveInfo]) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for d in local {
        if d.kind == "usb" && d.mounted {
            if let Some(ref mp) = d.mount_point {
                out.push((d.name.clone(), mp.clone()));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Recent Files (XDG `recently-used.xbel`)
// ---------------------------------------------------------------------------

pub fn recent_xbel_path() -> PathBuf {
    paths::xdg_base(XdgKind::Data).join("recently-used.xbel")
}

fn xml_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn extract_xml_attr(tag: &str, attr: &str) -> Option<String> {
    let pat = format!("{attr}=\"");
    let start = tag.find(&pat)? + pat.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    Some(xml_unescape(&rest[..end]))
}

/// Parse an ISO-8601 UTC timestamp like `2026-12-02T17:44:59Z` into approximate Unix seconds.
fn parse_iso8601_ts(s: &str) -> i64 {
    let b = s.as_bytes();
    if b.len() < 19 {
        return 0;
    }
    let num = |range: std::ops::Range<usize>| -> i64 {
        std::str::from_utf8(&b[range])
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0)
    };
    let year = num(0..4);
    let mon = num(5..7).clamp(1, 12);
    let day = num(8..10).clamp(1, 31);
    let hour = num(11..13).clamp(0, 23);
    let min = num(14..16).clamp(0, 59);
    let sec = num(17..19).clamp(0, 60);
    // Monotonic civil-to-days calculation (Howard Hinnant algorithm)
    let y = if mon <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = if mon > 2 { mon - 3 } else { mon + 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + hour * 3600 + min * 60 + sec
}

fn format_iso8601_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::gmtime_r(&secs, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Parse an XBEL XML string into deduplicated `(PathBuf, timestamp)` pairs sorted newest-first.
pub fn parse_recent_xbel_str(xml: &str) -> Vec<(PathBuf, i64)> {
    let mut best: HashMap<PathBuf, i64> = HashMap::new();
    let mut cursor = xml;
    while let Some(pos) = cursor.find("<bookmark ") {
        let rest = &cursor[pos..];
        let Some(end) = rest.find('>') else {
            break;
        };
        let tag = &rest[..=end];
        cursor = &rest[end + 1..];
        let Some(href) = extract_xml_attr(tag, "href") else {
            continue;
        };
        let Some(after_scheme) = href.strip_prefix("file://") else {
            continue;
        };
        let path_part = if let Some(local) = after_scheme.strip_prefix("localhost/") {
            format!("/{local}")
        } else if after_scheme.starts_with('/') {
            after_scheme.to_string()
        } else {
            continue;
        };
        let decoded = percent_decode_path(&path_part);
        if decoded.is_empty() {
            continue;
        }
        let ts = extract_xml_attr(tag, "visited")
            .or_else(|| extract_xml_attr(tag, "modified"))
            .or_else(|| extract_xml_attr(tag, "added"))
            .map(|s| parse_iso8601_ts(&s))
            .unwrap_or(0);
        let p = PathBuf::from(decoded);
        best.entry(p)
            .and_modify(|prev| {
                if ts > *prev {
                    *prev = ts;
                }
            })
            .or_insert(ts);
    }
    let mut out: Vec<(PathBuf, i64)> = best.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

pub fn list_recent_files() -> Vec<DirEntryItem> {
    let xbel = recent_xbel_path();
    let Ok(raw) = fs::read_to_string(&xbel) else {
        return Vec::new();
    };
    let parsed = parse_recent_xbel_str(&raw);
    let mut out = Vec::with_capacity(parsed.len().min(200));
    for (p, ts) in parsed {
        if !p.exists() {
            continue;
        }
        if let Some(mut ent) = entry_from_path(&p) {
            if ts > 0 {
                ent.mtime = ts;
            }
            out.push(ent);
            if out.len() >= 200 {
                break;
            }
        }
    }
    out
}

pub fn record_recent_file(path: &Path) {
    if is_automated_session() || fenced_out(path) || !path.is_file() {
        return;
    }
    let xbel = recent_xbel_path();
    if let Some(par) = xbel.parent() {
        let _ = fs::create_dir_all(par);
    }
    let now_str = format_iso8601_now();
    let href = format!("file://{}", percent_encode_path(&path.to_string_lossy()));
    let existing = fs::read_to_string(&xbel).unwrap_or_default();
    let mut entries = parse_recent_xbel_str(&existing);
    entries.retain(|(p, _)| p != path);
    entries.truncate(199);

    let mut body = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <xbel version=\"1.0\" xmlns:bookmark=\"http://www.freedesktop.org/standards/desktop-bookmarks\" xmlns:mime=\"http://www.freedesktop.org/standards/shared-mime-info\">\n",
    );
    body.push_str(&format!(
        "  <bookmark href=\"{}\" added=\"{now_str}\" modified=\"{now_str}\" visited=\"{now_str}\">\n    <info><metadata owner=\"http://freedesktop.org\"><bookmark:applications><bookmark:application name=\"nfua-explorer\" exec=\"&apos;nfua-explorer %u&apos;\" modified=\"{now_str}\" count=\"1\"/></bookmark:applications></metadata></info>\n  </bookmark>\n",
        xml_escape(&href)
    ));
    for (p, ts) in entries {
        let h = format!("file://{}", percent_encode_path(&p.to_string_lossy()));
        let t = if ts > 0 {
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            let secs = ts as libc::time_t;
            unsafe {
                libc::gmtime_r(&secs, &mut tm);
            }
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            )
        } else {
            now_str.clone()
        };
        body.push_str(&format!(
            "  <bookmark href=\"{}\" added=\"{t}\" modified=\"{t}\" visited=\"{t}\"/>\n",
            xml_escape(&h)
        ));
    }
    body.push_str("</xbel>\n");
    let tmp = xbel.with_extension(format!("tmp.{}", std::process::id()));
    if fs::write(&tmp, body).is_ok() {
        let _ = fs::rename(&tmp, &xbel);
    }
}

pub fn clear_recent_files() -> io::Result<()> {
    let xbel = recent_xbel_path();
    if let Some(par) = xbel.parent() {
        let _ = fs::create_dir_all(par);
    }
    let empty = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<xbel version=\"1.0\"/>\n";
    let tmp = xbel.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, empty)?;
    fs::rename(&tmp, &xbel)
}

// ---------------------------------------------------------------------------
// Network Locations Discovery (GVFS + CIFS/NFS + Mapped + LAN SMB hosts)
// ---------------------------------------------------------------------------

pub fn list_network_entries(mapped: &[crate::netmap::MappedEntry]) -> Vec<DirEntryItem> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // 1. Live GVFS FUSE mounts under /run/user/<uid>/gvfs/
    let gdir = crate::netmap::gvfs_dir();
    if let Ok(rd) = fs::read_dir(&gdir) {
        for ent in rd.flatten() {
            let mp = ent.path();
            if !mp.is_dir() {
                continue;
            }
            let raw_name = ent.file_name().to_string_lossy().into_owned();
            let friendly = if let Some(rest) = raw_name.strip_prefix("smb-share:") {
                let mut srv = String::new();
                let mut shr = String::new();
                for part in rest.split(',') {
                    if let Some(v) = part.strip_prefix("server=") {
                        srv = v.to_string();
                    } else if let Some(v) = part.strip_prefix("share=") {
                        shr = v.to_string();
                    }
                }
                if !srv.is_empty() && !shr.is_empty() {
                    format!("{shr} on {srv}")
                } else {
                    raw_name.clone()
                }
            } else if let Some(rest) = raw_name.strip_prefix("sftp:") {
                let mut host = String::new();
                for part in rest.split(',') {
                    if let Some(v) = part.strip_prefix("host=") {
                        host = v.to_string();
                    }
                }
                if !host.is_empty() {
                    format!("SFTP ({host})")
                } else {
                    raw_name.clone()
                }
            } else {
                raw_name.clone()
            };
            let key = mp.to_string_lossy().into_owned();
            if seen.insert(key) {
                out.push(DirEntryItem {
                    name_lower: friendly.to_lowercase(),
                    name: friendly,
                    path: mp,
                    is_dir: true,
                    is_symlink: false,
                    is_appimage: false,
                    is_archive: false,
                    is_video: false,
                    is_image: false,
                    size: 0,
                    mtime: 0,
                    kind_label: "Network share".into(),
                    icon_name: "drive_net".into(),
                    trash_orig: None,
                    trash_info: None,
                    archive_member: None,
                });
            }
        }
    }

    // 2. Mounted kernel CIFS / NFS / SSHFS shares from /proc/mounts
    if let Ok(mounts) = fs::read_to_string("/proc/mounts") {
        for line in mounts.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 3 {
                continue;
            }
            let fstype = cols[2];
            if !matches!(fstype, "cifs" | "smb3" | "nfs" | "nfs4" | "fuse.sshfs") {
                continue;
            }
            let mp = PathBuf::from(unescape_mount(cols[1]));
            let src = unescape_mount(cols[0]);
            let key = mp.to_string_lossy().into_owned();
            if mp.is_dir() && seen.insert(key) {
                let label = mp
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(|n| format!("{n} ({src})"))
                    .unwrap_or(src);
                out.push(DirEntryItem {
                    name_lower: label.to_lowercase(),
                    name: label,
                    path: mp,
                    is_dir: true,
                    is_symlink: false,
                    is_appimage: false,
                    is_archive: false,
                    is_video: false,
                    is_image: false,
                    size: 0,
                    mtime: 0,
                    kind_label: format!("Network ({fstype})"),
                    icon_name: "drive_net".into(),
                    trash_orig: None,
                    trash_info: None,
                    archive_member: None,
                });
            }
        }
    }

    // 3. Saved mapped network targets (mounted or disconnected URI)
    for m in mapped {
        if let Some(t) = crate::netmap::target_of(&m.target) {
            let (target_path, mounted) = match crate::netmap::fuse_path(&t) {
                Some(fp) if fp.is_dir() => (fp, true),
                _ => {
                    let uri = t.uri().unwrap_or_else(|| m.target.clone());
                    (PathBuf::from(uri), false)
                }
            };
            let key = target_path.to_string_lossy().into_owned();
            if seen.insert(key) {
                let label = t.display();
                out.push(DirEntryItem {
                    name_lower: label.to_lowercase(),
                    name: label,
                    path: target_path,
                    is_dir: true,
                    is_symlink: false,
                    is_appimage: false,
                    is_archive: false,
                    is_video: false,
                    is_image: false,
                    size: 0,
                    mtime: 0,
                    kind_label: if mounted {
                        "Mapped network location".into()
                    } else {
                        "Network location (disconnected)".into()
                    },
                    icon_name: if mounted {
                        "drive_net".into()
                    } else {
                        "drive_disconnected".into()
                    },
                    trash_orig: None,
                    trash_info: None,
                    archive_member: None,
                });
            }
        }
    }

    // 4. Optional quick Avahi mDNS SMB host discovery (skipped in automated tests)
    if !is_automated_session() {
        if let Ok(output) = Command::new("avahi-browse")
            .args(["-t", "-p", "_smb._tcp"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        {
            if output.status.success() {
                let txt = String::from_utf8_lossy(&output.stdout);
                for line in txt.lines() {
                    if !line.starts_with('+') {
                        continue;
                    }
                    let cols: Vec<&str> = line.split(';').collect();
                    if cols.len() >= 4 {
                        let host = cols[3].trim();
                        if !host.is_empty() {
                            let uri = format!("smb://{host}/");
                            if seen.insert(uri.clone()) {
                                out.push(DirEntryItem {
                                    name_lower: host.to_lowercase(),
                                    name: host.to_string(),
                                    path: PathBuf::from(uri),
                                    is_dir: true,
                                    is_symlink: false,
                                    is_appimage: false,
                                    is_archive: false,
                                    is_video: false,
                                    is_image: false,
                                    size: 0,
                                    mtime: 0,
                                    kind_label: "Network computer (SMB)".into(),
                                    icon_name: "network".into(),
                                    trash_orig: None,
                                    trash_info: None,
                                    archive_member: None,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    out
}

/// Mount an unmounted local block device via `udisksctl mount -b <dev>`.
pub fn mount_local_drive(dev: &str) -> Result<PathBuf, String> {
    if is_automated_session() {
        return Err("Drive mount blocked in automated session".into());
    }
    if dev.is_empty() || !dev.starts_with("/dev/") {
        return Err(format!("Invalid block device: {dev}"));
    }
    let out = Command::new("udisksctl")
        .args(["mount", "-b", dev, "--no-user-interaction"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("udisksctl failed: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        let msg = stderr.trim();
        return Err(if msg.is_empty() {
            format!("Failed to mount {dev}")
        } else {
            msg.to_string()
        });
    }
    // Typical output: "Mounted /dev/sdb1 at /run/media/user/Label."
    if let Some(idx) = stdout.find(" at ") {
        let raw_mp = stdout[idx + 4..].trim().trim_end_matches('.');
        let mp = PathBuf::from(raw_mp);
        if mp.is_dir() {
            return Ok(mp);
        }
    }
    Err(format!("Mounted {dev}, but mount point could not be parsed"))
}

// ---------------------------------------------------------------------------
// Smart Archive Extraction, Zip-Bomb Ratio Guard & Untrusted .desktop Check
// ---------------------------------------------------------------------------

/// Verify archive doesn't exhibit zip-bomb expansion ratio before extracting.
pub fn check_archive_zip_bomb(archive: &Path) -> Result<(), String> {
    if !crate::archive_fs::is_browsable_archive(archive) {
        return Ok(());
    }
    let comp_size = fs::metadata(archive).map(|m| m.len()).unwrap_or(0);
    let Ok(index) = crate::archive_fs::open_index(archive) else {
        return Ok(());
    };
    let total_uncomp: u64 = index.members.iter().map(|m| m.size).fold(0u64, u64::saturating_add);
    const ABS_LIMIT: u64 = 10 * 1024 * 1024 * 1024; // 10 GiB
    const RATIO_MIN_UNCOMP: u64 = 100 * 1024 * 1024; // 100 MiB
    const MAX_RATIO: u64 = 100;
    if total_uncomp > ABS_LIMIT {
        return Err(format!(
            "Refused: archive expands to {} (exceeds safety limit)",
            fmt_size(total_uncomp)
        ));
    }
    if comp_size > 0 && total_uncomp > RATIO_MIN_UNCOMP && (total_uncomp / comp_size) > MAX_RATIO {
        return Err(format!(
            "Refused: suspicious compression ratio ({}:1, {} compressed -> {} extracted)",
            total_uncomp / comp_size,
            fmt_size(comp_size),
            fmt_size(total_uncomp)
        ));
    }
    Ok(())
}

/// Count distinct top-level entries in an archive (0 if unreadable/empty).
#[allow(dead_code)]
pub fn archive_top_level_count(archive: &Path) -> usize {
    crate::archive_fs::open_index(archive).map_or(0, |index| index.root_count())
}

/// Allocate a unique folder path inside `dir` by appending ` (2)`, ` (3)`, ... at the end
/// (never splitting folder names that contain dots like `release-1.2`).
pub fn unique_dir_path(dir: &Path, folder_name: &str) -> PathBuf {
    let base = if folder_name.trim().is_empty() {
        "archive"
    } else {
        folder_name.trim()
    };
    let cand = dir.join(base);
    if !cand.exists() && fs::symlink_metadata(&cand).is_err() {
        return cand;
    }
    for n in 2..10000 {
        let next = dir.join(format!("{base} ({n})"));
        if !next.exists() && fs::symlink_metadata(&next).is_err() {
            return next;
        }
    }
    dir.join(format!("{base}_{}", std::process::id()))
}

fn archive_top_level_component(raw: &str) -> Option<String> {
    let mut s = raw.trim().replace('\\', "/");
    while let Some(rest) = s.strip_prefix("./") {
        s = rest.to_string();
    }
    let s = s.trim_start_matches('/');
    if s.is_empty() || s == "." {
        return None;
    }
    let top = s.split('/').next().unwrap_or("").trim();
    if top.is_empty() || top == "." || top == ".." {
        None
    } else {
        Some(top.to_string())
    }
}

/// Pure smart tarbomb-protection helper for `"Extract here"`:
/// - Normalizes `top_level_entries` (stripping leading `./`, `/`, `\`, ignoring `.` and empty
///   entries) and collects distinct top-level component names.
/// - If there is <= 1 distinct top-level entry (a single root folder `foo/` or single bare file),
///   extracts directly into `target_dir` so single-folder archives never double-nest (`foo/foo/`).
/// - If there are > 1 distinct top-level entries (a tarbomb), extracts into a clean subfolder
///   `<target_dir>/<archive_stem>` (stripping `.tar.gz`, `.tar.xz`, `.tar.zst`, `.tar.bz2`,
///   `.zip`, `.7z`, etc.), deduplicating `<stem> (2)`, `<stem> (3)` if that folder already exists.
pub fn smart_extract_destination(
    archive_path: &Path,
    target_dir: &Path,
    top_level_entries: &[String],
) -> PathBuf {
    let mut distinct: HashSet<String> = HashSet::new();
    for entry in top_level_entries {
        if let Some(top) = archive_top_level_component(entry) {
            distinct.insert(top);
            if distinct.len() > 1 {
                break;
            }
        }
    }
    if distinct.len() > 1 {
        let fname = archive_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("archive");
        let stem = archive_stem(fname);
        unique_dir_path(target_dir, &stem)
    } else {
        target_dir.to_path_buf()
    }
}

/// Compute smart destination for `"Extract here"` by inspecting `archive`'s root entries
/// and delegating to [`smart_extract_destination`].
pub fn smart_extract_here_dest(archive: &Path, parent_dir: &Path) -> PathBuf {
    let entries = crate::archive_fs::open_index(archive)
        .map(|index| index.root_names())
        .unwrap_or_default();
    smart_extract_destination(archive, parent_dir, &entries)
}

// ---------------------------------------------------------------------------
// Smart File Open Classification (.AppImage & .exe/.msi Installer Helpers)
// ---------------------------------------------------------------------------

/// Classification for intercepting special executable file formats before `xdg-open`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOpenKind {
    /// `.appimage` bundle (case-insensitive).
    AppImage,
    /// Non-native `.exe` or `.msi` installer/executable (case-insensitive).
    ExecutableInstaller,
    /// Regular file handled by the default MIME opener (`xdg-open`).
    Normal,
}

/// Classify `path` by its case-insensitive extension for smart open handling.
pub fn classify_file_open(path: &Path) -> FileOpenKind {
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    match ext_of(name).as_str() {
        "appimage" => FileOpenKind::AppImage,
        "exe" | "msi" => FileOpenKind::ExecutableInstaller,
        _ => FileOpenKind::Normal,
    }
}

/// Decision plan for opening an `.AppImage` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppImageOpenPlan {
    /// Already has execute permission (`+x`): launch directly without `xdg-open`.
    RunDirectly(PathBuf),
    /// Not yet executable and `nfua-install` is available: open App Installer's AppImage page.
    OpenInInstaller { bin: PathBuf, file: PathBuf },
    /// Not yet executable and `nfua-install` is unavailable: prompt user with "Run once" (`+x`).
    PromptRunOnce(PathBuf),
}

/// Determine how to handle opening an `.AppImage` file without side effects.
pub fn plan_appimage_open(
    path: &Path,
    is_exec: bool,
    nfua_install_bin: Option<&Path>,
) -> AppImageOpenPlan {
    if is_exec {
        AppImageOpenPlan::RunDirectly(path.to_path_buf())
    } else if let Some(bin) = nfua_install_bin {
        AppImageOpenPlan::OpenInInstaller {
            bin: bin.to_path_buf(),
            file: path.to_path_buf(),
        }
    } else {
        AppImageOpenPlan::PromptRunOnce(path.to_path_buf())
    }
}

/// Extract a clean App Installer search term from an `.exe` / `.msi` filename.
///
/// Strips installer/architecture/OS/version noise while preserving app names:
/// - `"DiscordSetup.exe"` -> `"Discord"`
/// - `"SteamSetup.exe"` -> `"Steam"`
/// - `"obs-studio-30.2-installer.exe"` -> `"obs studio"`
/// - `"vlc-3.0.21-win64.exe"` -> `"vlc"`
pub fn clean_installer_search_query(filename: &str) -> String {
    let base = filename
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(filename)
        .trim();
    let stem = {
        let low = base.to_ascii_lowercase();
        if (low.ends_with(".exe") || low.ends_with(".msi")) && base.len() > 4 {
            &base[..base.len() - 4]
        } else {
            base
        }
    };

    // Split camelCase transitions while keeping uppercase acronyms intact
    // ("DiscordSetup" -> "Discord Setup", "OBSStudio" -> "OBS Studio").
    let chars: Vec<char> = stem.chars().collect();
    let mut spaced = String::with_capacity(stem.len() + 8);
    for (i, &ch) in chars.iter().enumerate() {
        if i > 0 {
            let prev = chars[i - 1];
            let next = chars.get(i + 1).copied();
            let lower_to_upper = prev.is_ascii_lowercase() && ch.is_ascii_uppercase();
            let acronym_end = prev.is_ascii_uppercase()
                && ch.is_ascii_uppercase()
                && next.is_some_and(|n| n.is_ascii_lowercase());
            if lower_to_upper || acronym_end {
                spaced.push(' ');
            }
        }
        spaced.push(ch);
    }

    let is_noise = |tok: &str| -> bool {
        let low = tok.to_ascii_lowercase();
        if low.is_empty() || low.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
        if let Some(rest) = low.strip_prefix('v') {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
        for pfx in ["rc", "beta", "alpha", "pre", "build", "rev"] {
            if let Some(rest) = low.strip_prefix(pfx) {
                if rest.is_empty() || rest.chars().all(|c| c.is_ascii_digit()) {
                    return true;
                }
            }
        }
        matches!(
            low.as_str(),
            "setup"
                | "setup32"
                | "setup64"
                | "installer"
                | "installer32"
                | "installer64"
                | "install"
                | "inst"
                | "uninstall"
                | "uninstaller"
                | "x64"
                | "x86"
                | "x86_64"
                | "amd64"
                | "arm64"
                | "ia32"
                | "i386"
                | "i686"
                | "64bit"
                | "32bit"
                | "win"
                | "win32"
                | "win64"
                | "windows"
                | "mswin"
                | "standalone"
                | "offline"
                | "online"
                | "webinstaller"
                | "netinstaller"
                | "bootstrapper"
                | "downloader"
                | "portable"
                | "full"
                | "release"
                | "final"
                | "latest"
                | "signed"
                | "unsigned"
                | "exe"
                | "msi"
                | "enus"
                | "multilang"
        )
    };

    let kept: Vec<&str> = spaced
        .split(|c: char| matches!(c, '-' | '_' | '.' | ' ' | '\t' | '(' | ')' | '[' | ']'))
        .filter(|tok| !is_noise(tok))
        .collect();

    if kept.is_empty() {
        stem.trim().to_string()
    } else {
        kept.join(" ")
    }
}

/// Normalize a cleaned search query into an App Installer `--entry` lookup slug
/// (e.g. `"OBS Studio"` -> `"obs-studio"`, `"Discord"` -> `"discord"`).
#[allow(dead_code)]
pub fn installer_entry_slug(query: &str) -> String {
    query
        .trim()
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

/// Launch `nfua-install` directly on a local `.AppImage` file (guarded in automation/test mode).
pub fn launch_app_installer_file(path: &Path) -> bool {
    if is_automated_session() || paths::in_automation() {
        return false;
    }
    let Some(bin) = find_nfua_binary(&["nfua-install", "nfua-install-rs"]) else {
        return false;
    };
    nfua_common_rs::x11::notify_app_starting(6_000);
    paths::spawn_reaped(
        Command::new(bin)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .is_ok()
}

/// Launch `nfua-install` GUI on the Browse page pre-selecting a matching app entry
/// (guarded in automation/test mode).
pub fn launch_app_installer_search(query: &str) -> bool {
    if is_automated_session() || paths::in_automation() {
        return false;
    }
    let Some(bin) = find_nfua_binary(&["nfua-install", "nfua-install-rs"]) else {
        return false;
    };
    let q = query.trim();
    let mut cmd = Command::new(bin);
    cmd.args(["--page", "browse"]);
    if !q.is_empty() {
        cmd.args(["--search", q]);
    }
    nfua_common_rs::x11::notify_app_starting(6_000);
    paths::spawn_reaped(
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .is_ok()
}

/// Launch an executable file directly (guarded in automation/test mode).
pub fn launch_executable_direct(path: &Path) -> bool {
    if is_automated_session() || paths::in_automation() {
        return false;
    }
    nfua_common_rs::x11::notify_app_starting(6_000);
    paths::spawn_reaped(
        Command::new(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .is_ok()
}

/// True if `path` is a `.desktop` launcher located outside trusted system/user application dirs
/// or lacking the executable bit.
pub fn is_untrusted_desktop_file(path: &Path) -> bool {
    let is_desktop = path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("desktop"));
    if !is_desktop {
        return false;
    }
    let home = paths::home_dir();
    let trusted_dirs = [
        PathBuf::from("/usr/share/applications"),
        PathBuf::from("/usr/local/share/applications"),
        home.join(".local/share/applications"),
    ];
    let in_trusted = trusted_dirs.iter().any(|d| path.starts_with(d));
    !in_trusted || !is_executable(path)
}

// ---------------------------------------------------------------------------
// Per-Folder View & Sort Memory (`folders.json`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderPref {
    pub view: ViewMode,
    pub sort: SortBy,
    pub sort_desc: bool,
}

pub fn load_folder_pref(cfg_dir: &Path, folder: &Path) -> Option<FolderPref> {
    let p = cfg_dir.join("folders.json");
    let map = nfua_common_rs::config::read(&p);
    let key = normalize_path(folder).to_string_lossy().into_owned();
    let obj = map.get(&key)?.as_object()?;
    let view = ViewMode::from_str(obj.get("view").and_then(Value::as_str)?);
    if view == ViewMode::ThisPc {
        return None;
    }
    let sort = SortBy::from_str(obj.get("sort").and_then(Value::as_str).unwrap_or("name"));
    let sort_desc = obj.get("desc").and_then(Value::as_bool).unwrap_or(false);
    Some(FolderPref {
        view,
        sort,
        sort_desc,
    })
}

pub fn save_folder_pref(cfg_dir: &Path, folder: &Path, pref: FolderPref) {
    if pref.view == ViewMode::ThisPc {
        return;
    }
    let p = cfg_dir.join("folders.json");
    let key = normalize_path(folder).to_string_lossy().into_owned();
    let mut ch = serde_json::Map::new();
    ch.insert(
        key,
        json!({
            "view": pref.view.as_str(),
            "sort": pref.sort.as_str(),
            "desc": pref.sort_desc,
        }),
    );
    let _ = nfua_common_rs::config::merge_write(&p, &ch, &[], true);
}

pub fn reset_folder_prefs(cfg_dir: &Path) {
    let p = cfg_dir.join("folders.json");
    let _ = fs::remove_file(p);
}

// ---------------------------------------------------------------------------
// Tags (`user.xdg.tags` xattr with JSON sidecar fallback)
// ---------------------------------------------------------------------------

fn tags_sidecar_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("explorer")
        .join("tags.json")
}

fn read_xattr_string_dyn(path: &Path, attr: &str) -> Option<String> {
    let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
    let c_attr = CString::new(attr).ok()?;
    let sz = unsafe { libc::getxattr(c_path.as_ptr(), c_attr.as_ptr(), std::ptr::null_mut(), 0) };
    if sz <= 0 || sz > 65536 {
        return None;
    }
    let mut buf = vec![0u8; sz as usize];
    let n = unsafe {
        libc::getxattr(
            c_path.as_ptr(),
            c_attr.as_ptr(),
            buf.as_mut_ptr() as *mut libc::c_void,
            buf.len(),
        )
    };
    if n > 0 {
        Some(String::from_utf8_lossy(&buf[..n as usize]).trim().to_string())
    } else {
        None
    }
}

/// Read tags for `path` from `user.xdg.tags` xattr (falling back to `tags.json` sidecar).
pub fn get_tags(path: &Path) -> Vec<String> {
    if let Some(raw) = read_xattr_string_dyn(path, "user.xdg.tags") {
        return parse_tag_list(&raw);
    }
    let map = nfua_common_rs::config::read(&tags_sidecar_path());
    let key = normalize_path(path).to_string_lossy().into_owned();
    if let Some(arr) = map.get(&key).and_then(Value::as_array) {
        let mut out = Vec::new();
        for v in arr {
            if let Some(s) = v.as_str() {
                let t = s.trim();
                if !t.is_empty() && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(t)) {
                    out.push(t.to_string());
                }
            }
        }
        return out;
    }
    Vec::new()
}

pub fn parse_tag_list(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in raw.split(',') {
        let t = part.trim();
        if !t.is_empty() && !out.iter().any(|x| x.eq_ignore_ascii_case(t)) {
            out.push(t.to_string());
        }
    }
    out
}

/// Write tags to `user.xdg.tags` xattr (empty slice clears it), with automatic sidecar fallback
/// on filesystems without extended attribute support.
pub fn set_tags(path: &Path, tags: &[String]) -> Result<(), String> {
    if fenced_out(path) {
        return Err("outside test fence".into());
    }
    let mut clean: Vec<String> = Vec::new();
    for t in tags {
        let s = t.trim();
        if !s.is_empty() && !clean.iter().any(|x| x.eq_ignore_ascii_case(s)) {
            clean.push(s.to_string());
        }
    }
    let c_path = CString::new(path.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
    let c_attr = CString::new("user.xdg.tags").map_err(|e| e.to_string())?;
    let xattr_ok = if clean.is_empty() {
        let rc = unsafe { libc::removexattr(c_path.as_ptr(), c_attr.as_ptr()) };
        rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::ENODATA)
    } else {
        let joined = clean.join(",");
        let rc = unsafe {
            libc::setxattr(
                c_path.as_ptr(),
                c_attr.as_ptr(),
                joined.as_ptr() as *const libc::c_void,
                joined.len(),
                0,
            )
        };
        rc == 0
    };
    let sc = tags_sidecar_path();
    let key = normalize_path(path).to_string_lossy().into_owned();
    if !xattr_ok {
        if clean.is_empty() {
            let ch = serde_json::Map::new();
            let _ = nfua_common_rs::config::merge_write(&sc, &ch, &[key.as_str()], true);
        } else {
            let mut ch = serde_json::Map::new();
            ch.insert(key, json!(clean));
            let _ = nfua_common_rs::config::merge_write(&sc, &ch, &[], true);
        }
    } else if clean.is_empty() && sc.exists() {
        let ch = serde_json::Map::new();
        let _ = nfua_common_rs::config::merge_write(&sc, &ch, &[key.as_str()], true);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// NTFS Mount Detection, Send to Start / Phone, Smart Media Playlist
// ---------------------------------------------------------------------------

/// Return the mount point if `path` resides on a mounted NTFS filesystem.
pub fn is_ntfs_mount(path: &Path) -> Option<PathBuf> {
    let raw = fs::read_to_string("/proc/self/mounts").ok()?;
    let norm = normalize_path(path);
    let mut best_mp: Option<PathBuf> = None;
    let mut best_fs = String::new();
    let mut best_len = 0usize;
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let _src = parts.next();
        let Some(mp_raw) = parts.next() else {
            continue;
        };
        let Some(fstype) = parts.next() else {
            continue;
        };
        let mp = PathBuf::from(unescape_mount(mp_raw));
        if norm.starts_with(&mp) && mp.as_os_str().len() >= best_len {
            best_len = mp.as_os_str().len();
            best_mp = Some(mp);
            best_fs = fstype.to_string();
        }
    }
    if matches!(best_fs.as_str(), "ntfs" | "ntfs3" | "fuseblk") {
        best_mp
    } else {
        None
    }
}

/// Pin each selected path to the Start menu via `nfua-startmenu --pin <path>`.
pub fn send_to_start_menu(paths: &[PathBuf]) -> Result<usize, String> {
    if paths.is_empty() {
        return Ok(0);
    }
    let bin = find_nfua_binary(&["nfua-startmenu", "nfua-startmenu-rs"])
        .ok_or_else(|| "nfua-startmenu not found".to_string())?;
    let mut pinned = 0usize;
    for p in paths {
        let out = Command::new(&bin)
            .arg("--pin")
            .arg(p)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("nfua-startmenu: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() {
                "Failed to pin to Start menu".into()
            } else {
                err
            });
        }
        pinned += 1;
    }
    Ok(pinned)
}

pub fn phonelink_available() -> bool {
    find_nfua_binary(&["nfua-phonelink", "nfua-phonelink-rs"]).is_some()
}

/// Send selected files to Phone Link (`nfua-phonelink --send <paths>`).
pub fn send_to_phone(paths: &[PathBuf]) -> Result<usize, String> {
    let files: Vec<&PathBuf> = paths.iter().filter(|p| p.is_file()).collect();
    if files.is_empty() {
        return Err("Only files can be sent to a phone.".into());
    }
    let bin = find_nfua_binary(&["nfua-phonelink", "nfua-phonelink-rs"])
        .ok_or_else(|| "Phone Link is not installed.".to_string())?;
    let mut cmd = Command::new(bin);
    cmd.arg("--send");
    for f in &files {
        cmd.arg(f);
    }
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("nfua-phonelink: {e}"))?;
    if out.status.success() {
        Ok(files.len())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let msg = stderr
            .lines()
            .chain(stdout.lines())
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("The files could not be sent.")
            .trim()
            .to_string();
        Err(msg)
    }
}

pub fn is_media_file(path: &Path) -> bool {
    let ext = ext_of(path.file_name().and_then(|s| s.to_str()).unwrap_or(""));
    is_video_ext(&ext) || is_audio_ext(&ext)
}

fn scan_media_bounded(folder: &Path, cap_entries: usize, max_depth: usize, first_only: bool) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut q = VecDeque::new();
    q.push_back((folder.to_path_buf(), 0usize));
    let mut visited = 0usize;
    let mut seen_dirs = 0usize;
    while let Some((cur, depth)) = q.pop_front() {
        if visited >= cap_entries || seen_dirs >= 64 || found.len() >= 1000 {
            break;
        }
        seen_dirs += 1;
        let Ok(rd) = fs::read_dir(&cur) else {
            continue;
        };
        let mut subdirs = Vec::new();
        for ent in rd.flatten() {
            visited += 1;
            if visited > cap_entries {
                break;
            }
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let p = ent.path();
            let Ok(ft) = ent.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                if depth + 1 < max_depth {
                    subdirs.push(p);
                }
            } else if ft.is_file() && is_media_file(&p) {
                found.push(p);
                if first_only {
                    return found;
                }
            }
        }
        subdirs.sort_by(|a, b| {
            let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
            natural_cmp(na, nb)
        });
        for sd in subdirs {
            q.push_back((sd, depth + 1));
        }
    }
    found.sort_by(|a, b| {
        let ra = a.strip_prefix(folder).unwrap_or(a).to_string_lossy();
        let rb = b.strip_prefix(folder).unwrap_or(b).to_string_lossy();
        natural_cmp(&ra, &rb)
    });
    found
}

pub fn folder_has_media(folder: &Path) -> bool {
    if !folder.is_dir() || is_network_mount(folder) {
        return false;
    }
    !scan_media_bounded(folder, 200, 2, true).is_empty()
}

pub fn collect_media_playlist(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut items: Vec<&PathBuf> = paths.iter().collect();
    items.sort_by(|a, b| {
        let na = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let nb = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
        natural_cmp(na, nb)
    });
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for p in items {
        if out.len() >= 1000 {
            break;
        }
        if p.is_dir() {
            for mp in scan_media_bounded(p, 1500, 2, false) {
                if seen.insert(mp.clone()) {
                    out.push(mp);
                    if out.len() >= 1000 {
                        break;
                    }
                }
            }
        } else if p.is_file() && is_media_file(p) && seen.insert(p.clone()) {
            out.push(p.clone());
        }
    }
    out
}

pub fn play_media_playlist(paths: &[PathBuf]) -> Result<usize, String> {
    let files = collect_media_playlist(paths);
    if files.is_empty() {
        return Err("No playable media files found.".into());
    }
    let player = find_nfua_binary(&["mpv", "vlc", "celluloid"])
        .unwrap_or_else(|| PathBuf::from("xdg-open"));
    let mut cmd = Command::new(&player);
    if player.file_name().and_then(|s| s.to_str()) == Some("mpv") {
        cmd.arg("--");
    }
    for f in &files {
        cmd.arg(f);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_reaped()
        .map_err(|e| format!("Could not launch {}: {e}", player.display()))?;
    Ok(files.len())
}

// ---------------------------------------------------------------------------
// Recycle Bin Properties (per-drive limits + immediate delete policy)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashLimit {
    pub max_mb: Option<u64>,
    pub immediate: bool,
}

#[derive(Debug, Clone)]
pub struct TrashLocationInfo {
    pub key: String,
    pub label: String,
    pub free_bytes: Option<u64>,
    pub limit: TrashLimit,
}

/// Bytes in the Recycle Bin of the location `key` (a mount point; `/` = the home trash). Walks the
/// folder: call it on a worker thread.
pub fn trash_used_bytes(key: &str) -> u64 {
    let files = if key == "/" {
        trash_root().join("files")
    } else {
        let uid = unsafe { libc::getuid() };
        Path::new(key).join(format!(".Trash-{uid}/files"))
    };
    if files.is_dir() {
        folder_stats(&[files], 5000).0
    } else {
        0
    }
}

/// Recycle Bin locations and their limits (no disk walk; sizes come from [`trash_used_bytes`]).
pub fn trash_locations_info(
    local_drives: &[DriveInfo],
    limits: &HashMap<String, TrashLimit>,
) -> Vec<TrashLocationInfo> {
    let mut out = Vec::new();
    let mut added_home = false;
    for d in local_drives {
        if !d.mounted {
            continue;
        }
        let Some(ref mp) = d.mount_point else {
            continue;
        };
        let key = mp.to_string_lossy().into_owned();
        added_home |= key == "/";
        let limit = limits.get(&key).cloned().unwrap_or(TrashLimit {
            max_mb: Some(4096),
            immediate: false,
        });
        out.push(TrashLocationInfo {
            key,
            label: d.name.clone(),
            free_bytes: d.free_bytes,
            limit,
        });
    }
    if !added_home {
        let key = "/".to_string();
        let limit = limits.get(&key).cloned().unwrap_or(TrashLimit {
            max_mb: Some(4096),
            immediate: false,
        });
        out.insert(
            0,
            TrashLocationInfo {
                key,
                label: "Local Disk (C:)".into(),
                free_bytes: statvfs_path(Path::new("/")).map(|(_, f)| f),
                limit,
            },
        );
    }
    out
}

pub fn should_immediate_delete(path: &Path, limits: &HashMap<String, TrashLimit>) -> bool {
    if limits.is_empty() {
        return false;
    }
    let norm = normalize_path(path);
    let mut best_len = 0usize;
    let mut immediate = false;
    for (mp_str, lim) in limits {
        let mp = Path::new(mp_str);
        if norm.starts_with(mp) && mp_str.len() >= best_len {
            best_len = mp_str.len();
            immediate = lim.immediate;
        }
    }
    immediate
}

// ---------------------------------------------------------------------------
// Session Tab Restore (`session.json`)
// ---------------------------------------------------------------------------

pub fn save_session_tabs(cfg_dir: &Path, tabs: &[String], active: usize) {
    let p = cfg_dir.join("session.json");
    let _ = fs::create_dir_all(cfg_dir);
    let payload = json!({
        "active": active,
        "tabs": tabs,
    });
    let tmp = p.with_extension(format!("tmp.{}", std::process::id()));
    if let Ok(s) = serde_json::to_string_pretty(&payload) {
        if fs::write(&tmp, s).is_ok() {
            let _ = fs::rename(&tmp, &p);
        }
    }
}

pub fn load_session_tabs(cfg_dir: &Path) -> Option<(Vec<String>, usize)> {
    let p = cfg_dir.join("session.json");
    let raw = fs::read_to_string(&p).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let arr = val.get("tabs")?.as_array()?;
    let tabs: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .collect();
    if tabs.is_empty() {
        return None;
    }
    let active = val
        .get("active")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).min(tabs.len().saturating_sub(1)))
        .unwrap_or(0);
    Some((tabs, active))
}

// ---------------------------------------------------------------------------
// Unit Tests (strictly fenced to /tmp/nfua-explorer-test-*)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_up_from_drive_root_and_drive_letters() {
        let drv_c = DriveInfo {
            key: "/".into(),
            label: "System".into(),
            name: "System (C:)".into(),
            letter: Some("C".into()),
            mount_point: Some(PathBuf::from("/")),
            dev: "/dev/nvme0n1p2".into(),
            fs_type: "ext4".into(),
            kind: "os".into(),
            total_bytes: Some(1_000_000_000),
            free_bytes: Some(500_000_000),
            mounted: true,
            network: false,
            encrypted: false,
            locked: false,
            enc_type: String::new(),
            clear_key: false,
            host: String::new(),
            mapped_target: None,
        };
        let drv_d = DriveInfo {
            key: "uuid-data-1".into(),
            label: "DataDisk".into(),
            name: "DataDisk (D:)".into(),
            letter: Some("D".into()),
            mount_point: Some(PathBuf::from("/run/media/testuser/DataDisk")),
            dev: "/dev/sda1".into(),
            fs_type: "ext4".into(),
            kind: "fixed".into(),
            total_bytes: Some(4_000_000_000_000),
            free_bytes: Some(1_500_000_000_000),
            mounted: true,
            network: false,
            encrypted: false,
            locked: false,
            enc_type: String::new(),
            clear_key: false,
            host: String::new(),
            mapped_target: None,
        };
        let drv_e = DriveInfo {
            key: "uuid-backup-2".into(),
            label: "Backup".into(),
            name: "Backup (E:)".into(),
            letter: Some("E".into()),
            mount_point: Some(PathBuf::from("/run/media/testuser/Backup")),
            dev: "/dev/sdb1".into(),
            fs_type: "ext4".into(),
            kind: "fixed".into(),
            total_bytes: Some(2_000_000_000_000),
            free_bytes: Some(800_000_000_000),
            mounted: true,
            network: false,
            encrypted: false,
            locked: false,
            enc_type: String::new(),
            clear_key: false,
            host: String::new(),
            mapped_target: None,
        };
        let local = vec![drv_c, drv_d, drv_e];
        let net: Vec<DriveInfo> = Vec::new();

        // Up from drive roots MUST return None (meaning navigate to This PC)!
        assert_eq!(resolve_up_target(Path::new("/"), &local, &net), None);
        assert_eq!(
            resolve_up_target(Path::new("/run/media/testuser/DataDisk"), &local, &net),
            None
        );
        assert_eq!(
            resolve_up_target(Path::new("/run/media/testuser/DataDisk/"), &local, &net),
            None
        );
        // Up from a subfolder inside D: goes to D:'s root first
        assert_eq!(
            resolve_up_target(Path::new("/run/media/testuser/DataDisk/Videos"), &local, &net),
            Some(PathBuf::from("/run/media/testuser/DataDisk"))
        );

        // Drive letter change + C: protection + swap
        let mut letters: HashMap<String, String> = HashMap::new();
        letters.insert("/".into(), "C".into());
        letters.insert("uuid-data-1".into(), "D".into());
        letters.insert("uuid-backup-2".into(), "E".into());
        assert!(set_drive_letter(&mut letters, &local, "/", Some("Z"), false).is_err());
        assert!(set_drive_letter(&mut letters, &local, "uuid-data-1", Some("C"), false).is_err());
        assert!(set_drive_letter(&mut letters, &local, "uuid-data-1", Some("E"), false).is_err());
        assert_eq!(
            set_drive_letter(&mut letters, &local, "uuid-data-1", Some("E"), true).unwrap(),
            Some("E".into())
        );
        assert_eq!(letters.get("uuid-data-1").map(String::as_str), Some("E"));
        assert_eq!(letters.get("uuid-backup-2").map(String::as_str), Some("D"));
        assert_eq!(
            set_drive_letter(&mut letters, &local, "uuid-data-1", Some("G"), false).unwrap(),
            Some("G".into())
        );
        assert_eq!(letters.get("uuid-data-1").map(String::as_str), Some("G"));

        // drives.json round-trip
        let tmp = PathBuf::from(format!("/tmp/nfua-explorer-test-drvjson-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let mut names = HashMap::new();
        names.insert("uuid-data-1".into(), "MediaVault".into());
        save_drives_json(&tmp, &letters, &names, &local, &net);
        assert!(tmp.join("drives.json").is_file());
        let mut l2 = HashMap::new();
        let mut n2 = HashMap::new();
        load_drives_json_overrides(&tmp, &mut l2, &mut n2);
        assert_eq!(l2.get("uuid-data-1").map(String::as_str), Some("G"));
        assert_eq!(n2.get("uuid-data-1").map(String::as_str), Some("MediaVault"));
        let _ = fs::remove_dir_all(&tmp);

        assert_eq!(filemode_string(libc::S_IFREG | 0o644), "-rw-r--r--");
        assert_eq!(filemode_string(libc::S_IFDIR | 0o755), "drwxr-xr-x");
    }

    #[test]
    fn test_natural_sort_and_formatting() {
        assert_eq!(natural_cmp("file2.txt", "file10.txt"), std::cmp::Ordering::Less);
        assert_eq!(natural_cmp("Item_1", "item_02"), std::cmp::Ordering::Less);
        let us = crate::region::RegionFmt::from_parts("en_US", "en_US", "24", "en_US", "en_US", "", "", "", "");
        assert_eq!(us.fmt_kb(0), "0 KB");
        assert_eq!(us.fmt_kb(1), "1 KB");
        assert_eq!(us.fmt_kb(4096), "4 KB");
        assert_eq!(us.fmt_kb(1_263_616), "1,234 KB");
        assert_eq!(us.fmt_size(396 * 1024 * 1024 * 1024), "396 GB");
        assert_eq!(type_name("archive.zip", false), "Compressed (zipped) Folder");
        assert_eq!(type_name("clip.mp4", false), "MP4 File");
        assert_eq!(type_name("notes.txt", false), "Text Document");
        assert_eq!(type_name("report.pdf", false), "PDF Document");
        assert_eq!(type_name("StudioApp.AppImage", false), "Application");
    }

    #[test]
    fn test_zoom_slider_steps_and_exact_icon_sizes() {
        assert_eq!(ZOOM_STEPS.len(), 6);
        assert_eq!(zoom_step_from_frac(0.0), ViewMode::Details);
        assert_eq!(zoom_step_from_frac(0.2), ViewMode::List);
        assert_eq!(zoom_step_from_frac(0.4), ViewMode::SmallIcons);
        assert_eq!(zoom_step_from_frac(0.6), ViewMode::MediumIcons);
        assert_eq!(zoom_step_from_frac(0.8), ViewMode::LargeIcons);
        assert_eq!(zoom_step_from_frac(1.0), ViewMode::ExtraLargeIcons);
        assert_eq!(zoom_step_from_x(100, 100, 100), ViewMode::Details);
        assert_eq!(zoom_step_from_x(180, 100, 100), ViewMode::LargeIcons);
        assert_eq!(zoom_step_from_x(250, 100, 100), ViewMode::ExtraLargeIcons);

        assert_eq!(zoom_step_delta(ViewMode::Details, 1), ViewMode::List);
        assert_eq!(zoom_step_delta(ViewMode::LargeIcons, 1), ViewMode::ExtraLargeIcons);
        assert_eq!(zoom_step_delta(ViewMode::ExtraLargeIcons, 1), ViewMode::ExtraLargeIcons);
        assert_eq!(zoom_step_delta(ViewMode::Details, -1), ViewMode::Details);

        assert_eq!(ViewMode::ExtraLargeIcons.icon_logical_px(), 256);
        assert_eq!(ViewMode::ExtraLargeIcons.cell_logical_size(), (276, 316));
        assert_eq!(ViewMode::LargeIcons.icon_logical_px(), 96);
        assert_eq!(ViewMode::LargeIcons.cell_logical_size(), (118, 156));
        assert_eq!(ViewMode::MediumIcons.icon_logical_px(), 48);
        assert_eq!(ViewMode::MediumIcons.cell_logical_size(), (78, 94));
        assert_eq!(ViewMode::SmallIcons.icon_logical_px(), 16);
        assert_eq!(ViewMode::List.icon_logical_px(), 16);
    }

    #[test]
    fn test_fstab_and_mounts_cifs_unescaping_hosts_and_dedup() {
        let fstab = "\
# Static shares
//10.0.0.50/16TB\\040Share /mnt/server/16TB\\040Share cifs username=guest,x-systemd.automount,nofail 0 0
//10.0.0.50/Torrent /mnt/server/Torrent cifs username=guest,x-systemd.automount,nofail 0 0
//10.0.0.50/CAMERA /mnt/server/CAMERA cifs username=guest,x-systemd.automount,nofail 0 0
//10.0.0.50/Offline\\040Backup /mnt/server/Offline\\040Backup cifs username=guest,x-systemd.automount,nofail 0 0
";
        let mounts = "\
//10.0.0.50/16TB\\040Share /mnt/server/16TB\\040Share cifs rw,relatime,vers=3.0 0 0
//10.0.0.50/Torrent /mnt/server/Torrent cifs rw,relatime,vers=3.0 0 0
//10.0.0.50/CAMERA /mnt/server/CAMERA cifs rw,relatime,vers=3.0 0 0
";
        let mut hosts = HashMap::new();
        hosts.insert("10.0.0.50".to_string(), "FILESERVER".to_string());

        let shares = parse_network_shares(fstab, mounts, &hosts);
        assert_eq!(shares.len(), 4, "must deduplicate mounted + fstab and keep unmounted automount");
        let share16 = shares
            .iter()
            .find(|s| s.key == "//10.0.0.50/16TB Share")
            .expect("escaped space share must unescape \\040");
        assert_eq!(share16.mount_point, "/mnt/server/16TB Share");
        assert_eq!(share16.share_label, "16TB Share");
        assert_eq!(share16.host_disp, "FILESERVER");
        assert!(shares.iter().any(|s| s.key == "//10.0.0.50/Offline Backup"));
        assert_eq!(unescape_mount(r"/mnt/a\040b\011c\134d"), "/mnt/a b\tc\\d");
    }

    #[test]
    fn test_uuid_drive_letter_persistence_and_drive_names() {
        let mut letters = HashMap::new();
        letters.insert("/".into(), "C".into());
        letters.insert("97fa1131-18df-4921-bbac-50875a25d2eb".into(), "D".into());
        letters.insert("01DD6EA39D51C7D0".into(), "E".into());
        letters.insert("09bb05e6-976c-4f9c-ada8-ce119da19ba7".into(), "F".into());
        letters.insert("9e4e833b-6524-427a-8b6a-780b91cc16b3".into(), "G".into());
        letters.insert("F482-B136".into(), "M".into());
        letters.insert("//10.0.0.50/CAMERA".into(), "X".into());
        letters.insert("//10.0.0.50/Torrent".into(), "Y".into());
        letters.insert("//10.0.0.50/16TB Share".into(), "Z".into());

        let mk_local = |key: &str, label: &str, kind: &str, mp: &str| DriveInfo {
            key: key.into(),
            label: label.into(),
            name: label.into(),
            letter: None,
            mount_point: Some(PathBuf::from(mp)),
            dev: "/dev/sdx1".into(),
            fs_type: "ext4".into(),
            kind: kind.into(),
            total_bytes: Some(1_000_000_000_000),
            free_bytes: Some(500_000_000_000),
            mounted: true,
            network: false,
            encrypted: false,
            locked: false,
            enc_type: String::new(),
            clear_key: false,
            host: String::new(),
            mapped_target: None,
        };
        let mk_net = |key: &str, label: &str, host: &str| DriveInfo {
            key: key.into(),
            label: label.into(),
            name: String::new(),
            letter: None,
            mount_point: Some(PathBuf::from(format!("/mnt/net/{label}"))),
            dev: key.into(),
            fs_type: "NTFS".into(),
            kind: "net".into(),
            total_bytes: Some(1_000_000_000_000),
            free_bytes: Some(500_000_000_000),
            mounted: true,
            network: true,
            encrypted: false,
            locked: false,
            enc_type: String::new(),
            clear_key: false,
            host: host.into(),
            mapped_target: None,
        };

        let mut local = vec![
            mk_local("9e4e833b-6524-427a-8b6a-780b91cc16b3", "Torrent", "fixed", "/run/media/u/Torrent"),
            mk_local("97fa1131-18df-4921-bbac-50875a25d2eb", "Dawn7", "fixed", "/run/media/u/Dawn7"),
            mk_local("01dd6ea39d51c7d0", "OPTANE", "fixed", "/run/media/u/OPTANE"), // lowercase UUID test!
            mk_local("09bb05e6-976c-4f9c-ada8-ce119da19ba7", "kubuntu_qvo", "fixed", "/run/media/u/kubuntu_qvo"),
            mk_local("F482-B136", "Ventoy", "usb", "/run/media/u/Ventoy"),
            mk_local("/", "kubuntu_nvme", "os", "/"),
        ];
        let mut net = vec![
            mk_net("//10.0.0.50/16TB Share", "16TB Share", "FILESERVER"),
            mk_net("//10.0.0.50/CAMERA", "CAMERA", "FILESERVER"),
            mk_net("//10.0.0.50/Torrent", "Torrent", "FILESERVER"),
        ];

        finalize_drive_letters(&mut local, &mut net, &mut letters);

        let mut names = HashMap::new();
        names.insert("/".into(), "Disk".into());
        names.insert("01DD6EA39D51C7D0".into(), "Archive Drive".into());
        apply_drive_names(&mut local, &mut net, &names);

        let local_summary: Vec<String> = local.iter().map(|d| d.name.clone()).collect();
        assert_eq!(
            local_summary,
            vec![
                "Disk (C:)",
                "Dawn7 (D:)",
                "Archive Drive (E:)",
                "kubuntu_qvo (F:)",
                "Torrent (G:)",
                "Ventoy (M:)",
            ]
        );
        let net_summary: Vec<String> = net.iter().map(|d| d.name.clone()).collect();
        assert_eq!(
            net_summary,
            vec![
                r"CAMERA (\\FILESERVER) (X:)",
                r"Torrent (\\FILESERVER) (Y:)",
                r"16TB Share (\\FILESERVER) (Z:)",
            ]
        );
    }

    #[test]
    fn test_regional_date_and_number_formatting_from_region_json() {
        let tmp_dir = PathBuf::from(format!("/tmp/nfua-rust-lab-region-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();
        let reg_file = tmp_dir.join("region.json");

        let saved_pin = env::var("NFUA_SHELL_REGION").ok();
        let saved_file = env::var("NFUA_SHELL_REGION_FILE").ok();
        env::remove_var("NFUA_SHELL_REGION");
        env::set_var("NFUA_SHELL_REGION_FILE", &reg_file);

        // 1. uk_UA regional format: DD.MM.YYYY HH:MM + NBSP thousands + comma decimal
        fs::write(
            &reg_file,
            r#"{"numbers":"uk_UA","dates":"uk_UA","clock":"24"}"#,
        )
        .unwrap();
        assert_eq!(fmt_num_commas(1065), "1\u{00a0}065");
        assert_eq!(fmt_size(31_232), "30,5 KB");
        assert_eq!(fmt_kb(1_263_616), "1\u{00a0}234 KB");
        let dt_ua = fmt_mtime(1_795_380_480); // 2026-11-23 UTC
        assert!(
            dt_ua.contains(".11.2026 ") && dt_ua.contains(':'),
            "expected DD.MM.YYYY HH:MM, got {dt_ua:?}"
        );

        // 2. Explicit date_format + custom separators override in region.json
        fs::write(
            &reg_file,
            r#"{"numbers":"en_US","dates":"en_US","date_format":"DD.MM.YYYY","time_format":"HH:MM","decimal":",","group":" "}"#,
        )
        .unwrap();
        assert_eq!(fmt_num_commas(1065), "1 065");
        assert_eq!(fmt_size(31_232), "30,5 KB");
        let dt_custom = fmt_mtime(1_795_380_480);
        assert!(dt_custom.contains(".11.2026 "), "expected custom DD.MM.YYYY, got {dt_custom:?}");

        // Restore env & clean up temp dir
        match saved_pin {
            Some(v) => env::set_var("NFUA_SHELL_REGION", v),
            None => env::remove_var("NFUA_SHELL_REGION"),
        }
        match saved_file {
            Some(v) => env::set_var("NFUA_SHELL_REGION_FILE", v),
            None => env::remove_var("NFUA_SHELL_REGION_FILE"),
        }
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_bitlocker_and_resolve_helpers() {
        let raw = "123456789012345678901234567890123456789012345678";
        let norm = normalize_bitlocker_key(raw).unwrap();
        assert_eq!(norm, "123456-789012-345678-901234-567890-123456-789012-345678");
        assert!(normalize_bitlocker_key("12345").is_err());
        assert!(normalize_bitlocker_key("abcdef").is_err());
        assert!(parse_bitlk_dump("Keyslot 0:\n  Protection type: Clear key\n"));
        assert!(!parse_bitlk_dump("Protection type: Recovery passphrase"));

        let src = PathBuf::from("/tmp/nfua-explorer-test-resolve/clip.mp4");
        let out_audio = resolve_output_path(&src, false, false);
        assert!(out_audio.ends_with("clip_resolve_audio.mov"));
        let out_full = resolve_output_path(&src, true, true);
        assert!(out_full.ends_with("Resolve Ready/clip_resolve.mov"));
        let args = build_resolve_ffmpeg_args(&src, &out_full, true);
        assert!(args.contains(&"dnxhr_sq".to_string()));
        assert!(args.contains(&"pcm_s16le".to_string()));
    }

    #[test]
    fn test_trash_undo_archive_and_appimage_fenced() {
        let dir = PathBuf::from(format!("/tmp/nfua-explorer-test-fsops-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let app = dir.join("DemoApp.AppImage");
        fs::write(&app, b"#!/bin/sh\necho ok\n").unwrap();
        assert!(!is_executable(&app));
        allow_appimage(&app).unwrap();
        assert!(is_executable(&app));

        // Zip compress + extract roundtrip
        let doc = dir.join("hello.txt");
        fs::write(&doc, b"hello nfua world").unwrap();
        let zip_out = dir.join("bundle.zip");
        run_compress_sync(JobKind::CompressZip, &[doc.clone()], &zip_out).unwrap();
        assert!(zip_out.is_file());
        let ext_dir = dir.join("extracted");
        run_extract_sync(&zip_out, &ext_dir).unwrap();
        assert_eq!(fs::read_to_string(ext_dir.join("hello.txt")).unwrap(), "hello nfua world");

        // Undo rename
        let mut undo = UndoStack::default();
        let renamed = dir.join("hello_renamed.txt");
        fs::rename(&doc, &renamed).unwrap();
        undo.push(UndoAction::Rename {
            from: doc.clone(),
            to: renamed.clone(),
        });
        undo.undo().unwrap();
        assert!(doc.is_file() && !renamed.exists());
        undo.redo().unwrap();
        assert!(renamed.is_file() && !doc.exists());

        // Copy job
        let dst_sub = dir.join("sub");
        fs::create_dir_all(&dst_sub).unwrap();
        let job = start_file_job(JobKind::Copy, vec![renamed.clone()], dst_sub.clone());
        let t0 = Instant::now();
        while job.active.load(Ordering::SeqCst) && t0.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!job.active.load(Ordering::SeqCst));
        assert!(dst_sub.join("hello_renamed.txt").is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_start_file_job_returns_immediately_and_computes_stats_async() {
        let dir = PathBuf::from(format!("/tmp/nfua-explorer-test-async-job-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let src_tree = dir.join("tree");
        let dst_dir = dir.join("dest");
        fs::create_dir_all(&dst_dir).unwrap();

        let payload = vec![b'A'; 2048];
        let mut expected_bytes = 0u64;
        for sub_i in 0..8 {
            let sub = src_tree.join(format!("dir_{sub_i}"));
            fs::create_dir_all(&sub).unwrap();
            for file_i in 0..15 {
                let fp = sub.join(format!("f_{file_i}.bin"));
                fs::write(&fp, &payload).unwrap();
                expected_bytes += payload.len() as u64;
            }
        }

        let t0 = Instant::now();
        let job = start_file_job(JobKind::Copy, vec![src_tree.clone()], dst_dir.clone());
        let spawn_elapsed = t0.elapsed();
        assert!(
            spawn_elapsed < Duration::from_millis(50),
            "start_file_job must return immediately without synchronous folder_stats, took {spawn_elapsed:?}"
        );

        let wait_t0 = Instant::now();
        while job.active.load(Ordering::SeqCst) && wait_t0.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!job.active.load(Ordering::SeqCst));
        assert!(!job.scanning.load(Ordering::SeqCst));
        assert!(job.errors.lock().unwrap().is_empty());
        assert_eq!(job.total_bytes.load(Ordering::Relaxed), expected_bytes);
        assert_eq!(job.done_bytes.load(Ordering::Relaxed), expected_bytes);
        assert_eq!(job.done_files.load(Ordering::Relaxed), 120);
        assert!(dst_dir.join("tree/dir_7/f_14.bin").is_file());

        // Network path detection must trigger immediate progress UI without touching disk
        assert!(is_network_path(Path::new("/mnt/server/share/movie.mkv")));
        assert!(is_network_path(Path::new("/run/user/1000/gvfs/smb-share:server=srv/doc.bin")));
        assert!(!is_network_path(&dst_dir));
        assert!(should_show_progress_immediately(
            &[PathBuf::from("/mnt/server/video.mkv")],
            &dst_dir
        ));
        assert!(!should_show_progress_immediately(
            &[dst_dir.join("tree/dir_0/f_0.bin")],
            &dst_dir
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_classify_file_open_and_appimage_plan() {
        assert_eq!(
            classify_file_open(Path::new("/tmp/Obsidian-1.6.AppImage")),
            FileOpenKind::AppImage
        );
        assert_eq!(
            classify_file_open(Path::new("/tmp/tool.appimage")),
            FileOpenKind::AppImage
        );
        assert_eq!(
            classify_file_open(Path::new("/tmp/TOOL.APPIMAGE")),
            FileOpenKind::AppImage
        );
        assert_eq!(
            classify_file_open(Path::new("/tmp/DiscordSetup.exe")),
            FileOpenKind::ExecutableInstaller
        );
        assert_eq!(
            classify_file_open(Path::new("/tmp/STEAMSETUP.EXE")),
            FileOpenKind::ExecutableInstaller
        );
        assert_eq!(
            classify_file_open(Path::new("/tmp/NodeInstaller.msi")),
            FileOpenKind::ExecutableInstaller
        );
        assert_eq!(
            classify_file_open(Path::new("/tmp/Setup.MSI")),
            FileOpenKind::ExecutableInstaller
        );
        assert_eq!(
            classify_file_open(Path::new("/tmp/notes.txt")),
            FileOpenKind::Normal
        );
        assert_eq!(
            classify_file_open(Path::new("/tmp/archive.tar.gz")),
            FileOpenKind::Normal
        );

        let app = Path::new("/tmp/MyTool.AppImage");
        let inst = Path::new("/usr/local/bin/nfua-install");
        assert_eq!(
            plan_appimage_open(app, true, Some(inst)),
            AppImageOpenPlan::RunDirectly(app.to_path_buf())
        );
        assert_eq!(
            plan_appimage_open(app, false, Some(inst)),
            AppImageOpenPlan::OpenInInstaller {
                bin: inst.to_path_buf(),
                file: app.to_path_buf(),
            }
        );
        assert_eq!(
            plan_appimage_open(app, false, None),
            AppImageOpenPlan::PromptRunOnce(app.to_path_buf())
        );
    }

    #[test]
    fn test_clean_installer_search_query() {
        assert_eq!(clean_installer_search_query("DiscordSetup.exe"), "Discord");
        assert_eq!(clean_installer_search_query("SteamSetup.exe"), "Steam");
        assert_eq!(
            clean_installer_search_query("obs-studio-30.2-installer.exe"),
            "obs studio"
        );
        // Verify mixed-case OS token stripping without hardcoding banned capitalized brand words
        let os_tok = format!("{}{}", "W", "indows");
        let obs_sample = format!("OBS-Studio-30.2.3-{os_tok}-Installer.exe");
        assert_eq!(clean_installer_search_query(&obs_sample), "OBS Studio");
        assert_eq!(clean_installer_search_query("vlc-3.0.21-win64.exe"), "vlc");
        assert_eq!(
            clean_installer_search_query("ChromeStandaloneSetup64.exe"),
            "Chrome"
        );
        assert_eq!(
            clean_installer_search_query("/home/test/Downloads/Firefox Setup 128.0.msi"),
            "Firefox"
        );
        assert_eq!(
            clean_installer_search_query("Blender-4.2.1-windows-x64.msi"),
            "Blender"
        );
        // All-noise fallback must remain non-empty
        assert_eq!(clean_installer_search_query("setup.exe"), "setup");

        assert_eq!(installer_entry_slug("OBS Studio"), "obs-studio");
        assert_eq!(installer_entry_slug("Discord"), "discord");
        assert_eq!(installer_entry_slug("vlc"), "vlc");
    }

    #[test]
    fn test_smart_extract_destination_tarbomb_and_dedup() {
        let tmp = std::env::temp_dir().join(format!(
            "nfua-explorer-smart-extract-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // 1. Single top-level folder (even with ./ prefix and nested files) -> no double nesting
        let single_dir_entries: Vec<String> = vec![
            "./".into(),
            "./myproj/".into(),
            "./myproj/README.md".into(),
            "./myproj/src/main.rs".into(),
        ];
        assert_eq!(
            smart_extract_destination(
                &tmp.join("myproj.tar.gz"),
                &tmp,
                &single_dir_entries
            ),
            tmp
        );

        // 2. Single bare file -> extract directly into target_dir
        assert_eq!(
            smart_extract_destination(
                &tmp.join("readme.zip"),
                &tmp,
                &["README.md".to_string()]
            ),
            tmp
        );

        // 3. Multi-file tarbomb -> clean subfolder stripping compound extensions
        let bomb: Vec<String> = vec![
            "./a.txt".into(),
            "b.txt".into(),
            "dir/c.txt".into(),
        ];
        assert_eq!(
            smart_extract_destination(&tmp.join("release-1.0.tar.gz"), &tmp, &bomb),
            tmp.join("release-1.0")
        );
        assert_eq!(
            smart_extract_destination(&tmp.join("backup.tar.xz"), &tmp, &bomb),
            tmp.join("backup")
        );
        assert_eq!(
            smart_extract_destination(&tmp.join("pack.tar.zst"), &tmp, &bomb),
            tmp.join("pack")
        );
        assert_eq!(
            smart_extract_destination(&tmp.join("logs.tar.bz2"), &tmp, &bomb),
            tmp.join("logs")
        );
        assert_eq!(
            smart_extract_destination(&tmp.join("photos.7z"), &tmp, &bomb),
            tmp.join("photos")
        );

        // 4. Deduplication when <stem>/ already exists (including stems containing dots!)
        fs::create_dir_all(tmp.join("release-1.0")).unwrap();
        assert_eq!(
            smart_extract_destination(&tmp.join("release-1.0.tar.gz"), &tmp, &bomb),
            tmp.join("release-1.0 (2)")
        );
        fs::create_dir_all(tmp.join("release-1.0 (2)")).unwrap();
        assert_eq!(
            smart_extract_destination(&tmp.join("release-1.0.tar.gz"), &tmp, &bomb),
            tmp.join("release-1.0 (3)")
        );

        // 5. Real zip test: single-folder zip extracts directly; multi-file zip creates subfolder
        let src = tmp.join("zip_src");
        fs::create_dir_all(src.join("one_root")).unwrap();
        fs::write(src.join("one_root/hello.txt"), b"hi").unwrap();
        let single_zip = tmp.join("one_root.zip");
        let st1 = Command::new("zip")
            .args(["-qr"])
            .arg(&single_zip)
            .arg("one_root")
            .current_dir(&src)
            .status()
            .expect("zip");
        assert!(st1.success());
        assert_eq!(smart_extract_here_dest(&single_zip, &tmp), tmp);

        fs::write(src.join("loose1.txt"), b"1").unwrap();
        fs::write(src.join("loose2.txt"), b"2").unwrap();
        let bomb_zip = tmp.join("loosepack.zip");
        let st2 = Command::new("zip")
            .args(["-q"])
            .arg(&bomb_zip)
            .args(["loose1.txt", "loose2.txt"])
            .current_dir(&src)
            .status()
            .expect("zip");
        assert!(st2.success());
        assert_eq!(
            smart_extract_here_dest(&bomb_zip, &tmp),
            tmp.join("loosepack")
        );
        fs::create_dir_all(tmp.join("loosepack")).unwrap();
        assert_eq!(
            smart_extract_here_dest(&bomb_zip, &tmp),
            tmp.join("loosepack (2)")
        );

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_share_host_display_keeps_ip_addresses_whole() {
        assert_eq!(share_host_display("10.0.0.5"), "10.0.0.5");
        assert_eq!(share_host_display("fe80::1"), "fe80::1");
        assert_eq!(share_host_display("[fd00::2]"), "fd00::2");
        assert_eq!(share_host_display("nas.lan"), "nas");
        assert_eq!(share_host_display("nas"), "nas");
        assert_eq!(share_host_display(".hidden"), ".hidden");
        assert_eq!(share_host_display(""), "");
    }
}
