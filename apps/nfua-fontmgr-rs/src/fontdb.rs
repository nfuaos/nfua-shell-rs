//! Font model for NFUA Fonts folder & Font Viewer.
//!
//! 1:1 drop-in parity with `nfua-fontmgr/fontdb.py`:
//! - User fonts: `$XDG_DATA_HOME/fonts/<family>/` (plus `~/.fonts` read-only user folder)
//! - Hidden fonts: `$XDG_CONFIG_HOME/fontconfig/conf.d/60-nfua-fontmgr-hidden.conf`
//!   (never touches `~/.config/fontconfig/fonts.conf`)
//! - Delete: user fonts only, moved to freedesktop Trash (`$XDG_DATA_HOME/Trash`),
//!   empty family folders removed, `fc-cache <user_font_dir>` only
//! - System fonts: read-only, package owner lookup via `dpkg -S` + `.postinst` fallback
//! - SFNT / TTC / WOFF header & name/OS2/DSIG/GSUB/GPOS table reader (seeks only needed tables)
//! - Strict `NFUA_FONTMGR_TEST=1` write fence refusing any write to real HOME paths.

use nfua_common_rs::i18n;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::env;
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

pub const FONT_EXTS: &[&str] = &[".ttf", ".otf", ".ttc", ".otc", ".woff2", ".woff"];
pub const HIDDEN_NAME: &str = "60-nfua-fontmgr-hidden.conf";
const SEP: char = '\x1f';

const FC_FORMAT: &str = concat!(
    "%{family[0]}\x1f",
    "%{style[0]}\x1f",
    "%{file}\x1f",
    "%{index}\x1f",
    "%{fontformat}\x1f",
    "%{foundry}\x1f",
    "%{decorative}\x1f",
    "%{fontversion}\x1f",
    "%{weight}\x1f",
    "%{slant}\x1f",
    "%{width}\x1f",
    "%{spacing}\x1f",
    "%{fullname[0]}\x1f",
    "%{variable}\x1f",
    "%{familylang}\x1f",
    "%{family}\\n"
);

#[derive(Debug, Clone)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

// ---------------------------------------------------------------------------
// Places & test fence
// ---------------------------------------------------------------------------

pub fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(real_home)
}

pub fn data_home() -> PathBuf {
    env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local").join("share"))
}

pub fn config_home() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"))
}

pub fn user_font_dir() -> PathBuf {
    data_home().join("fonts")
}

pub fn user_dirs() -> Vec<PathBuf> {
    vec![user_font_dir(), home_dir().join(".fonts")]
}

pub fn hidden_file() -> PathBuf {
    config_home()
        .join("fontconfig")
        .join("conf.d")
        .join(HIDDEN_NAME)
}

pub fn trash_dir() -> PathBuf {
    data_home().join("Trash")
}

fn real_home() -> PathBuf {
    // SAFETY: `getpwuid(getuid())` is standard POSIX lookup for the real passwd entry.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            let s = CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
            if !s.is_empty() {
                return PathBuf::from(s);
            }
        }
    }
    PathBuf::from("/tmp")
}

/// Resolve symlinks on the deepest existing ancestor so non-existent leaf paths still resolve cleanly.
pub fn resolve_realpath(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir().unwrap_or_default().join(path)
    };
    let mut tail = Vec::new();
    let mut cur = abs.as_path();
    while !cur.exists() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        match cur.parent() {
            Some(p) if p != cur => cur = p,
            _ => break,
        }
    }
    let mut base = fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for part in tail.into_iter().rev() {
        base.push(part);
    }
    normalize_path(&base)
}

pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn inside(path: &Path, folder: &Path) -> bool {
    let p = resolve_realpath(path);
    let f = resolve_realpath(folder);
    p == f || p.starts_with(&f)
}

fn is_clean_abs_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.contains(&0) || !path.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            std::path::Component::RootDir => {}
            std::path::Component::Normal(_) => has_normal = true,
            _ => return false,
        }
    }
    has_normal
}

