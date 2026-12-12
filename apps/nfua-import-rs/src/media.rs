//! Media classification, EXIF/MP4/filename timestamps, and stem-based bundling matching `nfua_import/media.py`.

use crate::sha256::open_nofollow;
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const PHOTO_EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "heic", "heif", "hif", "avif", "png", "gif", "webp", "bmp", "tif",
    "tiff", "dng", "cr2", "cr3", "crw", "nef", "nrw", "arw", "srf", "sr2", "orf", "rw2", "raf",
    "srw", "pef", "x3f", "3fr", "erf", "kdc", "mrw", "rwl", "iiq", "jxl",
];

pub const VIDEO_EXTS: &[&str] = &[
    "mp4", "m4v", "mov", "qt", "3gp", "3g2", "avi", "mkv", "webm", "mts", "m2ts", "mpg", "mpeg",
    "wmv", "insv", "lrv",
];

pub const SIDECAR_EXTS: &[&str] = &["aae", "xmp", "thm"];

pub const RAW_EXTS: &[&str] = &[
    "dng", "cr2", "cr3", "crw", "nef", "nrw", "arw", "srf", "sr2", "orf", "rw2", "raf", "srw",
    "pef", "x3f", "3fr", "erf", "kdc", "mrw", "rwl", "iiq",
];

pub const MAIN_ORDER: &[&str] = &[
    "heic", "heif", "hif", "jpg", "jpeg", "jpe", "avif", "jxl", "png", "webp", "tif", "tiff",
    "gif", "bmp",
];

pub const SKIP_DIRS: &[&str] = &[
    "android",
    ".thumbnails",
    ".trash",
    ".trashes",
    ".spotlight-v100",
    ".fseventsd",
    "lost.dir",
    "$recycle.bin",
    "system volume information",
    ".cache",
    "cache",
    "thumbnails",
    "misc",
    "photodata",
    "itunes_control",
    ".mobilebackups",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Photo,
    Video,
    Sidecar,
}

#[derive(Debug, Clone)]
pub struct ScannedFile {
    pub rel: String,
    pub name: String,
    pub size: u64,
    pub mtime: Option<f64>,
    pub uri: String,
    pub path: Option<PathBuf>,
    pub time: Option<f64>,
    pub time_src: Option<String>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Bundle {
    pub key: String,
    pub kind: String, // "photo" | "video"
    pub main: ScannedFile,
    pub files: Vec<ScannedFile>,
    pub size: u64,
    pub time: f64,
    pub time_src: String,
    pub live: bool,
    pub raw_pair: bool,
    pub is_new: bool,
    pub selected: bool,
}

pub fn ext(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((_, e)) => e.to_ascii_lowercase(),
        None => String::new(),
    }
}

pub fn stem(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((s, _)) => s.to_ascii_lowercase(),
        None => name.to_ascii_lowercase(),
    }
}

pub fn file_kind(name: &str) -> Option<FileKind> {
    let e = ext(name);
    if PHOTO_EXTS.contains(&e.as_str()) {
        Some(FileKind::Photo)
    } else if VIDEO_EXTS.contains(&e.as_str()) {
        Some(FileKind::Video)
    } else if SIDECAR_EXTS.contains(&e.as_str()) {
        Some(FileKind::Sidecar)
    } else {
        None
    }
}

pub fn skip_dir(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    SKIP_DIRS.contains(&low.as_str()) || low.starts_with(".trash")
}

fn current_local_year() -> i32 {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&now, &mut tm);
    }
    tm.tm_year + 1900
}

fn is_leap(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0)
}

fn days_in_month(y: i32, m: i32) -> i32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => if is_leap(y) { 29 } else { 28 },
        _ => 0,
    }
}

pub fn make_local_timestamp(y: i32, mo: i32, d: i32, hh: i32, mm: i32, ss: i32) -> Option<f64> {
    if !(1..=12).contains(&mo) || !(1..=days_in_month(y, mo)).contains(&d) {
        return None;
    }
    if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) || !(0..=59).contains(&ss) {
        return None;
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = y - 1900;
    tm.tm_mon = mo - 1;
    tm.tm_mday = d;
    tm.tm_hour = hh;
    tm.tm_min = mm;
    tm.tm_sec = ss;
    tm.tm_isdst = -1;
    let t = unsafe { libc::mktime(&mut tm) };
    if t == -1 {
        None
    } else {
        Some(t as f64)
    }
}

