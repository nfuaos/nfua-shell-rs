//! User-space AppImage inspection, installation, manifest management, and removal (`appimage.py` parity).
//!
//! Never executes untrusted AppImages during inspection:
//! - Parses ELF64/ELF32 headers to locate the squashfs offset and `.upd_info` section.
//! - Uses `unsquashfs -o OFFSET` to extract only top-level `.desktop` + icon safely into a
//!   temporary staging directory (ignoring symlinks escaping the extraction root).
//! - Copies the AppImage to `~/Applications/`, sets mode `0o755`, copies the icon into
//!   `~/.local/share/nfua/install/appimage-icons/`, writes a `.desktop` entry into
//!   `~/.local/share/applications/nfua-appimage-<id>.desktop`, updates the manifest at
//!   `~/.local/share/nfua/install/appimages.json`, and runs `update-desktop-database`.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths::{self, XdgKind};
use serde_json::{json, Value};

use crate::deb;
use crate::dpkg::AppImageEntry;

pub const DESKTOP_PREFIX: &str = "nfua-appimage-";
pub const MAX_APPIMAGE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const KEEP_KEYS: &[&str] = &[
    "Name",
    "GenericName",
    "Comment",
    "Categories",
    "Keywords",
    "Terminal",
    "StartupWMClass",
];

#[derive(Debug, Clone)]
pub struct ElfInfo {
    pub ai_type: Option<u8>,
    pub offset: u64,
    pub update_info: String,
}

#[derive(Debug, Clone, Default)]
pub struct AppImageInspect {
    pub path: String,
    pub name: String,
    pub version: String,
    pub comment: String,
    pub update_info: String,
    pub ai_type: Option<u8>,
    pub size: u64,
    pub sha256: String,
    pub desktop_keys: HashMap<String, String>,
    pub extracted_icon: Option<PathBuf>,
    pub temp_work: Option<PathBuf>,
    pub problems: Vec<String>,
}

impl Drop for AppImageInspect {
    fn drop(&mut self) {
        if let Some(ref w) = self.temp_work {
            if w.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("nfua-install-appimage-"))
            {
                let _ = fs::remove_dir_all(w);
            }
        }
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct InstalledAppImage {
    pub id: String,
    pub name: String,
    pub file: PathBuf,
    pub desktop: PathBuf,
    pub icon: Option<PathBuf>,
    pub sha256: String,
    pub version: String,
    pub update: String,
}

pub fn home_base(home_override: Option<&Path>) -> PathBuf {
    match home_override {
        Some(h) => h.to_path_buf(),
        None => paths::home_dir(),
    }
}

pub fn applications_storage_dir(home_override: Option<&Path>) -> PathBuf {
    home_base(home_override).join("Applications")
}

pub fn xdg_data_base(home_override: Option<&Path>) -> PathBuf {
    match home_override {
        Some(h) => h.join(".local/share"),
        None => paths::xdg_base(XdgKind::Data),
    }
}

pub fn desktop_apps_dir(home_override: Option<&Path>) -> PathBuf {
    xdg_data_base(home_override).join("applications")
}

pub fn data_dir(home_override: Option<&Path>) -> PathBuf {
    xdg_data_base(home_override).join("nfua").join("install")
}

pub fn manifest_path(home_override: Option<&Path>) -> PathBuf {
    data_dir(home_override).join("appimages.json")
}

pub fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    let capped = if trimmed.len() > 48 {
        trimmed[..48].trim_end_matches('-')
    } else {
        trimmed
    };
    if capped.is_empty() {
        "app".to_string()
    } else {
        capped.to_string()
    }
}

fn read_u16(b: &[u8], off: usize, le: bool) -> u16 {
    let arr = [b[off], b[off + 1]];
    if le { u16::from_le_bytes(arr) } else { u16::from_be_bytes(arr) }
}

fn read_u32(b: &[u8], off: usize, le: bool) -> u32 {
    let arr = [b[off], b[off + 1], b[off + 2], b[off + 3]];
    if le { u32::from_le_bytes(arr) } else { u32::from_be_bytes(arr) }
}

fn read_u64(b: &[u8], off: usize, le: bool) -> u64 {
    let arr = [
        b[off], b[off + 1], b[off + 2], b[off + 3], b[off + 4], b[off + 5], b[off + 6], b[off + 7],
    ];
    if le { u64::from_le_bytes(arr) } else { u64::from_be_bytes(arr) }
}

