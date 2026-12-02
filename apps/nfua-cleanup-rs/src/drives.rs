//! Local Linux drive discovery matching `nfua_cleanup/drives.py`.
//!
//! Reads `<proc>/self/mountinfo` and `<root>/dev/disk/by-label`. Network shares,
//! NTFS/FAT, snaps, and pseudo filesystems are never offered.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::guard;
use crate::model::{Ctx, DriveInfo};

const LOCAL_FS: &[&str] = &[
    "ext2", "ext3", "ext4", "btrfs", "xfs", "f2fs", "jfs", "reiserfs", "zfs", "bcachefs", "nilfs2",
];

const SKIP_PREFIXES: &[&str] = &["/snap/", "/var/snap/", "/proc", "/sys", "/run/user/"];

/// Unescape mountinfo / by-label octal (`\040`) and hex (`\x20`) escapes.
pub fn unescape(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if i + 3 < bytes.len() && bytes[i + 1] == b'x' {
                if let Ok(v) = u8::from_str_radix(&s[i + 2..i + 4], 16) {
                    out.push(v);
                    i += 4;
                    continue;
                }
            }
            if i + 3 < bytes.len()
                && bytes[i + 1].is_ascii_digit()
                && bytes[i + 2].is_ascii_digit()
                && bytes[i + 3].is_ascii_digit()
            {
                if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 4], 8) {
                    out.push(v);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Map device path -> filesystem label from `<root>/dev/disk/by-label`.
pub fn labels(ctx: &Ctx) -> HashMap<String, String> {
    let folder = ctx.at("/dev/disk/by-label");
    let mut out = HashMap::new();
    let Ok(rd) = fs::read_dir(&folder) else {
        return out;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Ok(target) = fs::read_link(entry.path()) {
            let joined = Path::new("/dev/disk/by-label").join(target);
            let norm = guard::normpath(&joined.to_string_lossy());
            out.insert(norm, unescape(&name));
        }
    }
    out
}

/// Parse `<proc>/self/mountinfo` into `(mount_point, fstype, source)` for local Linux filesystems.
pub fn mounts(ctx: &Ctx) -> Vec<(String, String, String)> {
    let path = Path::new(&ctx.proc).join("self").join("mountinfo");
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut seen: HashMap<(String, String), (String, String, String)> = HashMap::new();
    for line in text.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let lf: Vec<&str> = left.split_whitespace().collect();
        let rf: Vec<&str> = right.split_whitespace().collect();
        if lf.len() < 5 || rf.len() < 2 {
            continue;
        }
        let mp = unescape(lf[4]);
        let fstype = rf[0].to_string();
        let src = unescape(rf[1]);
        if !LOCAL_FS.contains(&fstype.as_str()) {
            continue;
        }
        if SKIP_PREFIXES.iter().any(|p| mp.starts_with(p)) {
            continue;
        }
        let key = (src.clone(), lf[2].to_string());
        match seen.get(&key) {
            Some((existing_mp, _, _)) if mp.len() >= existing_mp.len() => {}
            _ => {
                seen.insert(key, (mp, fstype, src));
            }
        }
    }
    let mut vals: Vec<(String, String, String)> = seen.into_values().collect();
    vals.sort_by(|a, b| (a.0 != "/").cmp(&(b.0 != "/")).then_with(|| a.0.cmp(&b.0)));
    vals
}

fn statvfs_sizes(path: &str) -> Option<(u64, u64)> {
    let c = CString::new(path).ok()?;
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut vfs) };
    if rc != 0 {
        return None;
    }
    let fr = vfs.f_frsize;
    Some((
        (vfs.f_blocks).saturating_mul(fr),
        (vfs.f_bavail).saturating_mul(fr),
    ))
}

/// Discover all eligible local Linux drives, deduplicated by `st_dev`.
pub fn drives(ctx: &Ctx) -> Vec<DriveInfo> {
    let lab = labels(ctx);
    let mut out = Vec::new();
    let mut seen_devs = HashSet::new();

    for (mp, fstype, src) in mounts(ctx) {
        let path = ctx.at(&mp);
        let Ok(md) = fs::metadata(&path) else {
            continue;
        };
        let Some((size, free)) = statvfs_sizes(&path) else {
            continue;
        };
        let dev = md.dev();
        if !seen_devs.insert(dev) {
            continue;
        }
        let label = lab.get(&src).cloned().unwrap_or_default();
        let display_label = if !label.is_empty() {
            label.as_str()
        } else if mp == "/" {
            "System"
        } else {
            "Local Disk"
        };
        let name = format!("{display_label} ({mp})");
        out.push(DriveInfo {
            mount: mp,
            path,
            fstype,
            source: src,
            label,
            name,
            dev,
            size,
            free,
        });
    }
    out
}

pub fn system_drive(ds: &[DriveInfo]) -> Option<&DriveInfo> {
    ds.iter().find(|d| d.mount == "/").or_else(|| ds.first())
}

pub fn drive_for_path<'a>(ds: &'a [DriveInfo], path: &str) -> Option<&'a DriveInfo> {
    if let Ok(md) = fs::metadata(path) {
        let dev = md.dev();
        if let Some(d) = ds.iter().find(|d| d.dev == dev) {
            return Some(d);
        }
    }
    system_drive(ds)
}

pub fn find<'a>(ds: &'a [DriveInfo], wanted: &str) -> Option<&'a DriveInfo> {
    if wanted.is_empty() {
        return None;
    }
    if let Some(d) = ds
        .iter()
        .find(|d| d.mount == wanted || d.label == wanted || d.name == wanted)
    {
        return Some(d);
    }
    if Path::new(wanted).exists() {
        if let Ok(md) = fs::metadata(wanted) {
            let dev = md.dev();
            return ds.iter().find(|d| d.dev == dev);
        }
    }
    None
}