fn parse_digits(bytes: &[u8], pos: usize, len: usize) -> Option<i32> {
    if pos + len > bytes.len() {
        return None;
    }
    let mut v = 0i32;
    for &b in &bytes[pos..pos + len] {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (b - b'0') as i32;
    }
    Some(v)
}

/// Extract local timestamp from a filename like `PXL_20261101_101500123.jpg` or `IMG_2026-11-01.jpg`.
pub fn name_time(name: &str) -> Option<f64> {
    let b = name.as_bytes();
    let max_year = current_local_year() + 1;
    for i in 0..b.len() {
        if i > 0 && b[i - 1].is_ascii_digit() {
            continue;
        }
        let Some(y) = parse_digits(b, i, 4) else {
            continue;
        };
        if !(1900..=2099).contains(&y) {
            continue;
        }
        let mut p = i + 4;
        if p < b.len() && matches!(b[p], b'-' | b'_' | b'.') {
            p += 1;
        }
        let Some(mo) = parse_digits(b, p, 2) else {
            continue;
        };
        if !(1..=12).contains(&mo) {
            continue;
        }
        p += 2;
        if p < b.len() && matches!(b[p], b'-' | b'_' | b'.') {
            p += 1;
        }
        let Some(d) = parse_digits(b, p, 2) else {
            continue;
        };
        if !(1..=31).contains(&d) {
            continue;
        }
        p += 2;

        // Optional time part
        let mut hh = 12;
        let mut mm = 0;
        let mut ss = 0;
        let mut end = p;

        let mut tp = p;
        if tp < b.len() && matches!(b[tp], b'-' | b'_' | b' ' | b'T' | b'.') {
            tp += 1;
        }
        if let Some(h) = parse_digits(b, tp, 2) {
            if (0..=23).contains(&h) {
                let mut mp = tp + 2;
                if mp < b.len() && matches!(b[mp], b'-' | b'_' | b'.' | b':') {
                    mp += 1;
                }
                if let Some(m) = parse_digits(b, mp, 2) {
                    if (0..=59).contains(&m) {
                        let mut sp = mp + 2;
                        if sp < b.len() && matches!(b[sp], b'-' | b'_' | b'.' | b':') {
                            sp += 1;
                        }
                        if let Some(s) = parse_digits(b, sp, 2) {
                            if (0..=59).contains(&s) {
                                let mut ep = sp + 2;
                                let mut ms_cnt = 0;
                                while ep < b.len() && b[ep].is_ascii_digit() && ms_cnt < 3 {
                                    ep += 1;
                                    ms_cnt += 1;
                                }
                                if ep >= b.len() || !b[ep].is_ascii_digit() {
                                    hh = h;
                                    mm = m;
                                    ss = s;
                                    end = ep;
                                }
                            }
                        }
                    }
                }
            }
        }

        if end < b.len() && b[end].is_ascii_digit() {
            continue;
        }
        if !(1990..=max_year).contains(&y) {
            return None;
        }
        return make_local_timestamp(y, mo, d, hh, mm, ss);
    }
    None
}

// ---- TIFF / EXIF -----------------------------------------------------------

fn read_u16(data: &[u8], off: usize, le: bool) -> Option<u16> {
    let s = data.get(off..off + 2)?;
    Some(if le {
        u16::from_le_bytes([s[0], s[1]])
    } else {
        u16::from_be_bytes([s[0], s[1]])
    })
}

fn read_u32(data: &[u8], off: usize, le: bool) -> Option<u32> {
    let s = data.get(off..off + 4)?;
    Some(if le {
        u32::from_le_bytes([s[0], s[1], s[2], s[3]])
    } else {
        u32::from_be_bytes([s[0], s[1], s[2], s[3]])
    })
}

type IfdEntry = (u16, u32, [u8; 4]);