/// Inspect ELF header for AppImage magic (`AI\x01` / `AI\x02`), squashfs offset, and `.upd_info`.
pub fn elf_info(path: &Path) -> Result<ElfInfo, String> {
    let mut f = File::open(path).map_err(|e| format!("cannot open file: {e}"))?;
    let size = f
        .metadata()
        .map_err(|e| format!("cannot stat file: {e}"))?
        .len();
    let mut head = [0u8; 64];
    let n = f
        .read(&mut head)
        .map_err(|e| format!("cannot read ELF header: {e}"))?;
    if n < 16 || &head[..4] != b"\x7fELF" {
        return Err("not a program file (no ELF header)".to_string());
    }
    let ai_type = match &head[8..11] {
        b"AI\x01" => Some(1),
        b"AI\x02" => Some(2),
        _ => None,
    };
    if n < 52 {
        return Ok(ElfInfo {
            ai_type,
            offset: 0,
            update_info: String::new(),
        });
    }
    let bits64 = head[4] == 2;
    let le = head[5] == 1;
    let (shoff, shentsize, shnum, shstrndx) = if bits64 {
        if n < 64 {
            return Ok(ElfInfo {
                ai_type,
                offset: 0,
                update_info: String::new(),
            });
        }
        (
            read_u64(&head, 0x28, le),
            read_u16(&head, 0x3A, le) as u64,
            read_u16(&head, 0x3C, le) as u64,
            read_u16(&head, 0x3E, le) as usize,
        )
    } else {
        (
            read_u32(&head, 0x20, le) as u64,
            read_u16(&head, 0x2E, le) as u64,
            read_u16(&head, 0x30, le) as u64,
            read_u16(&head, 0x32, le) as usize,
        )
    };
    let offset = shoff.saturating_add(shentsize.saturating_mul(shnum));
    let mut update_info = String::new();
    if offset > 0
        && offset < size
        && matches!(shentsize, 40 | 64)
        && shnum > 0
        && shnum <= 4096
        && f.seek(SeekFrom::Start(shoff)).is_ok()
    {
            let tbl_len = (shentsize * shnum) as usize;
            let mut table = vec![0u8; tbl_len];
            if f.read_exact(&mut table).is_ok() {
                let mut sections = Vec::with_capacity(shnum as usize);
                for i in 0..(shnum as usize) {
                    let e = &table[i * (shentsize as usize)..(i + 1) * (shentsize as usize)];
                    let (name, off, sz) = if bits64 {
                        (read_u32(e, 0, le) as usize, read_u64(e, 24, le), read_u64(e, 32, le))
                    } else {
                        (
                            read_u32(e, 0, le) as usize,
                            read_u32(e, 16, le) as u64,
                            read_u32(e, 20, le) as u64,
                        )
                    };
                    sections.push((name, off, sz));
                }
                if let Some(&(_, soff, ssz)) = sections.get(shstrndx) {
                    let cap = (ssz as usize).min(65536);
                    let mut strtab = vec![0u8; cap];
                    if f.seek(SeekFrom::Start(soff)).is_ok() && f.read_exact(&mut strtab).is_ok() {
                        for &(name, off, sz) in &sections {
                            if name < strtab.len() {
                                let end = strtab[name..]
                                    .iter()
                                    .position(|&b| b == 0)
                                    .map(|p| name + p)
                                    .unwrap_or(strtab.len());
                                if &strtab[name..end] == b".upd_info" && sz > 0 && sz <= 8192 {
                                    let mut ubuf = vec![0u8; sz as usize];
                                    if f.seek(SeekFrom::Start(off)).is_ok()
                                        && f.read_exact(&mut ubuf).is_ok()
                                    {
                                        let uend = ubuf
                                            .iter()
                                            .position(|&b| b == 0)
                                            .unwrap_or(ubuf.len());
                                        update_info = String::from_utf8_lossy(&ubuf[..uend])
                                            .trim()
                                            .to_string();
                                    }
                                }
                            }
                        }
                }
            }
        }
    }
    Ok(ElfInfo {
        ai_type,
        offset,
        update_info,
    })
}