fn is_valid_fc_font_file(path: &Path) -> bool {
    if !is_clean_abs_path(path) || !is_font_ext(path) {
        return false;
    }
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn is_strictly_inside_user_dir(path: &Path) -> bool {
    let p = resolve_realpath(path);
    user_dirs().iter().any(|d| {
        let f = resolve_realpath(d);
        p != f && p.starts_with(&f)
    })
}

fn validate_user_font_target(path: &Path) -> Result<(), Refused> {
    if !is_clean_abs_path(path) {
        return Err(Refused(format!(
            "refusing non-canonical font path: {}",
            path.display()
        )));
    }
    if !is_font_ext(path) {
        return Err(Refused(format!(
            "refusing non-font file: {}",
            path.display()
        )));
    }
    if !is_strictly_inside_user_dir(path) {
        return Err(Refused(format!(
            "refusing path outside or equal to user font folder: {}",
            path.display()
        )));
    }
    let meta = fs::symlink_metadata(path).map_err(|e| Refused(e.to_string()))?;
    if !meta.file_type().is_file() {
        return Err(Refused(format!(
            "refusing folder, symlink, or special file: {}",
            path.display()
        )));
    }
    // Verify no symlink exists between the user font directory and `path`.
    let matching_root = user_dirs()
        .into_iter()
        .find(|d| {
            let rd = resolve_realpath(d);
            let rp = resolve_realpath(path);
            rp != rd && rp.starts_with(&rd)
        });
    if let Some(root) = matching_root {
        let root_real = resolve_realpath(&root);
        if let Ok(rel) = path.strip_prefix(&root).or_else(|_| path.strip_prefix(&root_real)) {
            let mut cur = root;
            for comp in rel.components() {
                if let std::path::Component::Normal(part) = comp {
                    cur.push(part);
                    if let Ok(m) = fs::symlink_metadata(&cur) {
                        if m.file_type().is_symlink() {
                            return Err(Refused(format!(
                                "refusing symlink component in font path: {}",
                                cur.display()
                            )));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn is_user_file(path: &Path) -> bool {
    user_dirs().iter().any(|d| inside(path, d))
}

pub fn is_font_ext(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    FONT_EXTS.iter().any(|ext| lower.ends_with(ext))
}

pub fn guard(paths: &[&Path]) -> Result<(), Refused> {
    if env::var("NFUA_FONTMGR_TEST").as_deref() != Ok("1") {
        return Ok(());
    }
    let real = real_home();
    let cur_home = home_dir();
    if resolve_realpath(&cur_home) == resolve_realpath(&real) {
        return Err(Refused(
            "test run with the real HOME: refusing every write".into(),
        ));
    }
    let fenced = [
        real.join(".local/share/fonts"),
        real.join(".fonts"),
        real.join(".config/fontconfig"),
        real.join(".local/share/Trash"),
        real.join(".config/nfua/fontmgr"),
    ];
    for p in paths {
        if fenced.iter().any(|f| inside(p, f)) || !inside(p, &cur_home) {
            return Err(Refused(format!(
                "test run: refusing to write {} (outside the throwaway HOME)",
                p.display()
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Face & Family
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct Face {
    pub family: String,
    pub style: String,
    pub file: String,
    pub index: i32,
    pub format: String,
    pub foundry: String,
    pub decorative: bool,
    pub version: i32,
    pub weight: i32,
    pub slant: i32,
    pub width: i32,
    pub spacing: i32,
    pub fullname: String,
    pub families: Vec<String>,
    pub hidden: bool,
    pub user: bool,
}

impl Face {
    pub fn key(&self) -> (String, i32) {
        (self.file.clone(), self.index)
    }

    /// Display face name: family + style ("Regular"/"Normal"/"Book"/"Roman" omitted).
    pub fn name(&self) -> String {
        let low = self.style.to_ascii_lowercase();
        if self.style.is_empty() || matches!(low.as_str(), "regular" | "normal" | "book" | "roman")
        {
            self.family.clone()
        } else {
            format!("{} {}", self.family, self.style)
        }
    }

    pub fn version_text(&self) -> String {
        if self.version <= 0 {
            return String::new();
        }
        format!("Version {:.2}", self.version as f64 / 65536.0)
    }

    pub fn sort_key(&self) -> (i32, i32, i32, String) {
        let w = if self.weight > 0 { self.weight } else { 80 };
        let wd = if self.width > 0 { self.width } else { 100 };
        (w, self.slant, -wd, self.style.clone())
    }
}

#[derive(Debug, Clone)]
pub struct Family {
    pub name: String,
    pub faces: Vec<Face>,
}

impl Family {
    pub fn hidden(&self) -> bool {
        !self.faces.is_empty() && self.faces.iter().all(|f| f.hidden)
    }

    pub fn user(&self) -> bool {
        self.faces.iter().any(|f| f.user)
    }

    pub fn system(&self) -> bool {
        self.faces.iter().any(|f| !f.user)
    }

    pub fn files(&self) -> Vec<String> {
        let mut out = Vec::new();
        for f in &self.faces {
            if !out.contains(&f.file) {
                out.push(f.file.clone());
            }
        }
        out
    }

    pub fn regular(&self) -> &Face {
        for f in &self.faces {
            let low = f.style.to_ascii_lowercase();
            if matches!(low.as_str(), "regular" | "normal" | "book" | "roman") {
                return f;
            }
        }
        let upright: Vec<&Face> = self.faces.iter().filter(|f| f.slant == 0).collect();
        let pool: &[&Face] = if upright.is_empty() {
            // Fallback to all faces
            return self
                .faces
                .iter()
                .min_by_key(|f| (if f.weight > 0 { f.weight } else { 80 } - 80).abs())
                .unwrap_or(&self.faces[0]);
        } else {
            &upright
        };
        pool.iter()
            .copied()
            .min_by_key(|f| (if f.weight > 0 { f.weight } else { 80 } - 80).abs())
            .unwrap_or(&self.faces[0])
    }

    pub fn styles(&self) -> Vec<String> {
        self.faces.iter().map(|f| f.style.clone()).collect()
    }
}

fn parse_num(s: &str, default: i32) -> i32 {
    let t = s.trim();
    if t.is_empty() {
        return default;
    }
    if let Ok(v) = t.parse::<i32>() {
        return v;
    }
    t.parse::<f64>().map(|v| v as i32).unwrap_or(default)
}

fn parse_fc_output(text: &str, hidden: bool) -> Vec<Face> {
    let mut faces = Vec::new();
    for line in text.lines() {
        let p: Vec<&str> = line.split(SEP).collect();
        if p.len() != 16 || p[0].is_empty() || p[2].is_empty() {
            continue;
        }
        if !is_valid_fc_font_file(Path::new(p[2])) {
            continue;
        }
        if p[13].trim().eq_ignore_ascii_case("true") {
            continue;
        }
        let fams: Vec<String> = p[15]
            .split(',')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        let langs: Vec<&str> = p[14].split(',').collect();
        let mut family = p[0].to_string();
        if langs.len() == fams.len() {
            if let Some(pos) = langs.iter().position(|&l| l == "en") {
                family = fams[pos].clone();
            }
        }
        let style = if p[1].is_empty() {
            "Regular".to_string()
        } else {
            p[1].to_string()
        };
        let file = p[2].to_string();
        let user = is_user_file(Path::new(&file));
        faces.push(Face {
            family,
            style,
            file,
            index: parse_num(p[3], 0),
            format: p[4].to_string(),
            foundry: p[5].trim().to_string(),
            decorative: p[6].eq_ignore_ascii_case("true"),
            version: parse_num(p[7], 0),
            weight: parse_num(p[8], 80),
            slant: parse_num(p[9], 0),
            width: parse_num(p[10], 100),
            spacing: parse_num(p[11], 0),
            fullname: p[12].to_string(),
            families: fams,
            hidden,
            user,
        });
    }
    faces
}

pub fn scan_file(path: &Path) -> Vec<Face> {
    let Ok(out) = Command::new("fc-scan")
        .arg("--format")
        .arg(FC_FORMAT)
        .arg("--")
        .arg(path)
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_fc_output(&String::from_utf8_lossy(&out.stdout), false)
}

pub fn installed_faces() -> Vec<Face> {
    let Ok(out) = Command::new("fc-list")
        .arg("--format")
        .arg(FC_FORMAT)
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_fc_output(&String::from_utf8_lossy(&out.stdout), false)
}

pub fn all_faces() -> Vec<Face> {
    let mut faces = installed_faces();
    let mut seen: HashSet<(String, i32)> = faces.iter().map(Face::key).collect();
    for path_str in hidden_files() {
        let p = Path::new(&path_str);
        if p.exists() {
            for mut f in scan_file(p) {
                let k = f.key();
                if !seen.contains(&k) {
                    f.hidden = true;
                    seen.insert(k);
                    faces.push(f);
                }
            }
        }
    }
    faces
}

fn is_symlink(path: &str) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

pub fn build_families(faces: &[Face]) -> HashMap<String, Family> {
    let mut out: HashMap<String, Family> = HashMap::new();
    for f in faces {
        out.entry(f.family.clone())
            .or_insert_with(|| Family {
                name: f.family.clone(),
                faces: Vec::new(),
            })
            .faces
            .push(f.clone());
    }
    for fam in out.values_mut() {
        fam.faces.sort_by_key(Face::sort_key);
        let mut best: HashMap<(PathBuf, i32), usize> = HashMap::new();
        for (idx, f) in fam.faces.iter().enumerate() {
            let k = (resolve_realpath(Path::new(&f.file)), f.index);
            match best.get(&k).copied() {
                None => {
                    best.insert(k, idx);
                }
                Some(prev) => {
                    if is_symlink(&fam.faces[prev].file) && !is_symlink(&f.file) {
                        best.insert(k, idx);
                    }
                }
            }
        }
        let keep: HashSet<usize> = best.values().copied().collect();
        let mut i = 0usize;
        fam.faces.retain(|_| {
            let ok = keep.contains(&i);
            i += 1;
            ok
        });
    }
    out
}

pub fn sorted_families(fams: &HashMap<String, Family>) -> Vec<Family> {
    let mut v: Vec<Family> = fams.values().cloned().collect();
    v.sort_by_key(|f| f.name.to_lowercase());
    v
}

// ---------------------------------------------------------------------------
// SFNT / TTC / WOFF table parser (name, OS/2, GSUB/GPOS/DSIG/glyf/CFF)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct FontInfo {
    pub copyright: String,
    pub family: String,
    pub subfamily: String,
    pub full: String,
    pub version: String,
    pub manufacturer: String,
    pub designer: String,
    pub embedding: String,
    pub outlines: String,
    pub signed: bool,
    pub layout: bool,
}

fn read_exact_at(fh: &mut File, off: u64, len: usize) -> io::Result<Vec<u8>> {
    fh.seek(SeekFrom::Start(off))?;
    let mut buf = vec![0u8; len];
    fh.read_exact(&mut buf)?;
    Ok(buf)
}

fn be_u16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}

fn be_u32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

fn zlib_uncompress(raw: &[u8], orig_len: usize) -> Option<Vec<u8>> {
    type UncompressFn = unsafe extern "C" fn(
        *mut u8,
        *mut libc::c_ulong,
        *const u8,
        libc::c_ulong,
    ) -> libc::c_int;
    static ZLIB_UNCOMPRESS: OnceLock<Option<UncompressFn>> = OnceLock::new();
    let func = *ZLIB_UNCOMPRESS.get_or_init(|| unsafe {
        let h = libc::dlopen(c"libz.so.1".as_ptr(), libc::RTLD_LAZY);
        if h.is_null() {
            return None;
        }
        let sym = libc::dlsym(h, c"uncompress".as_ptr());
        if sym.is_null() {
            return None;
        }
        Some(std::mem::transmute::<*mut libc::c_void, UncompressFn>(sym))
    });
    let f = func?;
    let mut dst = vec![0u8; orig_len];
    let mut dst_len = orig_len as libc::c_ulong;
    // SAFETY: valid input/output buffers with matching lengths.
    let rc = unsafe { f(dst.as_mut_ptr(), &mut dst_len, raw.as_ptr(), raw.len() as libc::c_ulong) };
    if rc == 0 && dst_len as usize == orig_len {
        Some(dst)
    } else {
        None
    }
}

fn decode_name_string(platform: u16, _encoding: u16, raw: &[u8]) -> String {
    if platform == 0 || platform == 3 {
        let mut units = Vec::with_capacity(raw.len() / 2);
        for pair in raw.as_chunks::<2>().0 {
            units.push(u16::from_be_bytes([pair[0], pair[1]]));
        }
        String::from_utf16_lossy(&units)
    } else {
        raw.iter().map(|&b| b as char).collect()
    }
}

fn parse_name_table(blob: &[u8], info: &mut FontInfo) {
    if blob.len() < 6 {
        return;
    }
    let count = be_u16(&blob[2..4]) as usize;
    let strings_off = be_u16(&blob[4..6]) as usize;
    let mut best: HashMap<u16, (u8, String)> = HashMap::new();
    for i in 0..count {
        let rec = 6 + 12 * i;
        if rec + 12 > blob.len() {
            break;
        }
        let plat = be_u16(&blob[rec..rec + 2]);
        let enc = be_u16(&blob[rec + 2..rec + 4]);
        let lang = be_u16(&blob[rec + 4..rec + 6]);
        let nid = be_u16(&blob[rec + 6..rec + 8]);
        let length = be_u16(&blob[rec + 8..rec + 10]) as usize;
        let off = be_u16(&blob[rec + 10..rec + 12]) as usize;
        if !matches!(nid, 0 | 1 | 2 | 4 | 5 | 8 | 9) {
            continue;
        }
        let rank: u8 = if plat == 3 && lang == 0x0409 {
            0
        } else if plat == 3 && (lang & 0xff) == 9 {
            1
        } else if plat == 1 && lang == 0 {
            2
        } else if plat == 0 {
            3
        } else {
            4
        };
        let start = strings_off.saturating_add(off);
        let end = start.saturating_add(length);
        if end > blob.len() {
            continue;
        }
        let decoded = decode_name_string(plat, enc, &blob[start..end])
            .trim_matches(|c| c == '\0' || c == ' ')
            .to_string();
        if decoded.is_empty() {
            continue;
        }
        let replace = match best.get(&nid) {
            None => true,
            Some((r, _)) => rank < *r,
        };
        if replace {
            best.insert(nid, (rank, decoded));
        }
    }
    if let Some((_, v)) = best.remove(&0) {
        info.copyright = v;
    }
    if let Some((_, v)) = best.remove(&1) {
        info.family = v;
    }
    if let Some((_, v)) = best.remove(&2) {
        info.subfamily = v;
    }
    if let Some((_, v)) = best.remove(&4) {
        info.full = v;
    }
    if let Some((_, v)) = best.remove(&5) {
        info.version = v;
    }
    if let Some((_, v)) = best.remove(&8) {
        info.manufacturer = v;
    }
    if let Some((_, v)) = best.remove(&9) {
        info.designer = v;
    }
}

fn fstype_text(v: u16) -> &'static str {
    if v & 0x0002 != 0 {
        "Restricted"
    } else if v & 0x0004 != 0 {
        "Preview/Print"
    } else if v & 0x0008 != 0 {
        "Editable"
    } else {
        "Installable"
    }
}

type InfoCacheKey = (String, i32, i64, u64);

fn info_cache() -> &'static Mutex<HashMap<InfoCacheKey, FontInfo>> {
    static CACHE: OnceLock<Mutex<HashMap<InfoCacheKey, FontInfo>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn font_info(path: &str, index: i32) -> FontInfo {
    let Ok(meta) = fs::metadata(path) else {
        return FontInfo::default();
    };
    let ck = (path.to_string(), index, meta.mtime_nsec(), meta.len());
    if let Ok(guard) = info_cache().lock() {
        if let Some(hit) = guard.get(&ck) {
            return hit.clone();
        }
    }
    let info = read_font_info_uncached(path, index).unwrap_or_default();
    if let Ok(mut guard) = info_cache().lock() {
        if guard.len() > 2048 {
            guard.clear();
        }
        guard.insert(ck, info.clone());
    }
    info
}

fn read_font_info_uncached(path: &str, index: i32) -> Option<FontInfo> {
    let mut fh = File::open(path).ok()?;
    let head = read_exact_at(&mut fh, 0, 4).ok()?;
    let mut info = FontInfo::default();

    if head.as_slice() == b"wOFF" {
        let num_tables = be_u16(&read_exact_at(&mut fh, 12, 2).ok()?) as usize;
        let dir = read_exact_at(&mut fh, 44, num_tables.saturating_mul(20)).ok()?;
        let mut tables: HashMap<[u8; 4], (u64, usize, usize)> = HashMap::new();
        for i in 0..num_tables {
            let s = &dir[i * 20..i * 20 + 20];
            let tag = [s[0], s[1], s[2], s[3]];
            let off = be_u32(&s[4..8]) as u64;
            let comp = be_u32(&s[8..12]) as usize;
            let orig = be_u32(&s[12..16]) as usize;
            tables.insert(tag, (off, comp, orig));
        }
        let read_tbl = |fh: &mut File, tag: &[u8; 4]| -> Option<Vec<u8>> {
            let &(off, comp, orig) = tables.get(tag)?;
            if comp > (16 << 20) || orig > (16 << 20) {
                return None;
            }
            let raw = read_exact_at(fh, off, comp).ok()?;
            if comp != orig {
                zlib_uncompress(&raw, orig)
            } else {
                Some(raw)
            }
        };
        if let Some(blob) = read_tbl(&mut fh, b"name") {
            parse_name_table(&blob, &mut info);
        }
        if let Some(os2) = read_tbl(&mut fh, b"OS/2") {
            if os2.len() >= 10 {
                info.embedding = fstype_text(be_u16(&os2[8..10])).to_string();
            }
        }
        info.outlines = if tables.contains_key(b"CFF ") || tables.contains_key(b"CFF2") {
            "CFF".to_string()
        } else if tables.contains_key(b"glyf") {
            "TrueType".to_string()
        } else {
            String::new()
        };
        info.signed = tables.contains_key(b"DSIG");
        info.layout = tables.contains_key(b"GSUB") || tables.contains_key(b"GPOS");
        return Some(info);
    }

    let base: u64 = if head.as_slice() == b"ttcf" {
        let n = be_u32(&read_exact_at(&mut fh, 8, 4).ok()?);
        let idx = (index.max(0) as u32) & 0xffff;
        let pick = if idx < n { idx } else { 0 };
        be_u32(&read_exact_at(&mut fh, 12 + 4 * u64::from(pick), 4).ok()?) as u64
    } else if matches!(
        head.as_slice(),
        b"\x00\x01\x00\x00" | b"OTTO" | b"true" | b"typ1"
    ) {
        0
    } else {
        return None;
    };

    let num_tables = be_u16(&read_exact_at(&mut fh, base + 4, 2).ok()?) as usize;
    let dir = read_exact_at(&mut fh, base + 12, num_tables.saturating_mul(16)).ok()?;
    let mut tables: HashMap<[u8; 4], (u64, usize)> = HashMap::new();
    for i in 0..num_tables {
        let s = &dir[i * 16..i * 16 + 16];
        let tag = [s[0], s[1], s[2], s[3]];
        let off = be_u32(&s[8..12]) as u64;
        let len = be_u32(&s[12..16]) as usize;
        tables.insert(tag, (off, len));
    }
    let read_tbl = |fh: &mut File, tag: &[u8; 4]| -> Option<Vec<u8>> {
        let &(off, len) = tables.get(tag)?;
        read_exact_at(fh, off, len.min(4 << 20)).ok()
    };
    if let Some(blob) = read_tbl(&mut fh, b"name") {
        parse_name_table(&blob, &mut info);
    }
    if let Some(os2) = read_tbl(&mut fh, b"OS/2") {
        if os2.len() >= 10 {
            info.embedding = fstype_text(be_u16(&os2[8..10])).to_string();
        }
    }
    info.outlines = if tables.contains_key(b"CFF ") || tables.contains_key(b"CFF2") {
        "CFF".to_string()
    } else if tables.contains_key(b"glyf") {
        "TrueType".to_string()
    } else {
        String::new()
    };
    info.signed = tables.contains_key(b"DSIG");
    info.layout = tables.contains_key(b"GSUB") || tables.contains_key(b"GPOS");
    Some(info)
}

pub fn designer(face: &Face, info: Option<&FontInfo>) -> String {
    let owned;
    let inf = match info {
        Some(i) => i,
        None => {
            owned = font_info(&face.file, face.index);
            &owned
        }
    };
    if !inf.designer.is_empty() {
        inf.designer.clone()
    } else if !inf.manufacturer.is_empty() {
        inf.manufacturer.clone()
    } else if !matches!(face.foundry.as_str(), "" | "unknown" | "UKWN") {
        face.foundry.clone()
    } else {
        String::new()
    }
}

pub fn kind_text_ui(info: &FontInfo, path: &str) -> String {
    if nfua_common_rs::i18n::current_locale() == "en" {
        return kind_text(info, path);
    }
    let mut bits = Vec::new();
    if info.layout {
        bits.push(i18n::tr("OpenType Layout"));
    }
    if info.signed {
        bits.push(i18n::tr("Digitally Signed"));
    }
    if info.outlines == "TrueType" {
        bits.push(i18n::tr("TrueType Outlines"));
    } else if info.outlines == "CFF" {
        bits.push(i18n::tr("PostScript Outlines"));
    }
    if bits.is_empty() {
        let ext = Path::new(path)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let fallback = match ext.as_str() {
            "woff2" => i18n::tr("WOFF2 web font"),
            "woff" => i18n::tr("WOFF web font"),
            _ => i18n::tr("Font file"),
        };
        bits.push(fallback);
    }
    bits.join(", ")
}

pub fn kind_text(info: &FontInfo, path: &str) -> String {
    let mut bits = Vec::new();
    if info.layout {
        bits.push("OpenType Layout");
    }
    if info.signed {
        bits.push("Digitally Signed");
    }
    if info.outlines == "TrueType" {
        bits.push("TrueType Outlines");
    } else if info.outlines == "CFF" {
        bits.push("PostScript Outlines");
    }
    if bits.is_empty() {
        let ext = Path::new(path)
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let fallback = match ext.as_str() {
            "woff2" => "WOFF2 web font",
            "woff" => "WOFF web font",
            _ => "Font file",
        };
        bits.push(fallback);
    }
    bits.join(", ")
}

pub fn kind_name(path: &str) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "otf" | "otc" => "OpenType",
        "woff2" => "WOFF2",
        "woff" => "WOFF",
        _ => "TrueType",
    }
}

pub fn category(face: &Face) -> &'static str {
    let low = face.family.to_ascii_lowercase();
    for kw in ["symbol", "dingbat", "emoji", "icons", "assets"] {
        if low.contains(kw) {
            return "Symbol";
        }
    }
    if face.decorative {
        "Display"
    } else {
        "Text"
    }
}

// ---------------------------------------------------------------------------
// Package owners (read-only dpkg -S + .postinst scan)
// ---------------------------------------------------------------------------

fn script_owners_map() -> HashMap<String, String> {
    let info_dir = env::var("NFUA_FONTMGR_DPKG_INFO")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/var/lib/dpkg/info".to_string());
    let mut found = HashMap::new();
    let Ok(rd) = fs::read_dir(&info_dir) else {
        return found;
    };
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".postinst"))
        .collect();
    names.sort();
    for name in names {
        let p = Path::new(&info_dir).join(&name);
        let Ok(mut f) = File::open(&p) else {
            continue;
        };
        let mut buf = vec![0u8; 200_000];
        let n = f.read(&mut buf).unwrap_or(0);
        let text = String::from_utf8_lossy(&buf[..n]);
        let pkg = name
            .strip_suffix(".postinst")
            .unwrap_or(&name)
            .split(':')
            .next()
            .unwrap_or("")
            .to_string();
        for prefix in ["/usr/share/fonts/", "/usr/local/share/fonts/"] {
            let mut rest = text.as_ref();
            while let Some(pos) = rest.find(prefix) {
                let tail = &rest[pos..];
                let end = tail
                    .find(|c: char| {
                        !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '+' | '-'))
                    })
                    .unwrap_or(tail.len());
                let cand = tail[..end].trim_end_matches(['/', '.']);
                if cand.matches('/').count() >= 5 && !found.contains_key(cand) {
                    found.insert(cand.to_string(), pkg.clone());
                }
                rest = &tail[prefix.len()..];
            }
        }
    }
    found
}

pub fn owners(paths: &[String]) -> HashMap<String, Option<String>> {
    let mut unique = Vec::new();
    for p in paths {
        if !p.is_empty() && !unique.contains(p) {
            unique.push(p.clone());
        }
    }
    let mut out: HashMap<String, Option<String>> =
        unique.iter().map(|p| (p.clone(), None)).collect();
    if unique.is_empty() {
        return out;
    }
    let cmd = env::var("NFUA_FONTMGR_DPKG")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "dpkg".to_string());
    let mut look: HashMap<String, String> = HashMap::new();
    let mut args = Vec::new();
    for p in &unique {
        if look.insert(p.clone(), p.clone()).is_none() {
            args.push(p.clone());
        }
        let rp = resolve_realpath(Path::new(p)).to_string_lossy().into_owned();
        if rp != *p && look.insert(rp.clone(), p.clone()).is_none() {
            args.push(rp);
        }
    }
    if let Ok(res) = Command::new(&cmd)
        .arg("-S")
        .arg("--")
        .args(&args)
        .env("LC_ALL", "C")
        .output()
    {
        for line in String::from_utf8_lossy(&res.stdout).lines() {
            if line.starts_with("diversion ") {
                continue;
            }
            let Some((pkgs, path)) = line.split_once(": ") else {
                continue;
            };
            if let Some(orig) = look.get(path) {
                if out.get(orig).and_then(|v| v.as_ref()).is_none() {
                    let pkg = pkgs
                        .split(',')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .split(':')
                        .next()
                        .unwrap_or("")
                        .to_string();
                    if !pkg.is_empty() {
                        out.insert(orig.clone(), Some(pkg));
                    }
                }
            }
        }
    }
    let missing: Vec<String> = unique
        .iter()
        .filter(|p| out.get(*p).and_then(|v| v.as_ref()).is_none())
        .cloned()
        .collect();
    if !missing.is_empty() {
        let scripts = script_owners_map();
        for p in missing {
            let rp = resolve_realpath(Path::new(&p));
            if let Some(parent) = rp.parent() {
                if let Some(pkg) = scripts.get(&parent.to_string_lossy().into_owned()) {
                    out.insert(p, Some(pkg.clone()));
                }
            }
        }
    }
    out
}

pub fn delete_reason_ui(path: &str, package: Option<&str>) -> String {
    if i18n::current_locale() != "uk" {
        return delete_reason(path, package);
    }
    if let Some(pkg) = package {
        let scripts = script_owners_map();
        let rp = resolve_realpath(Path::new(path));
        let by_script = rp
            .parent()
            .and_then(|d| scripts.get(&d.to_string_lossy().into_owned()))
            .is_some_and(|p| p == pkg);
        if by_script {
            format!(
                "Це системний шрифт, установлений пакунком «{pkg}». Системні шрифти тут доступні лише для читання; щоб вилучити його, видаліть цей пакунок у «Встановлені програми»."
            )
        } else {
            format!(
                "Це системний шрифт із пакунка «{pkg}». Системні шрифти тут доступні лише для читання; щоб вилучити його, видаліть цей пакунок у «Встановлені програми»."
            )
        }
    } else {
        let parent = Path::new(path)
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        format!(
            "Це системний шрифт ({parent}), розташований поза вашою текою шрифтів. Системні шрифти тут доступні лише для читання."
        )
    }
}

pub fn delete_reason(path: &str, package: Option<&str>) -> String {
    if let Some(pkg) = package {
        let scripts = script_owners_map();
        let rp = resolve_realpath(Path::new(path));
        let by_script = rp
            .parent()
            .and_then(|d| scripts.get(&d.to_string_lossy().into_owned()))
            .is_some_and(|p| p == pkg);
        if by_script {
            format!(
                "It is a system font installed by the package \u{201c}{pkg}\u{201d}. System fonts are \
                 read-only here; to remove it, uninstall that package in Installed Programs."
            )
        } else {
            format!(
                "It is a system font from the package \u{201c}{pkg}\u{201d}. System fonts are read-only \
                 here; to remove it, uninstall that package in Installed Programs."
            )
        }
    } else {
        let parent = Path::new(path)
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        format!(
            "It is a system font ({parent}), outside your own font folder. System fonts are read-only here."
        )
    }
}

// ---------------------------------------------------------------------------
// Hide / Show (60-nfua-fontmgr-hidden.conf)
// ---------------------------------------------------------------------------

fn has_forbidden_xml_control(s: &str) -> bool {
    s.chars().any(|c| {
        let code = c as u32;
        code == 0x7f || (code < 0x20 && c != '\t' && c != '\n' && c != '\r')
    })
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\r' => out.push_str("&#13;"),
            '\n' => out.push_str("&#10;"),
            '\t' => out.push_str("&#9;"),
            _ => out.push(ch),
        }
    }
    out
}

fn xml_unescape(s: &str) -> String {
    s.replace("&#13;", "\r")
        .replace("&#10;", "\n")
        .replace("&#9;", "\t")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn extract_tag_texts(xml: &str, open_tag: &str, close_tag: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(open_tag) {
        let after = &rest[i + open_tag.len()..];
        if let Some(j) = after.find(close_tag) {
            let val = xml_unescape(&after[..j]);
            if !val.is_empty() && !out.contains(&val) {
                out.push(val);
            }
            rest = &after[j + close_tag.len()..];
        } else {
            break;
        }
    }
    out
}

pub fn hidden_files() -> Vec<String> {
    let path = hidden_file();
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut out = extract_tag_texts(&text, "<glob>", "</glob>");
    for s in extract_tag_texts(&text, "<string>", "</string>") {
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

const HIDDEN_HEAD: &str = concat!(
    "<?xml version=\"1.0\"?>\n",
    "<!DOCTYPE fontconfig SYSTEM \"urn:fontconfig:fonts.dtd\">\n",
    "<!-- Written by nfua-fontmgr (Fonts folder: Hide / Show). Each entry is one hidden font\n",
    "     file: programs started after the change do not see it. Remove this file (or use\n",
    "     Font settings > Restore default font settings) to show every font again. -->\n",
    "<fontconfig>\n"
);

pub fn write_hidden(paths: &[String]) -> Result<PathBuf, Refused> {
    let path = hidden_file();
    guard(&[path.as_path()])?;
    let unique: BTreeSet<&String> = paths.iter().collect();
    for p in &unique {
        if has_forbidden_xml_control(p) {
            return Err(Refused(
                "refusing font path containing illegal XML control characters".into(),
            ));
        }
    }
    if unique.is_empty() {
        if path.exists() {
            fs::remove_file(&path).map_err(|e| Refused(e.to_string()))?;
        }
        return Ok(path);
    }
    let parent = path
        .parent()
        .ok_or_else(|| Refused("invalid hidden file path".into()))?;
    fs::create_dir_all(parent).map_err(|e| Refused(e.to_string()))?;

    let mut body = String::from(HIDDEN_HEAD);
    body.push_str(" <selectfont>\n  <rejectfont>\n");
    // Always an exact `file` pattern, never `<glob>`: fontconfig ignores an absolute glob
    // whenever the program's working directory is an ancestor of the font (cwd `/` for system
    // fonts, cwd `$HOME` for user fonts), so hidden fonts stayed visible to most programs.
    for p in unique {
        body.push_str(&format!(
            "   <pattern><patelt name=\"file\"><string>{}</string></patelt></pattern>\n",
            xml_escape(p)
        ));
    }
    body.push_str("  </rejectfont>\n </selectfont>\n</fontconfig>\n");

    let tmp = parent.join(format!(".nfua-fontmgr-{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o644)
        .open(&tmp)
        .map_err(|e| Refused(e.to_string()))?;
    f.write_all(body.as_bytes())
        .map_err(|e| Refused(e.to_string()))?;
    f.sync_all().map_err(|e| Refused(e.to_string()))?;
    drop(f);
    fs::rename(&tmp, &path).map_err(|e| Refused(e.to_string()))?;
    Ok(path)
}

/// Rewrite a hidden-fonts file still using the old `<glob>` entries into exact `file`
/// patterns (see `write_hidden`). Returns true when the file was rewritten.
pub fn migrate_hidden_globs() -> bool {
    let Ok(text) = fs::read_to_string(hidden_file()) else {
        return false;
    };
    if !text.contains("<glob>") {
        return false;
    }
    write_hidden(&hidden_files()).is_ok()
}

pub fn aliases(paths: &[String]) -> Vec<String> {
    let want: HashSet<PathBuf> = paths
        .iter()
        .map(|p| resolve_realpath(Path::new(p)))
        .collect();
    let mut out: Vec<String> = paths.to_vec();
    for f in installed_faces() {
        let rp = resolve_realpath(Path::new(&f.file));
        if want.contains(&rp) && !out.contains(&f.file) {
            out.push(f.file);
        }
    }
    out
}

pub fn hide(paths: &[String]) -> Result<(), Refused> {
    let mut now = hidden_files();
    for p in aliases(paths) {
        if !now.contains(&p) {
            now.push(p);
        }
    }
    write_hidden(&now)?;
    Ok(())
}

pub fn show(paths: &[String]) -> Result<(), Refused> {
    let real: HashSet<PathBuf> = paths
        .iter()
        .map(|p| resolve_realpath(Path::new(p)))
        .collect();
    let cur = hidden_files();
    let kept: Vec<String> = cur
        .into_iter()
        .filter(|p| !paths.contains(p) && !real.contains(&resolve_realpath(Path::new(p))))
        .collect();
    write_hidden(&kept)?;
    Ok(())
}

pub fn show_all() -> Result<(), Refused> {
    write_hidden(&[])?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Install & fc-cache
// ---------------------------------------------------------------------------

const MAX_WALK_DEPTH: usize = 16;
const MAX_FONT_FILES: usize = 4096;

pub fn font_files(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
    for p in paths {
        if out.len() >= MAX_FONT_FILES {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.file_type().is_dir() {
            if visited_dirs.insert((meta.dev(), meta.ino())) {
                walk_fonts(p, 0, &mut out, &mut seen, &mut visited_dirs);
            }
        } else if meta.file_type().is_file() && seen.insert(p.clone()) {
            out.push(p.clone());
        }
    }
    out
}

fn walk_fonts(
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
    seen: &mut HashSet<PathBuf>,
    visited_dirs: &mut HashSet<(u64, u64)>,
) {
    if depth >= MAX_WALK_DEPTH || out.len() >= MAX_FONT_FILES {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    entries.sort();
    for p in entries {
        if out.len() >= MAX_FONT_FILES {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.file_type().is_dir() {
            if visited_dirs.insert((meta.dev(), meta.ino())) {
                walk_fonts(&p, depth + 1, out, seen, visited_dirs);
            }
        } else if meta.file_type().is_file() && is_font_ext(&p) && seen.insert(p.clone()) {
            out.push(p);
        }
    }
}

pub fn safe_folder_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c == '/' || c == '\0' { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == ' ' || c == '.');
    let base = if trimmed.is_empty() { "Font" } else { trimmed };
    base.chars().take(120).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conflict {
    User,
    System,
    SelfFile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Install,
    Replace,
    Skip,
}

#[derive(Debug, Clone)]
pub struct InstallPlan {
    pub src: PathBuf,
    pub faces: Vec<Face>,
    pub family: Option<String>,
    pub name: String,
    pub dest: Option<PathBuf>,
    pub conflict: Option<Conflict>,
    pub existing: Vec<Face>,
    pub decision: Option<Decision>,
    pub result: Option<String>,
    pub error: Option<String>,
}

impl InstallPlan {
    pub fn valid(&self) -> bool {
        !self.faces.is_empty()
    }
}

fn unique_dest(
    cand: &Path,
    style_hint: &str,
    claimed: &HashSet<PathBuf>,
    user_dup_paths: &HashSet<PathBuf>,
) -> PathBuf {
    let c_norm = normalize_path(cand);
    let exists = fs::symlink_metadata(cand).is_ok();
    if !claimed.contains(&c_norm) && (!exists || user_dup_paths.contains(&c_norm)) {
        return cand.to_path_buf();
    }
    let folder = cand.parent().unwrap_or_else(|| Path::new("."));
    let stem = cand
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("font");
    let ext = cand
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let cleaned: String = style_hint
        .chars()
        .map(|c| if matches!(c, '/' | '\0' | '\\') { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == ' ' || c == '.');
    let raw_tag = if trimmed.is_empty() { "Style" } else { trimmed };
    let style_tag: String = raw_tag
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .chars()
        .take(40)
        .collect();

    for n in 1..1000u32 {
        let suffix = if n == 1 {
            style_tag.clone()
        } else {
            format!("{style_tag}-{n}")
        };
        let alt = folder.join(format!("{stem}-{suffix}{ext}"));
        let a_norm = normalize_path(&alt);
        let a_exists = fs::symlink_metadata(&alt).is_ok();
        if !claimed.contains(&a_norm) && (!a_exists || user_dup_paths.contains(&a_norm)) {
            return alt;
        }
    }
    cand.to_path_buf()
}

pub fn plan_install(paths: &[PathBuf], faces_opt: Option<&[Face]>) -> Vec<InstallPlan> {
    let owned_faces;
    let faces = match faces_opt {
        Some(f) => f,
        None => {
            owned_faces = all_faces();
            &owned_faces
        }
    };
    let mut by_name: HashMap<(String, String), Vec<&Face>> = HashMap::new();
    let mut face_reals: HashSet<PathBuf> = HashSet::new();
    for f in faces {
        by_name
            .entry((f.family.to_lowercase(), f.style.to_lowercase()))
            .or_default()
            .push(f);
        face_reals.insert(resolve_realpath(Path::new(&f.file)));
    }

    let udir = user_font_dir();
    let mut plans = Vec::new();
    let mut claimed: HashSet<PathBuf> = HashSet::new();

    for src in font_files(paths) {
        let scanned = scan_file(&src);
        let family = scanned.first().map(|f| f.family.clone());
        let src_str = src.to_string_lossy().into_owned();
        let basename = src
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("font")
            .to_string();
        let name = if let Some(first) = scanned.first() {
            format!("{} ({})", first.name(), kind_name(&src_str))
        } else {
            basename.clone()
        };
        let mut dest = if !scanned.is_empty() {
            Some(
                udir.join(safe_folder_name(family.as_deref().unwrap_or("Font")))
                    .join(&basename),
            )
        } else {
            None
        };
        let mut conflict = None;
        let mut existing = Vec::new();

        if !scanned.is_empty() {
            let src_real = resolve_realpath(&src);
            if face_reals.contains(&src_real) || inside(&src, &udir) {
                conflict = Some(Conflict::SelfFile);
                existing = faces
                    .iter()
                    .filter(|f| resolve_realpath(Path::new(&f.file)) == src_real)
                    .cloned()
                    .collect();
            } else {
                let mut dup: Vec<Face> = Vec::new();
                for nf in &scanned {
                    if let Some(list) =
                        by_name.get(&(nf.family.to_lowercase(), nf.style.to_lowercase()))
                    {
                        for ef in list {
                            if !dup.iter().any(|d| d.file == ef.file && d.index == ef.index) {
                                dup.push((*ef).clone());
                            }
                        }
                    }
                }
                let mut user_dup_paths: HashSet<PathBuf> = HashSet::new();
                for f in &dup {
                    if f.user {
                        user_dup_paths.insert(normalize_path(Path::new(&f.file)));
                        user_dup_paths.insert(resolve_realpath(Path::new(&f.file)));
                    }
                }
                if let Some(ref d_orig) = dest {
                    let style_hint = scanned
                        .first()
                        .map(|f| f.style.as_str())
                        .unwrap_or("Style");
                    let u_dest = unique_dest(d_orig, style_hint, &claimed, &user_dup_paths);
                    let u_norm = normalize_path(&u_dest);
                    claimed.insert(u_norm.clone());
                    if u_dest.exists() && !user_dup_paths.contains(&u_norm) {
                        let d_real = resolve_realpath(&u_dest);
                        let matched: Vec<Face> = faces
                            .iter()
                            .filter(|f| resolve_realpath(Path::new(&f.file)) == d_real)
                            .cloned()
                            .collect();
                        if matched.is_empty() {
                            dup.push(Face {
                                family: family.clone().unwrap_or_default(),
                                style: String::new(),
                                file: u_dest.to_string_lossy().into_owned(),
                                index: 0,
                                format: String::new(),
                                foundry: String::new(),
                                decorative: false,
                                version: 0,
                                weight: 80,
                                slant: 0,
                                width: 100,
                                spacing: 0,
                                fullname: String::new(),
                                families: Vec::new(),
                                hidden: false,
                                user: true,
                            });
                        } else {
                            for mf in matched {
                                if !dup.iter().any(|d| d.file == mf.file && d.index == mf.index) {
                                    dup.push(mf);
                                }
                            }
                        }
                    }
                    dest = Some(u_dest);
                }
                if !dup.is_empty() {
                    conflict = Some(if dup.iter().any(|f| f.user) {
                        Conflict::User
                    } else {
                        Conflict::System
                    });
                    existing = dup;
                }
            }
        }

        plans.push(InstallPlan {
            src,
            faces: scanned,
            family,
            name,
            dest,
            conflict,
            existing,
            decision: None,
            result: None,
            error: None,
        });
    }
    plans
}

pub fn install(plans: &mut [InstallPlan], cache: bool) -> Result<(), Refused> {
    let root = user_font_dir();
    guard(&[root.as_path()])?;
    let mut changed = false;

    for pl in plans.iter_mut() {
        if !pl.valid() {
            let bn = pl
                .src
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file");
            pl.result = Some("invalid".into());
            pl.error = Some(format!(
                "The file \u{201c}{bn}\u{201d} does not appear to be a valid font."
            ));
            continue;
        }
        if pl.conflict == Some(Conflict::SelfFile) {
            pl.result = Some("skipped".into());
            continue;
        }
        let decision = pl.decision.clone().unwrap_or_else(|| {
            if pl.conflict.is_none() {
                Decision::Install
            } else {
                Decision::Skip
            }
        });
        if decision == Decision::Skip {
            pl.result = Some("skipped".into());
            continue;
        }
        let Some(dest) = pl.dest.clone() else {
            pl.result = Some("error".into());
            pl.error = Some("missing destination".into());
            continue;
        };

        let res: Result<(), String> = (|| {
            if decision == Decision::Replace {
                for f in &pl.existing {
                    let fp = Path::new(&f.file);
                    if f.user && fp.exists() && !is_symlink(&f.file) {
                        guard(&[fp]).map_err(|e| e.0)?;
                        move_to_trash(fp).map_err(|e| e.0)?;
                    }
                }
            }
            let parent = dest
                .parent()
                .ok_or_else(|| "invalid dest parent".to_string())?;
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            let tmp = parent.join(format!(
                ".install-{}-{}.tmp",
                std::process::id(),
                dest.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("font")
            ));
            fs::copy(&pl.src, &tmp).map_err(|e| e.to_string())?;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644));
            fs::rename(&tmp, &dest).map_err(|e| e.to_string())?;
            Ok(())
        })();

        match res {
            Ok(()) => {
                pl.result = Some(if decision == Decision::Replace {
                    "replaced".into()
                } else {
                    "installed".into()
                });
                changed = true;
            }
            Err(err) => {
                pl.result = Some("error".into());
                pl.error = Some(err);
            }
        }
    }

    if changed && cache {
        let _ = rebuild_cache();
    }
    Ok(())
}

pub fn rebuild_cache() -> Result<i32, Refused> {
    let root = user_font_dir();
    guard(&[root.as_path()])?;
    if !root.is_dir() {
        return Ok(0);
    }
    let code = Command::new("fc-cache")
        .arg("--")
        .arg(&root)
        .output()
        .map(|o| o.status.code().unwrap_or(1))
        .unwrap_or(1);
    Ok(code)
}

// ---------------------------------------------------------------------------
// Delete (freedesktop Trash)
// ---------------------------------------------------------------------------

fn url_encode_path(path: &Path) -> String {
    let bytes = path.as_os_str().as_bytes();
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn local_iso_timestamp() -> String {
    // SAFETY: POSIX `time` + `localtime_r` + `strftime` with stack buffers.
    unsafe {
        let mut now: libc::time_t = 0;
        libc::time(&mut now);
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        let mut buf = [0u8; 32];
        let fmt = CString::new("%Y-%m-%dT%H:%M:%S").unwrap();
        let n = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), fmt.as_ptr(), &tm);
        if n > 0 {
            String::from_utf8_lossy(&buf[..n]).into_owned()
        } else {
            "2026-01-01T00:00:00".to_string()
        }
    }
}

fn rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    let c_src = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let c_dst = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            c_src.as_ptr(),
            libc::AT_FDCWD,
            c_dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if matches!(
        err.raw_os_error(),
        Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
    ) {
        if fs::symlink_metadata(dst).is_ok() {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        match fs::hard_link(src, dst) {
            Ok(()) => {
                let _ = fs::remove_file(src);
                return Ok(());
            }
            Err(le) if le.kind() == io::ErrorKind::AlreadyExists => {
                return Err(io::Error::from_raw_os_error(libc::EEXIST));
            }
            Err(le)
                if matches!(
                    le.raw_os_error(),
                    Some(libc::EPERM | libc::EOPNOTSUPP | libc::EXDEV | libc::ENOSYS)
                ) =>
            {
                if fs::symlink_metadata(dst).is_ok() {
                    return Err(io::Error::from_raw_os_error(libc::EEXIST));
                }
                return fs::rename(src, dst);
            }
            Err(le) => return Err(le),
        }
    }
    Err(err)
}

fn move_to_trash(path: &Path) -> Result<PathBuf, Refused> {
    validate_user_font_target(path)?;
    guard(&[path])?;
    let tdir = trash_dir();
    guard(&[tdir.as_path()])?;
    let files_dir = tdir.join("files");
    let info_dir = tdir.join("info");
    fs::create_dir_all(&files_dir).map_err(|e| Refused(e.to_string()))?;
    fs::create_dir_all(&info_dir).map_err(|e| Refused(e.to_string()))?;

    let base = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("font")
        .to_string();
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&base);
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir().unwrap_or_default().join(path)
    };
    let info_body = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        url_encode_path(&abs),
        local_iso_timestamp()
    );

    let mut n = 1u32;
    for _ in 0..10_000 {
        let name = if n == 1 {
            base.clone()
        } else {
            format!("{stem}.{n}{ext}")
        };
        let dest = files_dir.join(&name);
        if fs::symlink_metadata(&dest).is_ok() {
            n += 1;
            continue;
        }
        let info_path = info_dir.join(format!("{name}.trashinfo"));
        let mut info_file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&info_path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                n += 1;
                continue;
            }
            Err(e) => return Err(Refused(e.to_string())),
        };
        if let Err(e) = info_file.write_all(info_body.as_bytes()) {
            drop(info_file);
            let _ = fs::remove_file(&info_path);
            return Err(Refused(e.to_string()));
        }
        drop(info_file);

        match rename_noreplace(path, &dest) {
            Ok(()) => return Ok(dest),
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists
                    || e.raw_os_error() == Some(libc::EEXIST) =>
            {
                let _ = fs::remove_file(&info_path);
                n += 1;
                continue;
            }
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
                let copy_res = (|| -> io::Result<()> {
                    let mut src_f = OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(path)?;
                    let mut dst_f = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .custom_flags(libc::O_NOFOLLOW)
                        .mode(0o600)
                        .open(&dest)?;
                    io::copy(&mut src_f, &mut dst_f)?;
                    dst_f.sync_all()?;
                    Ok(())
                })();
                match copy_res {
                    Ok(()) => {
                        if let Err(re) = fs::remove_file(path) {
                            let _ = fs::remove_file(&dest);
                            let _ = fs::remove_file(&info_path);
                            return Err(Refused(re.to_string()));
                        }
                        return Ok(dest);
                    }
                    Err(ce) if ce.kind() == io::ErrorKind::AlreadyExists => {
                        let _ = fs::remove_file(&info_path);
                        n += 1;
                        continue;
                    }
                    Err(ce) => {
                        let _ = fs::remove_file(&dest);
                        let _ = fs::remove_file(&info_path);
                        return Err(Refused(ce.to_string()));
                    }
                }
            }
            Err(e) => {
                let _ = fs::remove_file(&info_path);
                return Err(Refused(e.to_string()));
            }
        }
    }
    Err(Refused("could not allocate unique trash slot".into()))
}

pub fn delete(files: &[String]) -> Result<Vec<(String, PathBuf)>, Refused> {
    let mut unique = Vec::new();
    for f in files {
        if !unique.contains(f) {
            unique.push(f.clone());
        }
    }
    let sys_files: Vec<&str> = unique
        .iter()
        .filter(|p| !is_user_file(Path::new(p)))
        .map(String::as_str)
        .collect();
    if !sys_files.is_empty() {
        return Err(Refused(format!(
            "system font files are read-only: {}",
            sys_files.join(", ")
        )));
    }
    for p_str in &unique {
        validate_user_font_target(Path::new(p_str))?;
    }
    let root = user_font_dir();
    guard(&[root.as_path()])?;
    let root_real = resolve_realpath(&root);
    let mut moved = Vec::new();

    for p_str in &unique {
        let p = Path::new(p_str);
        if fs::symlink_metadata(p).is_ok() {
            let dst = move_to_trash(p)?;
            moved.push((p_str.clone(), dst));
            let mut cur = p.parent().map(Path::to_path_buf);
            while let Some(d) = cur {
                if !inside(&d, &root) || resolve_realpath(&d) == root_real {
                    break;
                }
                if fs::remove_dir(&d).is_err() {
                    break;
                }
                cur = d.parent().map(Path::to_path_buf);
            }
        }
    }

    let hid = hidden_files();
    if unique.iter().any(|p| hid.contains(p)) {
        let kept: Vec<String> = hid.into_iter().filter(|p| !unique.contains(p)).collect();
        write_hidden(&kept)?;
    }
    if !moved.is_empty() {
        let _ = rebuild_cache();
    }
    Ok(moved)
}

// ---------------------------------------------------------------------------
// Summary for --status
// ---------------------------------------------------------------------------

pub fn summary() -> Map<String, Value> {
    let faces = all_faces();
    let fams = build_families(&faces);
    let all_fam_faces: Vec<&Face> = fams.values().flat_map(|fam| fam.faces.iter()).collect();
    let user_files: HashSet<&str> = all_fam_faces
        .iter()
        .filter(|f| f.user)
        .map(|f| f.file.as_str())
        .collect();
    let system_files: HashSet<&str> = all_fam_faces
        .iter()
        .filter(|f| !f.user)
        .map(|f| f.file.as_str())
        .collect();

    let mut m = Map::new();
    m.insert("families".into(), json!(fams.len()));
    m.insert("faces".into(), json!(all_fam_faces.len()));
    m.insert("user_files".into(), json!(user_files.len()));
    m.insert("system_files".into(), json!(system_files.len()));
    m.insert("hidden_files".into(), json!(hidden_files().len()));
    m.insert(
        "hidden_file".into(),
        json!(hidden_file().to_string_lossy().into_owned()),
    );
    m.insert(
        "user_font_dir".into(),
        json!(user_font_dir().to_string_lossy().into_owned()),
    );
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static ENV_LOCK: Mutex<()> = Mutex::new(());
    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn with_fenced_home<F: FnOnce(&Path)>(f: F) {
        let _g = ENV_LOCK.lock().unwrap();
        let tmp = env::temp_dir().join(format!(
            "nfua-rust-lab-fontdb-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let prev_home = env::var_os("HOME");
        let prev_cfg = env::var_os("XDG_CONFIG_HOME");
        let prev_data = env::var_os("XDG_DATA_HOME");
        let prev_test = env::var_os("NFUA_FONTMGR_TEST");

        env::set_var("HOME", &tmp);
        env::set_var("XDG_CONFIG_HOME", tmp.join(".config"));
        env::set_var("XDG_DATA_HOME", tmp.join(".local/share"));
        env::set_var("NFUA_FONTMGR_TEST", "1");

        f(&tmp);

        match prev_home {
            Some(v) => env::set_var("HOME", v),
            None => env::remove_var("HOME"),
        }
        match prev_cfg {
            Some(v) => env::set_var("XDG_CONFIG_HOME", v),
            None => env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev_data {
            Some(v) => env::set_var("XDG_DATA_HOME", v),
            None => env::remove_var("XDG_DATA_HOME"),
        }
        match prev_test {
            Some(v) => env::set_var("NFUA_FONTMGR_TEST", v),
            None => env::remove_var("NFUA_FONTMGR_TEST"),
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_hide_show_xml_roundtrip_and_cleanup() {
        with_fenced_home(|_tmp| {
            assert!(hidden_files().is_empty());
            let p1 = "/usr/share/fonts/truetype/test/Sample.ttf".to_string();
            let p2 = "/usr/share/fonts/truetype/test/Wild[1].ttf".to_string();
            write_hidden(&[p1.clone(), p2.clone()]).unwrap();
            assert!(hidden_file().is_file());
            let read_back = hidden_files();
            assert_eq!(read_back.len(), 2);
            assert!(read_back.contains(&p1));
            assert!(read_back.contains(&p2));

            // fonts.conf must NEVER be created or touched
            let fonts_conf = config_home().join("fontconfig/fonts.conf");
            assert!(!fonts_conf.exists());

            show_all().unwrap();
            assert!(!hidden_file().exists());
            assert!(hidden_files().is_empty());
        });
    }

    #[test]
    fn test_hidden_font_stays_hidden_whatever_the_working_directory() {
        with_fenced_home(|tmp| {
            let sys = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
            if !Path::new(sys).is_file() || Command::new("fc-list").arg("--version").output().is_err() {
                return; // no fontconfig / sample font on this machine
            }
            // An old-style glob file is migrated to exact file patterns.
            let path = hidden_file();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(
                &path,
                format!("<fontconfig><selectfont><rejectfont><glob>{sys}</glob></rejectfont></selectfont></fontconfig>\n"),
            )
            .unwrap();
            assert!(migrate_hidden_globs());
            let text = fs::read_to_string(&path).unwrap();
            assert!(!text.contains("<glob>"), "{text}");
            assert_eq!(hidden_files(), vec![sys.to_string()]);
            assert!(!migrate_hidden_globs(), "second run has nothing to do");

            // cwd `/` and `/usr` are ancestors of the font: the old glob form failed there.
            for cwd in ["/", "/usr", "/usr/share/fonts", "/tmp"] {
                let out = Command::new("fc-list")
                    .args(["--format", "%{file}\\n"])
                    .current_dir(cwd)
                    .env("XDG_CACHE_HOME", tmp.join(".cache"))
                    .output()
                    .unwrap();
                let listed = String::from_utf8_lossy(&out.stdout);
                assert!(
                    !listed.lines().any(|l| l == sys),
                    "hidden font still listed by fc-list run from {cwd}"
                );
            }
        });
    }

    #[test]
    fn test_delete_refuses_system_and_trashes_user_font() {
        with_fenced_home(|tmp| {
            // System file refusal
            let sys = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf".to_string();
            let err = delete(&[sys]).unwrap_err();
            assert!(err.0.contains("read-only"));

            // User file moved to Trash + empty family folder removed
            let fam_dir = user_font_dir().join("TestFamily");
            fs::create_dir_all(&fam_dir).unwrap();
            let font_path = fam_dir.join("TestFont.ttf");
            fs::write(&font_path, b"dummy").unwrap();
            let moved = delete(&[font_path.to_string_lossy().into_owned()]).unwrap();
            assert_eq!(moved.len(), 1);
            assert!(!font_path.exists());
            assert!(!fam_dir.exists());
            assert!(moved[0].1.is_file());
            let info_path = tmp
                .join(".local/share/Trash/info")
                .join(format!(
                    "{}.trashinfo",
                    moved[0].1.file_name().unwrap().to_str().unwrap()
                ));
            assert!(info_path.is_file());
            let info_text = fs::read_to_string(&info_path).unwrap();
            assert!(info_text.contains("[Trash Info]"));
            assert!(info_text.contains("DeletionDate="));
        });
    }

    #[test]
    fn test_sfnt_info_on_system_font() {
        let faces = installed_faces();
        if let Some(first) = faces.iter().find(|f| f.file.ends_with(".ttf") || f.file.ends_with(".otf")) {
            let info = font_info(&first.file, first.index);
            assert!(!info.outlines.is_empty() || !info.family.is_empty());
            assert!(!kind_text(&info, &first.file).is_empty());
        }
    }

    #[test]
    fn test_guard_blocks_outside_writes() {
        with_fenced_home(|_tmp| {
            let outside = Path::new("/tmp/not-inside-home/test.ttf");
            assert!(guard(&[outside]).is_err());
        });
    }

    #[test]
    fn test_plan_install_replace_hide_and_delete_fenced() {
        with_fenced_home(|tmp| {
            let src_sys = installed_faces()
                .into_iter()
                .find(|f| f.file.ends_with(".ttf") && Path::new(&f.file).is_file());
            let Some(sys_face) = src_sys else {
                return;
            };
            let stage_dir = tmp.join("staging");
            fs::create_dir_all(&stage_dir).unwrap();
            let staged = stage_dir.join("MySampleFont.ttf");
            fs::copy(&sys_face.file, &staged).unwrap();

            // Fresh install against empty face list -> no conflict
            let mut plans = plan_install(std::slice::from_ref(&staged), Some(&[]));
            assert_eq!(plans.len(), 1);
            assert!(plans[0].valid());
            assert_eq!(plans[0].conflict, None);
            install(&mut plans, false).unwrap();
            assert_eq!(plans[0].result.as_deref(), Some("installed"));
            let installed_path = plans[0].dest.clone().unwrap();
            assert!(installed_path.is_file());
            assert!(is_user_file(&installed_path));

            // Second plan against installed face -> User conflict
            let mut installed_faces_list = scan_file(&installed_path);
            for f in &mut installed_faces_list {
                f.user = true;
            }
            let mut plans2 = plan_install(std::slice::from_ref(&staged), Some(&installed_faces_list));
            assert_eq!(plans2[0].conflict, Some(Conflict::User));
            plans2[0].decision = Some(Decision::Replace);
            install(&mut plans2, false).unwrap();
            assert_eq!(plans2[0].result.as_deref(), Some("replaced"));
            assert!(installed_path.is_file());

            // Hide and verify conf.d XML
            let pstr = installed_path.to_string_lossy().into_owned();
            hide(std::slice::from_ref(&pstr)).unwrap();
            assert!(hidden_files().contains(&pstr));
            show(std::slice::from_ref(&pstr)).unwrap();
            assert!(!hidden_files().contains(&pstr));

            // Delete user font -> Trash + family dir removed
            let moved = delete(std::slice::from_ref(&pstr)).unwrap();
            assert_eq!(moved.len(), 1);
            assert!(!installed_path.exists());
            assert!(moved[0].1.is_file());
        });
    }

    #[test]
    fn test_safe_folder_name_and_metadata_helpers() {
        assert_eq!(safe_folder_name("  ..My/Font.. "), "My_Font");
        assert_eq!(safe_folder_name("..."), "Font");
        assert_eq!(kind_name("test.otf"), "OpenType");
        assert_eq!(kind_name("test.ttf"), "TrueType");
        assert_eq!(kind_name("test.woff2"), "WOFF2");
        let inf = FontInfo {
            layout: true,
            signed: true,
            outlines: "TrueType".into(),
            ..Default::default()
        };
        assert_eq!(
            kind_text(&inf, "a.ttf"),
            "OpenType Layout, Digitally Signed, TrueType Outlines"
        );
    }

    #[test]
    fn test_laser10_hardening_fc_parse_symlinks_xml_and_trash() {
        with_fenced_home(|tmp| {
            // 1. parse_fc_output requires exact 16 fields and clean absolute regular font file
            let valid_font = tmp.join("good/MyFont.ttf");
            fs::create_dir_all(valid_font.parent().unwrap()).unwrap();
            fs::write(&valid_font, b"dummy").unwrap();
            let non_font = tmp.join("good/notes.txt");
            fs::write(&non_font, b"secret").unwrap();
            let line_ok = format!(
                "MyFont\x1fRegular\x1f{}\x1f0\x1fTrueType\x1fFOUN\x1ffalse\x1f65536\x1f80\x1f0\x1f100\x1f0\x1fMyFont\x1ffalse\x1fen\x1fMyFont\n",
                valid_font.display()
            );
            let line_17 = format!(
                "My\x1fFont\x1fRegular\x1f{}\x1f0\x1fTrueType\x1fFOUN\x1ffalse\x1f65536\x1f80\x1f0\x1f100\x1f0\x1fMyFont\x1ffalse\x1fen\x1fMyFont\n",
                valid_font.display()
            );
            let line_nonfont = format!(
                "MyFont\x1fRegular\x1f{}\x1f0\x1fTrueType\x1fFOUN\x1ffalse\x1f65536\x1f80\x1f0\x1f100\x1f0\x1fMyFont\x1ffalse\x1fen\x1fMyFont\n",
                non_font.display()
            );
            let line_traversal = "MyFont\x1fRegular\x1f/tmp/../etc/x.ttf\x1f0\x1fTrueType\x1fFOUN\x1ffalse\x1f65536\x1f80\x1f0\x1f100\x1f0\x1fMyFont\x1ffalse\x1fen\x1fMyFont\n";
            let parsed = parse_fc_output(&format!("{line_ok}{line_17}{line_nonfont}{line_traversal}"), false);
            assert_eq!(parsed.len(), 1);
            assert_eq!(parsed[0].file, valid_font.to_string_lossy());

            // 2. delete() & move_to_trash() refuse folders, roots, symlinks, and non-fonts
            let udir = user_font_dir();
            let fam = udir.join("MyFam");
            fs::create_dir_all(&fam).unwrap();
            let nonf = fam.join("readme.txt");
            fs::write(&nonf, b"txt").unwrap();
            let link_font = fam.join("link.ttf");
            std::os::unix::fs::symlink(&valid_font, &link_font).unwrap();
            assert!(delete(&[udir.to_string_lossy().into_owned()]).is_err());
            assert!(delete(&[fam.to_string_lossy().into_owned()]).is_err());
            assert!(delete(&[nonf.to_string_lossy().into_owned()]).is_err());
            assert!(delete(&[link_font.to_string_lossy().into_owned()]).is_err());
            assert!(move_to_trash(&fam).is_err());
            assert!(move_to_trash(&nonf).is_err());

            // 3. Trash collision checking Trash/files too (orphaned file without .trashinfo)
            let orphan = trash_dir().join("files/Dup.ttf");
            fs::create_dir_all(orphan.parent().unwrap()).unwrap();
            fs::write(&orphan, b"KEEP_ORPHAN").unwrap();
            let dup_font = fam.join("Dup.ttf");
            fs::write(&dup_font, b"TRASHED_FONT").unwrap();
            let trashed = delete(&[dup_font.to_string_lossy().into_owned()]).unwrap();
            assert_eq!(fs::read(&orphan).unwrap(), b"KEEP_ORPHAN");
            assert_ne!(trashed[0].1, orphan);
            assert_eq!(fs::read(&trashed[0].1).unwrap(), b"TRASHED_FONT");

            // 4. font_files never follows symlinked folders or loops
            let walk_root = tmp.join("walk");
            let real_sub = walk_root.join("sub");
            let secret_dir = tmp.join("secret_dir");
            fs::create_dir_all(&real_sub).unwrap();
            fs::create_dir_all(&secret_dir).unwrap();
            fs::write(real_sub.join("a.ttf"), b"a").unwrap();
            fs::write(secret_dir.join("secret.ttf"), b"s").unwrap();
            std::os::unix::fs::symlink(&secret_dir, walk_root.join("sym_sub")).unwrap();
            let found = font_files(&[walk_root]);
            assert_eq!(found, vec![real_sub.join("a.ttf")]);

            // 5. write_hidden refuses XML control chars and escapes \r as &#13;
            assert!(write_hidden(&["/usr/share/fonts/bad\x01.ttf".to_string()]).is_err());
            let cr_path = "/usr/share/fonts/Has\rCR.ttf".to_string();
            write_hidden(std::slice::from_ref(&cr_path)).unwrap();
            let xml = fs::read_to_string(hidden_file()).unwrap();
            assert!(xml.contains("&#13;"));
            assert_eq!(hidden_files(), vec![cr_path]);
        });
    }
}