fn parse_ifd(data: &[u8], base: usize, off: usize, le: bool) -> (HashMap<u16, IfdEntry>, u32) {
    let mut tags = HashMap::new();
    let Some(p) = base.checked_add(off) else {
        return (tags, 0);
    };
    let Some(n) = read_u16(data, p, le) else {
        return (tags, 0);
    };
    if n > 512 {
        return (tags, 0);
    }
    for k in 0..n as usize {
        let q = p + 2 + 12 * k;
        if q + 12 > data.len() {
            break;
        }
        if let (Some(tag), Some(typ), Some(cnt)) =
            (read_u16(data, q, le), read_u16(data, q + 2, le), read_u32(data, q + 4, le))
        {
            let raw = [data[q + 8], data[q + 9], data[q + 10], data[q + 11]];
            tags.insert(tag, (typ, cnt, raw));
        }
    }
    let q = p + 2 + 12 * (n as usize);
    let nxt = read_u32(data, q, le).unwrap_or(0);
    (tags, nxt)
}

fn ifd_ascii(data: &[u8], base: usize, ent: (u16, u32, [u8; 4]), le: bool) -> Option<String> {
    let (typ, cnt, raw) = ent;
    if typ != 2 {
        return None;
    }
    let slice = if cnt <= 4 {
        &raw[..(cnt as usize)]
    } else {
        let off = if le {
            u32::from_le_bytes(raw)
        } else {
            u32::from_be_bytes(raw)
        } as usize;
        let start = base.checked_add(off)?;
        let end = start.checked_add(cnt as usize)?.min(data.len());
        if start >= data.len() {
            return None;
        }
        &data[start..end]
    };
    let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    Some(String::from_utf8_lossy(&slice[..nul]).trim().to_string())
}

fn ifd_long(ent: (u16, u32, [u8; 4]), le: bool) -> u32 {
    let (typ, _, raw) = ent;
    if typ == 3 {
        if le {
            u16::from_le_bytes([raw[0], raw[1]]) as u32
        } else {
            u16::from_be_bytes([raw[0], raw[1]]) as u32
        }
    } else if le {
        u32::from_le_bytes(raw)
    } else {
        u32::from_be_bytes(raw)
    }
}

fn parse_exif_datetime(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let y = parse_digits(b, 0, 4)?;
    let mo = parse_digits(b, 5, 2)?;
    let d = parse_digits(b, 8, 2)?;
    let hh = parse_digits(b, 11, 2)?;
    let mm = parse_digits(b, 14, 2)?;
    let ss = parse_digits(b, 17, 2)?;
    make_local_timestamp(y, mo, d, hh, mm, ss)
}

#[derive(Debug, Clone, Default)]
pub struct ExifInfo {
    pub time: Option<f64>,
    pub thumb: Option<(usize, usize)>,
}

pub fn exif(data: &[u8]) -> ExifInfo {
    let limit = data.len().min(4 << 20);
    let hay = &data[..limit];
    for sig in [b"II*\x00".as_slice(), b"MM\x00*".as_slice()] {
        let mut search_from = 0usize;
        while search_from + 4 <= hay.len() {
            let Some(rel) = hay[search_from..].windows(4).position(|w| w == sig) else {
                break;
            };
            let base = search_from + rel;
            search_from = base + 1;
            let le = &hay[base..base + 2] == b"II";
            let Some(off) = read_u32(data, base + 4, le) else {
                continue;
            };
            let (ifd0, nxt) = parse_ifd(data, base, off as usize, le);
            if ifd0.is_empty() {
                continue;
            }
            let mut when: Option<String> = None;
            if let Some(&sub_ent) = ifd0.get(&0x8769) {
                let (sub, _) = parse_ifd(data, base, ifd_long(sub_ent, le) as usize, le);
                for tag in [0x9003u16, 0x9004u16] {
                    if let Some(&ent) = sub.get(&tag) {
                        if let Some(s) = ifd_ascii(data, base, ent, le) {
                            if !s.is_empty() {
                                when = Some(s);
                                break;
                            }
                        }
                    }
                }
            }
            if when.is_none() {
                if let Some(&ent) = ifd0.get(&0x0132) {
                    when = ifd_ascii(data, base, ent, le).filter(|s| !s.is_empty());
                }
            }
            let mut thumb = None;
            if nxt != 0 {
                let (ifd1, _) = parse_ifd(data, base, nxt as usize, le);
                if let (Some(&s_ent), Some(&n_ent)) = (ifd1.get(&0x0201), ifd1.get(&0x0202)) {
                    let s = ifd_long(s_ent, le) as usize;
                    let n = ifd_long(n_ent, le) as usize;
                    if n > 0 {
                        if let Some(end) = base.checked_add(s).and_then(|v| v.checked_add(n)) {
                            if end <= data.len() {
                                thumb = Some((base + s, n));
                            }
                        }
                    }
                }
            }
            let t = when.as_deref().and_then(parse_exif_datetime);
            if t.is_some() || thumb.is_some() {
                return ExifInfo { time: t, thumb };
            }
        }
    }
    ExifInfo::default()
}