pub fn parse_desktop(text: &str) -> HashMap<String, String> {
    let mut keys = HashMap::new();
    let mut in_entry = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if in_entry && !line.starts_with('#') {
            if let Some((k, v)) = line.split_once('=') {
                keys.entry(k.trim().to_string())
                    .or_insert_with(|| v.trim().to_string());
            }
        }
    }
    keys
}

fn is_inside(base: &Path, path: &Path) -> bool {
    let Ok(real) = fs::canonicalize(path) else {
        return false;
    };
    real == base || real.starts_with(base)
}

fn icon_ext(path: &Path) -> Option<&'static str> {
    let mut f = File::open(path).ok()?;
    let mut head = [0u8; 512];
    let n = f.read(&mut head).ok()?;
    let slice = &head[..n];
    if slice.starts_with(b"\x89PNG") {
        return Some(".png");
    }
    let s = String::from_utf8_lossy(slice);
    if s.contains("<svg") || s.trim_start().starts_with("<?xml") {
        return Some(".svg");
    }
    if slice.starts_with(b"/* XPM") {
        return Some(".xpm");
    }
    None
}

/// Safely extract top-level `.desktop` and icon from a Type 2 AppImage via `unsquashfs -o OFFSET`.
fn extract_desktop_and_icon(
    path: &Path,
    offset: u64,
    work: &Path,
) -> Option<(HashMap<String, String>, Option<PathBuf>)> {
    if offset == 0 {
        return None;
    }
    let listing = Command::new("unsquashfs")
        .args([
            "-o",
            &offset.to_string(),
            "-lls",
            "-no-progress",
            &path.to_string_lossy(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !listing.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&listing.stdout);
    let mut top = Vec::new();
    let mut links = HashMap::new();
    let mut every = std::collections::HashSet::new();
    for line in text.lines() {
        let Some(at) = line.find(" squashfs-root/") else {
            continue;
        };
        let rest = &line[at + " squashfs-root/".len()..];
        let (rel, target) = match rest.split_once(" -> ") {
            Some((r, t)) => (r, Some(t)),
            None => (rest, None),
        };
        every.insert(rel.to_string());
        if line.starts_with('l') {
            if let Some(t) = target {
                links.insert(rel.to_string(), t.to_string());
            }
        }
        if !rel.is_empty() && !rel.contains('/') {
            top.push(rel.to_string());
        }
    }
    let safe_rel = |n: &str| {
        !n.is_empty()
            && !n.starts_with('-')
            && !n.starts_with('/')
            && !n.contains('\0')
            && !n.split('/').any(|p| p == "..")
    };
    let mut wanted: Vec<String> = top
        .into_iter()
        .filter(|n| {
            safe_rel(n)
                && (n.ends_with(".desktop")
                    || n == ".DirIcon"
                    || n.ends_with(".png")
                    || n.ends_with(".svg")
                    || n.ends_with(".xpm"))
        })
        .collect();
    let orig = wanted.clone();
    for n in orig {
        if let Some(t) = links.get(&n) {
            if safe_rel(t) && every.contains(t) && !wanted.contains(t) {
                wanted.push(t.clone());
            }
        }
    }
    if wanted.is_empty() {
        return Some((HashMap::new(), None));
    }
    let dest = work.join("x");
    let mut cmd = Command::new("unsquashfs");
    cmd.args([
        "-o",
        &offset.to_string(),
        "-d",
        &dest.to_string_lossy(),
        "-no-xattrs",
        "-no-progress",
        "-no-wildcards",
        &path.to_string_lossy(),
    ]);
    cmd.args(&wanted);
    let out = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;
    if !matches!(out.code(), Some(0) | Some(2)) || !dest.is_dir() {
        return None;
    }
    let base = fs::canonicalize(&dest).ok()?;
    let mut keys = HashMap::new();
    let mut top_wanted: Vec<&String> = wanted.iter().filter(|w| !w.contains('/')).collect();
    top_wanted.sort();
    for n in top_wanted {
        if n.ends_with(".desktop") {
            let p = dest.join(n);
            if p.is_file() && is_inside(&base, &p) {
                if let Ok(raw) = fs::read_to_string(&p) {
                    keys = parse_desktop(&raw[..raw.len().min(65536)]);
                    break;
                }
            }
        }
    }
    let mut choices = Vec::new();
    if let Some(ic) = keys.get("Icon") {
        for ext in [".png", ".svg", ".xpm"] {
            choices.push(format!("{ic}{ext}"));
        }
    }
    choices.push(".DirIcon".to_string());
    let mut icon = None;
    for c in choices {
        let p = dest.join(&c);
        if p.is_file() && is_inside(&base, &p) {
            if let Ok(real) = fs::canonicalize(&p) {
                if fs::metadata(&real).map(|m| m.len() < 4 * 1024 * 1024).unwrap_or(false) {
                    icon = Some(real);
                    break;
                }
            }
        }
    }
    Some((keys, icon))
}

fn clean_desktop_val(v: &str) -> String {
    v.chars()
        .filter(|&c| c != '\0')
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .take(400)
        .collect()
}

pub fn desktop_text(
    app_id: &str,
    name: &str,
    keys: &HashMap<String, String>,
    file_path: &Path,
    icon_path: Option<&Path>,
) -> Result<String, String> {
    let fstr = file_path.to_string_lossy();
    if fstr.is_empty() || fstr.bytes().any(|b| b < 32 || b == 127) {
        return Err("unsafe character in AppImage path".to_string());
    }
    if let Some(ic) = icon_path {
        let istr = ic.to_string_lossy();
        if istr.is_empty() || istr.bytes().any(|b| b < 32 || b == 127) {
            return Err("unsafe character in icon path".to_string());
        }
    }
    let mut lines = vec![
        "[Desktop Entry]".to_string(),
        "Type=Application".to_string(),
        format!(
            "Name={}",
            clean_desktop_val(keys.get("Name").map(String::as_str).unwrap_or(name))
        ),
    ];
    for &key in &KEEP_KEYS[1..] {
        if let Some(val) = keys.get(key) {
            if !val.is_empty() {
                lines.push(format!("{key}={}", clean_desktop_val(val)));
            }
        }
    }
    let quoted = fstr
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('`', "\\`")
        .replace('$', "\\$")
        .replace('%', "%%");
    lines.push(format!("Exec=\"{quoted}\" %U"));
    lines.push(format!("TryExec={fstr}"));
    if let Some(ic) = icon_path {
        lines.push(format!("Icon={}", ic.display()));
    } else {
        lines.push("Icon=application-x-executable".to_string());
    }
    lines.push(format!("X-NFUA-AppImage={}", clean_desktop_val(app_id)));
    Ok(format!("{}\n", lines.join("\n")))
}

fn stem_app_name(path: &Path) -> String {
    let fname = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "AppImage".to_string());
    let low = fname.to_ascii_lowercase();
    let stem = if low.ends_with(".appimage") {
        &fname[..fname.len() - ".appimage".len()]
    } else {
        &fname
    };
    // Trim common architecture/version suffix like `-x86_64` or `-1.2.3`
    for sep in ['-', '_'] {
        if let Some(idx) = stem.find(sep) {
            let tail = &stem[idx + 1..];
            let tlow = tail.to_ascii_lowercase();
            if tlow.starts_with("x86_64")
                || tlow.starts_with("amd64")
                || tlow.starts_with("aarch64")
                || tail.bytes().next().is_some_and(|b| b.is_ascii_digit())
            {
                let head = &stem[..idx];
                if !head.is_empty() {
                    return head.to_string();
                }
            }
        }
    }
    if stem.is_empty() {
        "AppImage".to_string()
    } else {
        stem.to_string()
    }
}

/// Inspect an AppImage without executing it.
pub fn inspect(path: &Path) -> AppImageInspect {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = AppImageInspect::default();
    out.path = abs.to_string_lossy().into_owned();
    let meta = match fs::metadata(&abs) {
        Ok(m) => m,
        Err(e) => {
            out.problems.push(format!("The file cannot be read: {e}"));
            return out;
        }
    };
    if !meta.is_file() {
        out.problems.push("this is not a regular file".to_string());
        return out;
    }
    if meta.len() > MAX_APPIMAGE_BYTES {
        out.problems.push("the file is too large".to_string());
        return out;
    }
    out.size = meta.len();
    let e = match elf_info(&abs) {
        Ok(info) => info,
        Err(err) => {
            out.problems.push(err);
            return out;
        }
    };
    if e.ai_type.is_none() {
        out.problems
            .push("this program file is not an AppImage".to_string());
        return out;
    }
    out.ai_type = e.ai_type;
    out.update_info = e.update_info;
    match deb::sha256_file(&abs) {
        Ok((_, hex)) => out.sha256 = hex,
        Err(err) => {
            out.problems.push(err);
            return out;
        }
    }
    if e.ai_type == Some(2) && e.offset > 0 && e.offset < out.size {
        if let Ok(work) = create_appimage_work_dir(&std::env::temp_dir()) {
            out.temp_work = Some(work.clone());
            if let Some((keys, icon)) = extract_desktop_and_icon(&abs, e.offset, &work) {
                out.desktop_keys = keys;
                out.extracted_icon = icon;
            }
        }
    }
    out.name = out
        .desktop_keys
        .get("Name")
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| stem_app_name(&abs));
    out.version = out
        .desktop_keys
        .get("X-AppImage-Version")
        .cloned()
        .unwrap_or_default();
    out.comment = out
        .desktop_keys
        .get("Comment")
        .cloned()
        .unwrap_or_default();
    out
}