pub fn exif_thumb(data: &[u8]) -> Option<&[u8]> {
    let info = exif(data);
    let (s, n) = info.thumb?;
    let slice = data.get(s..s + n)?;
    if slice.len() >= 2 && slice[0] == 0xff && slice[1] == 0xd8 {
        Some(slice)
    } else {
        None
    }
}

/// Read creation time from a local MP4 / MOV (`moov/mvhd`, seconds since 1904 UTC).
pub fn mp4_time(path: &Path) -> Option<f64> {
    const MAX_MP4_BOXES: usize = 1024;
    let mut f = open_nofollow(path).ok()?;
    let size = f.metadata().ok()?.len();
    let mut pos: u64 = 0;
    for _ in 0..MAX_MP4_BOXES {
        if pos + 8 > size {
            break;
        }
        f.seek(SeekFrom::Start(pos)).ok()?;
        let mut hdr = [0u8; 16];
        let got = f.read(&mut hdr).ok()?;
        if got < 8 {
            return None;
        }
        let n32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let typ = &hdr[4..8];
        let (n, head): (u64, u64) = if n32 == 1 {
            if got < 16 {
                return None;
            }
            (
                u64::from_be_bytes([
                    hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
                ]),
                16,
            )
        } else if n32 == 0 {
            (size - pos, 8)
        } else {
            (n32, 8)
        };
        if n < head {
            return None;
        }
        if typ == b"moov" {
            f.seek(SeekFrom::Start(pos + head)).ok()?;
            let to_read = (n - head).min(1 << 20) as usize;
            let mut body = vec![0u8; to_read];
            let r = f.read(&mut body).ok()?;
            body.truncate(r);
            let i = body.windows(4).position(|w| w == b"mvhd")?;
            if i < 4 || i + 12 > body.len() {
                return None;
            }
            let ver = body[i + 4];
            let secs = if ver == 1 {
                if i + 16 > body.len() {
                    return None;
                }
                u64::from_be_bytes([
                    body[i + 8],
                    body[i + 9],
                    body[i + 10],
                    body[i + 11],
                    body[i + 12],
                    body[i + 13],
                    body[i + 14],
                    body[i + 15],
                ])
            } else {
                u32::from_be_bytes([body[i + 8], body[i + 9], body[i + 10], body[i + 11]]) as u64
            };
            if secs < 86400 * 365 * 70 {
                return None;
            }
            return Some((secs as i64 - 2_082_844_800) as f64);
        }
        pos = pos.checked_add(n)?;
    }
    None
}

pub fn local_time(path: &Path, name: &str) -> (Option<f64>, Option<&'static str>) {
    match file_kind(name) {
        Some(FileKind::Photo) => {
            if let Ok(mut f) = open_nofollow(path) {
                let mut buf = vec![0u8; 512 * 1024];
                if let Ok(n) = f.read(&mut buf) {
                    buf.truncate(n);
                    if let Some(t) = exif(&buf).time {
                        return (Some(t), Some("exif"));
                    }
                }
            }
            (None, None)
        }
        Some(FileKind::Video) => {
            if let Some(t) = mp4_time(path) {
                return (Some(t), Some("video"));
            }
            (None, None)
        }
        _ => (None, None),
    }
}