fn create_appimage_work_dir(base: &Path) -> std::io::Result<PathBuf> {
    let work = base.join(format!(
        "nfua-install-appimage-{}-{}",
        std::process::id(),
        deb::new_token()
    ));
    fs::DirBuilder::new().mode(0o700).create(&work)?;
    fs::set_permissions(&work, fs::Permissions::from_mode(0o700))?;
    Ok(work)
}

fn load_manifest_map(home_override: Option<&Path>) -> serde_json::Map<String, Value> {
    let p = manifest_path(home_override);
    if let Ok(raw) = fs::read_to_string(&p) {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
            return map;
        }
    }
    // Compat read of legacy state path if primary data path is empty
    if home_override.is_none() {
        let legacy = paths::xdg_base(XdgKind::State)
            .join("nfua/install/appimages.json");
        if let Ok(raw) = fs::read_to_string(&legacy) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Value::Object(ref map) = val {
                    if !map.contains_key("items") {
                        return map.clone();
                    }
                }
                if let Some(arr) = val.as_array().or_else(|| val.get("items").and_then(Value::as_array)) {
                    let mut map = serde_json::Map::new();
                    for item in arr {
                        let id = item
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if !id.is_empty() {
                            map.insert(id, item.clone());
                        }
                    }
                    return map;
                }
            }
        }
    }
    serde_json::Map::new()
}