pub fn bundles(items: &[ScannedFile]) -> Vec<Bundle> {
    let mut by: BTreeMap<(String, String), Vec<ScannedFile>> = BTreeMap::new();
    for it in items {
        if file_kind(&it.name).is_none() {
            continue;
        }
        let folder = match it.rel.rsplit_once('/') {
            Some((f, _)) => f.to_string(),
            None => String::new(),
        };
        by.entry((folder, stem(&it.name)))
            .or_default()
            .push(it.clone());
    }

    let mut out = Vec::new();
    for ((folder, st), mut files) in by {
        let photos: Vec<&ScannedFile> = files
            .iter()
            .filter(|f| file_kind(&f.name) == Some(FileKind::Photo))
            .collect();
        let videos: Vec<&ScannedFile> = files
            .iter()
            .filter(|f| file_kind(&f.name) == Some(FileKind::Video))
            .collect();
        if photos.is_empty() && videos.is_empty() {
            continue;
        }
        let (main_file, bkind) = if !photos.is_empty() {
            let mut sorted_p = photos.clone();
            sorted_p.sort_by(|a, b| {
                let ea = ext(&a.name);
                let eb = ext(&b.name);
                let ia = MAIN_ORDER.iter().position(|&x| x == ea).unwrap_or(99);
                let ib = MAIN_ORDER.iter().position(|&x| x == eb).unwrap_or(99);
                ia.cmp(&ib).then_with(|| a.name.cmp(&b.name))
            });
            (sorted_p[0].clone(), "photo".to_string())
        } else {
            let mut sorted_v = videos.clone();
            sorted_v.sort_by(|a, b| a.name.cmp(&b.name));
            (sorted_v[0].clone(), "video".to_string())
        };

        let (when, src) = if let Some(t) = main_file.time {
            (t, main_file.time_src.clone().unwrap_or_else(|| "exif".into()))
        } else if let Some(t) = name_time(&main_file.name) {
            (t, "name".to_string())
        } else {
            (main_file.mtime.unwrap_or(0.0), "modified".to_string())
        };

        let live = !photos.is_empty() && !videos.is_empty();
        let raw_pair = photos.len() > 1 && photos.iter().any(|p| RAW_EXTS.contains(&ext(&p.name).as_str()));

        let main_rel = main_file.rel.clone();
        files.sort_by(|a, b| {
            let am = a.rel != main_rel;
            let bm = b.rel != main_rel;
            am.cmp(&bm).then_with(|| a.name.cmp(&b.name))
        });

        let size: u64 = files.iter().map(|f| f.size).sum();
        let key = if folder.is_empty() {
            st
        } else {
            format!("{folder}/{st}")
        };
        out.push(Bundle {
            key,
            kind: bkind,
            main: main_file,
            files,
            size,
            time: when,
            time_src: src,
            live,
            raw_pair,
            is_new: true,
            selected: true,
        });
    }

    out.sort_by(|a, b| {
        b.time
            .partial_cmp(&a.time)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.key.cmp(&a.key))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_name_time_variants() {
        assert!(name_time("PXL_20261101_101500123.jpg").is_some());
        assert!(name_time("IMG_2026-11-05_18-00-00.jpg").is_some());
        assert!(name_time("Screenshot_20261106_090000.png").is_some());
        assert!(name_time("IMG_0001.JPG").is_none());
    }

    #[test]
    fn test_bundles_live_photo_and_orphan_sidecar() {
        let items = vec![
            ScannedFile {
                rel: "DCIM/IMG_0001.HEIC".into(),
                name: "IMG_0001.HEIC".into(),
                size: 1000,
                mtime: Some(1_700_000_000.0),
                uri: "afc://u/DCIM/IMG_0001.HEIC".into(),
                path: None,
                time: None,
                time_src: None,
            },
            ScannedFile {
                rel: "DCIM/IMG_0001.MOV".into(),
                name: "IMG_0001.MOV".into(),
                size: 2000,
                mtime: Some(1_700_000_000.0),
                uri: "afc://u/DCIM/IMG_0001.MOV".into(),
                path: None,
                time: None,
                time_src: None,
            },
            ScannedFile {
                rel: "DCIM/IMG_O999.AAE".into(),
                name: "IMG_O999.AAE".into(),
                size: 100,
                mtime: Some(1_700_000_000.0),
                uri: "afc://u/DCIM/IMG_O999.AAE".into(),
                path: None,
                time: None,
                time_src: None,
            },
        ];
        let b = bundles(&items);
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].kind, "photo");
        assert!(b[0].live);
        assert_eq!(b[0].size, 3000);
        assert_eq!(b[0].files.len(), 2);
    }
}