fn save_manifest_map(
    home_override: Option<&Path>,
    map: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    let p = manifest_path(home_override);
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("could not create manifest dir: {e}"))?;
    }
    let tmp = p.with_extension("json.tmp");
    let raw = serde_json::to_string_pretty(&Value::Object(map.clone()))
        .map_err(|e| format!("manifest serialize error: {e}"))?;
    fs::write(&tmp, raw).map_err(|e| format!("could not write manifest: {e}"))?;
    fs::rename(&tmp, &p).map_err(|e| format!("could not save manifest: {e}"))?;
    Ok(())
}

/// List all AppImages tracked in the manifest (sorted by id).
pub fn list(home_override: Option<&Path>) -> Vec<AppImageEntry> {
    let map = load_manifest_map(home_override);
    let mut keys: Vec<String> = map.keys().cloned().collect();
    keys.sort();
    let mut out = Vec::new();
    for id in keys {
        let Some(item) = map.get(&id) else { continue };
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_string();
        let file = item
            .get("file")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let present = !file.is_empty() && Path::new(&file).is_file();
        out.push(AppImageEntry {
            id,
            name,
            version: item
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            file,
            update: item
                .get("update")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from),
            icon: item
                .get("icon")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from),
            present,
        });
    }
    out
}

fn refresh_desktop_db(apps_dir: &Path) {
    let _ = Command::new("update-desktop-database")
        .args(["-q", &apps_dir.to_string_lossy()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn trash_or_remove(path: &Path, allow_unlink_fallback: bool) -> Result<(), String> {
    let ok = Command::new("gio")
        .args(["trash", "--", &path.to_string_lossy()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok || !path.exists() {
        return Ok(());
    }
    if allow_unlink_fallback {
        fs::remove_file(path).map_err(|e| format!("could not remove {}: {e}", path.display()))?;
        return Ok(());
    }
    Err(format!(
        "could not move {} to the Recycle Bin",
        path.file_name().unwrap_or_default().to_string_lossy()
    ))
}

fn safe_appimage_filename(src: &Path, app_id: &str) -> String {
    let raw = src
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cleaned: String = raw
        .chars()
        .filter(|&c| (c as u32) >= 32 && (c as u32) != 127 && c != '/' && c != '\\')
        .collect();
    let mut name = if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        app_id.to_string()
    } else {
        cleaned
    };
    if !name.to_ascii_lowercase().ends_with(".appimage") {
        name.push_str(".AppImage");
    }
    name
}

/// Install an AppImage into `<HOME>/Applications/`, set `+x`, extract icon & write `.desktop`
/// entry in `<XDG_DATA_HOME>/applications/`, update manifest, and run `update-desktop-database`.
pub fn install(src_path: &Path, home_override: Option<&Path>) -> Result<InstalledAppImage, String> {
    let info = inspect(src_path);
    if let Some(first) = info.problems.first() {
        return Err(first.clone());
    }
    let src = Path::new(&info.path);
    let (_, cur_sha) = deb::sha256_file(src)?;
    if cur_sha != info.sha256 {
        return Err("the file changed after it was inspected (checksum differs)".to_string());
    }
    let dest_dir = applications_storage_dir(home_override);
    fs::create_dir_all(&dest_dir)
        .map_err(|e| format!("could not create Applications directory: {e}"))?;

    let app_id = slug(&info.name);
    let mut rows = load_manifest_map(home_override);
    let old_file = rows
        .get(&app_id)
        .and_then(|v| v.get("file"))
        .and_then(Value::as_str)
        .map(PathBuf::from);

    let fname = safe_appimage_filename(src, &app_id);
    let target = dest_dir.join(&fname);
    let same_target = fs::canonicalize(src)
        .ok()
        .zip(fs::canonicalize(&target).ok())
        .is_some_and(|(a, b)| a == b);

    if !same_target {
        let tmp = dest_dir.join(format!(".appimage-{}-{}.tmp", app_id, deb::new_token()));
        if let Err(e) = fs::copy(src, &tmp) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("could not copy AppImage: {e}"));
        }
        let copy_sha = match deb::sha256_file(&tmp) {
            Ok((_, s)) => s,
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        };
        if copy_sha != info.sha256 {
            let _ = fs::remove_file(&tmp);
            return Err("copied AppImage checksum differs from source".to_string());
        }
        if let Err(e) = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("could not mark AppImage executable: {e}"));
        }
        if let Err(e) = fs::rename(&tmp, &target) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("could not place AppImage into Applications: {e}"));
        }
    } else {
        let mode = fs::metadata(&target)
            .map(|m| m.permissions().mode() | 0o111)
            .unwrap_or(0o755);
        let _ = fs::set_permissions(&target, fs::Permissions::from_mode(mode));
    }

    // Copy extracted icon if present
    let mut icon_dest = None;
    if let Some(ref ic_src) = info.extracted_icon {
        if let Some(ext) = icon_ext(ic_src) {
            let icons_dir = data_dir(home_override).join("appimage-icons");
            if fs::create_dir_all(&icons_dir).is_ok() {
                let dst = icons_dir.join(format!("{app_id}{ext}"));
                if fs::copy(ic_src, &dst).is_ok() {
                    icon_dest = Some(dst);
                }
            }
        }
    }

    // Write .desktop file
    let apps_dir = desktop_apps_dir(home_override);
    fs::create_dir_all(&apps_dir)
        .map_err(|e| format!("could not create applications directory: {e}"))?;
    let desktop_path = apps_dir.join(format!("{DESKTOP_PREFIX}{app_id}.desktop"));
    let dtext = desktop_text(&app_id, &info.name, &info.desktop_keys, &target, icon_dest.as_deref())?;
    let dtmp = apps_dir.join(format!(".{DESKTOP_PREFIX}{app_id}.desktop.tmp"));
    fs::write(&dtmp, dtext).map_err(|e| format!("could not write desktop entry: {e}"))?;
    fs::rename(&dtmp, &desktop_path).map_err(|e| format!("could not place desktop entry: {e}"))?;

    // Trash previous AppImage file if replacing with a differently named file
    if let Some(ref prev) = old_file {
        if prev.is_file() {
            let same_prev = fs::canonicalize(prev)
                .ok()
                .zip(fs::canonicalize(&target).ok())
                .is_some_and(|(a, b)| a == b);
            if !same_prev {
                let _ = trash_or_remove(prev, true);
            }
        }
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    rows.insert(
        app_id.clone(),
        json!({
            "name": info.name,
            "file": target.to_string_lossy(),
            "desktop": desktop_path.to_string_lossy(),
            "icon": icon_dest.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "sha256": info.sha256,
            "version": info.version,
            "update": info.update_info,
            "installed": now,
        }),
    );
    save_manifest_map(home_override, &rows)?;
    refresh_desktop_db(&apps_dir);

    Ok(InstalledAppImage {
        id: app_id,
        name: info.name.clone(),
        file: target,
        desktop: desktop_path,
        icon: icon_dest,
        sha256: info.sha256.clone(),
        version: info.version.clone(),
        update: info.update_info.clone(),
    })
}

/// Remove an AppImage installed via App Installer (file, desktop entry, icon, manifest row).
pub fn remove(app_id: &str, home_override: Option<&Path>) -> Result<InstalledAppImage, String> {
    let mut rows = load_manifest_map(home_override);
    let Some(row) = rows.get(app_id).cloned() else {
        return Err(format!("no AppImage {app_id} was installed with App Installer"));
    };
    let home_real = fs::canonicalize(home_base(home_override))
        .unwrap_or_else(|_| home_base(home_override));
    let file_str = row.get("file").and_then(Value::as_str).unwrap_or("");
    let file_path = PathBuf::from(file_str);
    if !file_str.is_empty() && file_path.is_file() {
        let is_sym = fs::symlink_metadata(&file_path)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(true);
        if !is_sym {
            if let Ok(real_f) = fs::canonicalize(&file_path) {
                if real_f.starts_with(&home_real)
                    && file_str.to_ascii_lowercase().ends_with(".appimage")
                {
                    trash_or_remove(&file_path, true)?;
                }
            }
        }
    }

    let apps_dir = desktop_apps_dir(home_override);
    let apps_real = fs::canonicalize(&apps_dir).unwrap_or_else(|_| apps_dir.clone());
    let desk_str = row.get("desktop").and_then(Value::as_str).unwrap_or("");
    let desk_path = PathBuf::from(desk_str);
    if !desk_str.is_empty() && desk_path.is_file() {
        if let Ok(real_d) = fs::canonicalize(&desk_path) {
            let fname_ok = real_d
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with(DESKTOP_PREFIX));
            if real_d.parent() == Some(apps_real.as_path()) && fname_ok {
                let _ = fs::remove_file(&real_d);
            }
        }
    }

    let icons_dir = data_dir(home_override).join("appimage-icons");
    let icons_real = fs::canonicalize(&icons_dir).unwrap_or(icons_dir);
    let icon_str = row.get("icon").and_then(Value::as_str).unwrap_or("");
    let icon_path = if icon_str.is_empty() {
        None
    } else {
        let ip = PathBuf::from(icon_str);
        if ip.is_file() {
            if let Ok(real_i) = fs::canonicalize(&ip) {
                if real_i.parent() == Some(icons_real.as_path()) {
                    let _ = fs::remove_file(&real_i);
                }
            }
        }
        Some(ip)
    };

    rows.remove(app_id);
    save_manifest_map(home_override, &rows)?;
    refresh_desktop_db(&apps_dir);

    Ok(InstalledAppImage {
        id: app_id.to_string(),
        name: row
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(app_id)
            .to_string(),
        file: file_path,
        desktop: desk_path,
        icon: icon_path,
        sha256: row
            .get("sha256")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        version: row
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        update: row
            .get("update")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_appimage_work_dir_is_private_0700() {
        let work = create_appimage_work_dir(&std::env::temp_dir()).expect("create work dir");
        let meta = fs::symlink_metadata(&work).expect("work dir metadata");
        assert!(meta.file_type().is_dir());
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        // Existing path must not be reused
        assert!(fs::DirBuilder::new().mode(0o700).create(&work).is_err());
        let _ = fs::remove_dir_all(&work);
    }
}
