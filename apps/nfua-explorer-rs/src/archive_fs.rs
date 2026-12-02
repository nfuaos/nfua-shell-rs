//! Seamless archive browsing & zip-slip-safe extraction for `nfua-explorer-rs`.
//!
//! Supports `.zip`, `.tar`, `.tar.gz`/`.tgz`, `.tar.xz`/`.txz`, `.tar.bz2`/`.tbz2`,
//! `.tar.zst`/`.tzst`, `.7z`, and `.rar`:
//! - Fast pure-Rust ZIP central-directory reader with `zipinfo`/`unzip -Z`/`7z` fallback.
//! - `tar --full-time -tvf` for tarballs, `7z l -slt -ba` / `unrar lt` for 7z/rar.
//! - Zip-slip immune extraction: rejects `..`, absolute paths, drive letters, NUL bytes,
//!   and symlink escapes, streaming member bytes directly via `-p`/`-xOf`/`-so` into
//!   a pre-validated destination file.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::fs_ops::{self, DirEntryItem, SortBy};

const MAX_ARCHIVE_ENTRIES: usize = 100_000;
const MAX_ARCHIVE_DEPTH: usize = 64;
const MAX_EXTRACT_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB per single member safety cap

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveKind {
    Zip,
    Tar,
    SevenZip,
    Rar,
}

#[derive(Debug, Clone)]
pub struct ArchiveMember {
    /// Safe normalized relative path (`"sub/file.txt"`, no leading/trailing `/`).
    pub rel_path: String,
    /// Raw member name as stored in the archive (needed for CLI extraction args).
    pub raw_name: String,
    pub is_dir: bool,
    pub size: u64,
    pub packed: u64,
    pub mtime: i64,
    pub encrypted: bool,
}

pub fn archive_kind(path: &Path) -> Option<ArchiveKind> {
    let low = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if low.ends_with(".zip") {
        Some(ArchiveKind::Zip)
    } else if low.ends_with(".tar")
        || low.ends_with(".tar.gz")
        || low.ends_with(".tgz")
        || low.ends_with(".tar.xz")
        || low.ends_with(".txz")
        || low.ends_with(".tar.bz2")
        || low.ends_with(".tbz2")
        || low.ends_with(".tar.zst")
        || low.ends_with(".tzst")
    {
        Some(ArchiveKind::Tar)
    } else if low.ends_with(".7z") {
        Some(ArchiveKind::SevenZip)
    } else if low.ends_with(".rar") {
        Some(ArchiveKind::Rar)
    } else {
        None
    }
}

pub fn is_browsable_archive(path: &Path) -> bool {
    archive_kind(path).is_some()
}

/// Validate and normalize an archive member path, blocking all zip-slip / traversal attacks.
pub fn safe_archive_member_path(raw: &str) -> Result<String, String> {
    if raw.contains('\0') {
        return Err("Archive member contains NUL byte".into());
    }
    let norm = raw.replace('\\', "/");
    if norm.starts_with('/') {
        return Err(format!("Blocked absolute archive path: {raw}"));
    }
    let bytes = norm.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!("Blocked drive-prefixed archive path: {raw}"));
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in norm.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("Blocked directory traversal (..) in archive path: {raw}"));
        }
        if seg.len() > 255 {
            return Err(format!("Archive path segment too long: {seg}"));
        }
        parts.push(seg);
        if parts.len() > MAX_ARCHIVE_DEPTH {
            return Err("Archive path nesting exceeds safe depth limit".into());
        }
    }
    if parts.is_empty() {
        return Err("Empty archive member path".into());
    }
    Ok(parts.join("/"))
}

/// List every valid member inside `archive_path`.
pub fn list_archive_all(archive_path: &Path) -> Result<Vec<ArchiveMember>, String> {
    let kind = archive_kind(archive_path)
        .ok_or_else(|| format!("Unsupported archive format: {}", archive_path.display()))?;
    match kind {
        ArchiveKind::Zip => {
            if let Ok(m) = list_zip_native(archive_path) {
                return Ok(m);
            }
            if let Ok(m) = list_zip_cli(archive_path) {
                return Ok(m);
            }
            list_7z_cli(archive_path)
        }
        ArchiveKind::Tar => list_tar_cli(archive_path),
        ArchiveKind::SevenZip => list_7z_cli(archive_path),
        ArchiveKind::Rar => {
            if let Ok(m) = list_7z_cli(archive_path) {
                return Ok(m);
            }
            list_unrar_cli(archive_path)
        }
    }
}

fn dos_datetime_to_unix(date: u16, time: u16) -> i64 {
    let year = ((date >> 9) & 0x7f) as i32 + 1980;
    let month = ((date >> 5) & 0x0f) as i32;
    let day = (date & 0x1f) as i32;
    let hour = ((time >> 11) & 0x1f) as i32;
    let min = ((time >> 5) & 0x3f) as i32;
    let sec = ((time & 0x1f) * 2) as i32;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return 0;
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month - 1;
    tm.tm_mday = day;
    tm.tm_hour = hour.clamp(0, 23);
    tm.tm_min = min.clamp(0, 59);
    tm.tm_sec = sec.clamp(0, 59);
    tm.tm_isdst = -1;
    unsafe { libc::mktime(&mut tm) as i64 }
}

/// Fast pure-Rust ZIP central-directory parser (zero subprocesses for normal ZIPs).
fn list_zip_native(path: &Path) -> Result<Vec<ArchiveMember>, String> {
    let mut f = File::open(path).map_err(|e| format!("open zip: {e}"))?;
    let file_len = f.metadata().map_err(|e| format!("stat zip: {e}"))?.len();
    if file_len < 22 {
        return Err("ZIP too small".into());
    }
    let tail_len = file_len.min(65535 + 22) as usize;
    f.seek(SeekFrom::End(-(tail_len as i64)))
        .map_err(|e| format!("seek zip: {e}"))?;
    let mut tail = vec![0u8; tail_len];
    f.read_exact(&mut tail).map_err(|e| format!("read zip tail: {e}"))?;

    // Find End of Central Directory signature 0x06054b50 from back
    let mut eocd_pos = None;
    for i in (0..=tail.len().saturating_sub(22)).rev() {
        if tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06] {
            let comment_len = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
            if i + 22 + comment_len == tail.len() {
                eocd_pos = Some(i);
                break;
            }
        }
    }
    let eocd = eocd_pos.ok_or_else(|| "ZIP EOCD not found".to_string())?;
    let total_entries = u16::from_le_bytes([tail[eocd + 10], tail[eocd + 11]]) as usize;
    let cd_size = u32::from_le_bytes([
        tail[eocd + 12],
        tail[eocd + 13],
        tail[eocd + 14],
        tail[eocd + 15],
    ]);
    let cd_offset = u32::from_le_bytes([
        tail[eocd + 16],
        tail[eocd + 17],
        tail[eocd + 18],
        tail[eocd + 19],
    ]);
    // ZIP64 sentinels -> defer to CLI fallback
    if total_entries == 0xffff || cd_size == 0xffff_ffff || cd_offset == 0xffff_ffff {
        return Err("ZIP64 requires fallback".into());
    }
    if total_entries > MAX_ARCHIVE_ENTRIES {
        return Err("Archive exceeds entry count limit".into());
    }
    if (cd_offset as u64) + (cd_size as u64) > file_len {
        return Err("Corrupt ZIP central directory bounds".into());
    }

    f.seek(SeekFrom::Start(cd_offset as u64))
        .map_err(|e| format!("seek cd: {e}"))?;
    let mut cd = vec![0u8; cd_size as usize];
    f.read_exact(&mut cd).map_err(|e| format!("read cd: {e}"))?;

    let mut out = Vec::with_capacity(total_entries);
    let mut pos = 0usize;
    while pos + 46 <= cd.len() && out.len() < MAX_ARCHIVE_ENTRIES {
        if cd[pos..pos + 4] != [0x50, 0x4b, 0x01, 0x02] {
            break;
        }
        let ver_made = u16::from_le_bytes([cd[pos + 4], cd[pos + 5]]);
        let flags = u16::from_le_bytes([cd[pos + 8], cd[pos + 9]]);
        let mod_time = u16::from_le_bytes([cd[pos + 12], cd[pos + 13]]);
        let mod_date = u16::from_le_bytes([cd[pos + 14], cd[pos + 15]]);
        let packed = u32::from_le_bytes([cd[pos + 20], cd[pos + 21], cd[pos + 22], cd[pos + 23]]) as u64;
        let size = u32::from_le_bytes([cd[pos + 24], cd[pos + 25], cd[pos + 26], cd[pos + 27]]) as u64;
        let name_len = u16::from_le_bytes([cd[pos + 28], cd[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd[pos + 30], cd[pos + 31]]) as usize;
        let comm_len = u16::from_le_bytes([cd[pos + 32], cd[pos + 33]]) as usize;
        let ext_attr = u32::from_le_bytes([cd[pos + 38], cd[pos + 39], cd[pos + 40], cd[pos + 41]]);
        let name_start = pos + 46;
        let name_end = name_start + name_len;
        if name_end + extra_len + comm_len > cd.len() {
            break;
        }
        let raw_name = String::from_utf8_lossy(&cd[name_start..name_end]).into_owned();
        pos = name_end + extra_len + comm_len;

        let unix_mode = if (ver_made >> 8) == 3 { ext_attr >> 16 } else { 0 };
        let is_dir = raw_name.ends_with('/')
            || raw_name.ends_with('\\')
            || (unix_mode & 0o170000) == 0o040000;
        let Ok(rel_path) = safe_archive_member_path(&raw_name) else {
            continue;
        };
        out.push(ArchiveMember {
            rel_path,
            raw_name,
            is_dir,
            size: if is_dir { 0 } else { size },
            packed,
            mtime: dos_datetime_to_unix(mod_date, mod_time),
            encrypted: (flags & 1) != 0,
        });
    }
    Ok(out)
}

fn list_zip_cli(path: &Path) -> Result<Vec<ArchiveMember>, String> {
    let out = Command::new("unzip")
        .args(["-Z", "-T", "-l"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("unzip -Z: {e}"))?;
    if !out.status.success() {
        return Err("unzip -Z failed".into());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut members = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Archive:")
            || trimmed.starts_with("Zip file size:")
            || trimmed.ends_with("uncompressed")
        {
            continue;
        }
        // Format: perms ver host size type packed method YYYYMMDD.HHMMSS name...
        let parts: Vec<&str> = trimmed.splitn(9, char::is_whitespace).filter(|s| !s.is_empty()).collect();
        if parts.len() < 9 {
            // Re-parse with manual whitespace skipping to preserve spaces in filenames
            if let Some(m) = parse_zipinfo_line(trimmed) {
                members.push(m);
            }
            continue;
        }
        if let Some(m) = parse_zipinfo_line(trimmed) {
            members.push(m);
        }
    }
    Ok(members)
}

fn parse_zipinfo_line(line: &str) -> Option<ArchiveMember> {
    // Expect 8 whitespace-delimited columns followed by the raw filename (which may contain spaces).
    let mut it = line.char_indices().peekable();
    let mut cols: Vec<&str> = Vec::with_capacity(8);
    let mut rest_start = 0usize;
    for _ in 0..8 {
        while let Some(&(_, c)) = it.peek() {
            if c.is_whitespace() {
                it.next();
            } else {
                break;
            }
        }
        let start = it.peek()?.0;
        while let Some(&(_, c)) = it.peek() {
            if !c.is_whitespace() {
                it.next();
            } else {
                break;
            }
        }
        let end = it.peek().map(|&(i, _)| i).unwrap_or(line.len());
        cols.push(&line[start..end]);
        rest_start = end;
    }
    let raw_name = line[rest_start..].trim_start();
    if raw_name.is_empty() {
        return None;
    }
    let perms = cols[0];
    let size = cols[3].parse::<u64>().ok()?;
    let packed = cols[5].parse::<u64>().unwrap_or(0);
    let is_dir = perms.starts_with('d') || raw_name.ends_with('/');
    let rel_path = safe_archive_member_path(raw_name).ok()?;
    let mtime = parse_zipinfo_timestamp(cols[7]);
    Some(ArchiveMember {
        rel_path,
        raw_name: raw_name.to_string(),
        is_dir,
        size: if is_dir { 0 } else { size },
        packed,
        mtime,
        encrypted: cols[4].chars().any(|c| c.is_ascii_uppercase()),
    })
}

fn parse_zipinfo_timestamp(s: &str) -> i64 {
    // YYYYMMDD.HHMMSS
    if s.len() < 15 || !s.is_ascii() {
        return 0;
    }
    let year = s[0..4].parse::<i32>().unwrap_or(1970);
    let mon = s[4..6].parse::<i32>().unwrap_or(1);
    let day = s[6..8].parse::<i32>().unwrap_or(1);
    let hour = s[9..11].parse::<i32>().unwrap_or(0);
    let min = s[11..13].parse::<i32>().unwrap_or(0);
    let sec = s[13..15].parse::<i32>().unwrap_or(0);
    ymd_hms_to_unix(year, mon, day, hour, min, sec)
}

fn ymd_hms_to_unix(year: i32, mon: i32, day: i32, hour: i32, min: i32, sec: i32) -> i64 {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = (mon - 1).clamp(0, 11);
    tm.tm_mday = day.clamp(1, 31);
    tm.tm_hour = hour.clamp(0, 23);
    tm.tm_min = min.clamp(0, 59);
    tm.tm_sec = sec.clamp(0, 59);
    tm.tm_isdst = -1;
    unsafe { libc::mktime(&mut tm) as i64 }
}

fn parse_iso_datetime(date: &str, time: &str) -> i64 {
    let dp: Vec<&str> = date.split('-').collect();
    let tp: Vec<&str> = time.split(':').collect();
    if dp.len() < 3 || tp.len() < 2 {
        return 0;
    }
    let year = dp[0].parse::<i32>().unwrap_or(1970);
    let mon = dp[1].parse::<i32>().unwrap_or(1);
    let day = dp[2].parse::<i32>().unwrap_or(1);
    let hour = tp[0].parse::<i32>().unwrap_or(0);
    let min = tp[1].parse::<i32>().unwrap_or(0);
    let sec = tp
        .get(2)
        .and_then(|s| s.split('.').next())
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(0);
    ymd_hms_to_unix(year, mon, day, hour, min, sec)
}

fn list_tar_cli(path: &Path) -> Result<Vec<ArchiveMember>, String> {
    let out = Command::new("tar")
        .args(["--full-time", "-tvf"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("tar -tvf: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut members = Vec::new();
    for line in stdout.lines() {
        if members.len() >= MAX_ARCHIVE_ENTRIES {
            break;
        }
        // GNU tar -tvf --full-time:
        // perms owner/group size YYYY-MM-DD HH:MM:SS name [-> target]
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        let mut it = trimmed.char_indices().peekable();
        let mut cols: Vec<&str> = Vec::with_capacity(5);
        let mut rest_start = 0usize;
        let mut ok = true;
        for _ in 0..5 {
            while let Some(&(_, c)) = it.peek() {
                if c.is_whitespace() {
                    it.next();
                } else {
                    break;
                }
            }
            let Some(&(start, _)) = it.peek() else {
                ok = false;
                break;
            };
            while let Some(&(_, c)) = it.peek() {
                if !c.is_whitespace() {
                    it.next();
                } else {
                    break;
                }
            }
            let end = it.peek().map(|&(i, _)| i).unwrap_or(trimmed.len());
            cols.push(&trimmed[start..end]);
            rest_start = end;
        }
        if !ok || cols.len() < 5 {
            continue;
        }
        let perms = cols[0];
        let mut raw_name = trimmed[rest_start..].trim_start();
        if perms.starts_with('l') {
            if let Some((lhs, _)) = raw_name.split_once(" -> ") {
                raw_name = lhs;
            }
        } else if perms.starts_with('h') {
            if let Some((lhs, _)) = raw_name.split_once(" link to ") {
                raw_name = lhs;
            }
        }
        let is_dir = perms.starts_with('d') || raw_name.ends_with('/');
        let Ok(rel_path) = safe_archive_member_path(raw_name) else {
            continue;
        };
        let size = cols[2].parse::<u64>().unwrap_or(0);
        let mtime = parse_iso_datetime(cols[3], cols[4]);
        members.push(ArchiveMember {
            rel_path,
            raw_name: raw_name.to_string(),
            is_dir,
            size: if is_dir { 0 } else { size },
            packed: 0,
            mtime,
            encrypted: false,
        });
    }
    Ok(members)
}

fn find_7z_bin() -> Option<PathBuf> {
    fs_ops::find_nfua_binary(&["7z", "7zz", "7za"])
}

fn list_7z_cli(path: &Path) -> Result<Vec<ArchiveMember>, String> {
    let bin = find_7z_bin().ok_or_else(|| "7z is not installed".to_string())?;
    let out = Command::new(bin)
        .args(["l", "-slt", "-ba"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("7z l: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut members = Vec::new();
    let mut cur_path = String::new();
    let mut cur_dir = false;
    let mut cur_size = 0u64;
    let mut cur_packed = 0u64;
    let mut cur_mtime = 0i64;
    let mut cur_enc = false;

    let flush = |members: &mut Vec<ArchiveMember>,
                 cur_path: &mut String,
                 cur_dir: &mut bool,
                 cur_size: &mut u64,
                 cur_packed: &mut u64,
                 cur_mtime: &mut i64,
                 cur_enc: &mut bool| {
        if !cur_path.is_empty() && members.len() < MAX_ARCHIVE_ENTRIES {
            if let Ok(rel_path) = safe_archive_member_path(cur_path) {
                members.push(ArchiveMember {
                    rel_path,
                    raw_name: cur_path.clone(),
                    is_dir: *cur_dir,
                    size: if *cur_dir { 0 } else { *cur_size },
                    packed: *cur_packed,
                    mtime: *cur_mtime,
                    encrypted: *cur_enc,
                });
            }
        }
        cur_path.clear();
        *cur_dir = false;
        *cur_size = 0;
        *cur_packed = 0;
        *cur_mtime = 0;
        *cur_enc = false;
    };

    for line in stdout.lines() {
        let t = line.trim();
        if t.is_empty() {
            flush(
                &mut members,
                &mut cur_path,
                &mut cur_dir,
                &mut cur_size,
                &mut cur_packed,
                &mut cur_mtime,
                &mut cur_enc,
            );
            continue;
        }
        if let Some((k, v)) = t.split_once(" = ") {
            match k.trim() {
                "Path" => cur_path = v.to_string(),
                "Folder" => cur_dir = v.trim() == "+",
                "Attributes" => {
                    if v.starts_with('D') || v.starts_with('d') {
                        cur_dir = true;
                    }
                }
                "Size" => cur_size = v.trim().parse().unwrap_or(0),
                "Packed Size" => cur_packed = v.trim().parse().unwrap_or(0),
                "Modified" => {
                    let mut p = v.split_whitespace();
                    if let (Some(d), Some(tm)) = (p.next(), p.next()) {
                        cur_mtime = parse_iso_datetime(d, tm);
                    }
                }
                "Encrypted" => cur_enc = v.trim() == "+",
                _ => {}
            }
        }
    }
    flush(
        &mut members,
        &mut cur_path,
        &mut cur_dir,
        &mut cur_size,
        &mut cur_packed,
        &mut cur_mtime,
        &mut cur_enc,
    );
    Ok(members)
}

fn list_unrar_cli(path: &Path) -> Result<Vec<ArchiveMember>, String> {
    let bin = fs_ops::find_nfua_binary(&["unrar"]).ok_or_else(|| "unrar is not installed".to_string())?;
    let out = Command::new(bin)
        .args(["lt"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("unrar lt: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut members = Vec::new();
    let mut cur_path = String::new();
    let mut cur_dir = false;
    let mut cur_size = 0u64;
    let mut cur_packed = 0u64;
    let mut cur_mtime = 0i64;
    for line in stdout.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("Name:") {
            if !cur_path.is_empty() {
                if let Ok(rel_path) = safe_archive_member_path(&cur_path) {
                    members.push(ArchiveMember {
                        rel_path,
                        raw_name: cur_path.clone(),
                        is_dir: cur_dir,
                        size: if cur_dir { 0 } else { cur_size },
                        packed: cur_packed,
                        mtime: cur_mtime,
                        encrypted: false,
                    });
                }
            }
            cur_path = rest.trim().to_string();
            cur_dir = false;
            cur_size = 0;
            cur_packed = 0;
            cur_mtime = 0;
        } else if let Some(rest) = t.strip_prefix("Type:") {
            cur_dir = rest.trim().eq_ignore_ascii_case("Directory");
        } else if let Some(rest) = t.strip_prefix("Size:") {
            cur_size = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = t.strip_prefix("Packed size:") {
            cur_packed = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = t.strip_prefix("mtime:") {
            let mut p = rest.trim().split_whitespace();
            if let (Some(d), Some(tm)) = (p.next(), p.next()) {
                cur_mtime = parse_iso_datetime(d, tm);
            }
        }
    }
    if !cur_path.is_empty() {
        if let Ok(rel_path) = safe_archive_member_path(&cur_path) {
            members.push(ArchiveMember {
                rel_path,
                raw_name: cur_path,
                is_dir: cur_dir,
                size: if cur_dir { 0 } else { cur_size },
                packed: cur_packed,
                mtime: cur_mtime,
                encrypted: false,
            });
        }
    }
    Ok(members)
}

/// Normalize an inner directory string (no leading/trailing `/`).
pub fn normalize_inner_dir(inner_dir: &str) -> String {
    inner_dir
        .replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// List immediate directory entries inside `archive_path` at `inner_dir` ("" = archive root).
pub fn list_archive_dir(
    archive_path: &Path,
    inner_dir: &str,
    sort: SortBy,
    desc: bool,
    folders_first: bool,
) -> Result<Vec<DirEntryItem>, String> {
    let all = list_archive_all(archive_path)?;
    let prefix = normalize_inner_dir(inner_dir);
    let prefix_slash = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}/")
    };

    // Map immediate child name -> DirEntryItem (directories synthesized when nested files exist)
    let mut children: BTreeMap<String, DirEntryItem> = BTreeMap::new();
    for m in all {
        let rest = if prefix_slash.is_empty() {
            m.rel_path.as_str()
        } else if let Some(r) = m.rel_path.strip_prefix(&prefix_slash) {
            r
        } else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        if let Some((head, _tail)) = rest.split_once('/') {
            // Nested entry -> synthesize immediate directory `head`
            let member_rel = if prefix.is_empty() {
                head.to_string()
            } else {
                format!("{prefix}/{head}")
            };
            children.entry(head.to_string()).or_insert_with(|| DirEntryItem {
                name: head.to_string(),
                name_lower: head.to_lowercase(),
                path: archive_path.join(&member_rel),
                is_dir: true,
                is_symlink: false,
                is_appimage: false,
                is_archive: false,
                is_video: false,
                is_image: false,
                size: 0,
                mtime: m.mtime,
                kind_label: "File folder".into(),
                icon_name: "folder".into(),
                trash_orig: None,
                trash_info: None,
                archive_member: Some(member_rel),
            });
        } else {
            // Immediate child (dir or file)
            let name = rest.to_string();
            let member_rel = m.rel_path.clone();
            if m.is_dir {
                children
                    .entry(name.clone())
                    .and_modify(|e| {
                        if m.mtime > e.mtime {
                            e.mtime = m.mtime;
                        }
                    })
                    .or_insert_with(|| DirEntryItem {
                        name: name.clone(),
                        name_lower: name.to_lowercase(),
                        path: archive_path.join(&member_rel),
                        is_dir: true,
                        is_symlink: false,
                        is_appimage: false,
                        is_archive: false,
                        is_video: false,
                        is_image: false,
                        size: 0,
                        mtime: m.mtime,
                        kind_label: "File folder".into(),
                        icon_name: "folder".into(),
                        trash_orig: None,
                        trash_info: None,
                        archive_member: Some(member_rel),
                    });
            } else {
                let ext = fs_ops::ext_of(&name);
                let vpath = archive_path.join(&member_rel);
                children.insert(
                    name.clone(),
                    DirEntryItem {
                        name: name.clone(),
                        name_lower: name.to_lowercase(),
                        path: vpath.clone(),
                        is_dir: false,
                        is_symlink: false,
                        is_appimage: ext == "appimage",
                        is_archive: fs_ops::is_archive_name(&name),
                        is_video: fs_ops::is_video_ext(&ext),
                        is_image: fs_ops::is_image_ext(&ext),
                        size: m.size,
                        mtime: m.mtime,
                        kind_label: fs_ops::type_name(&name, false),
                        icon_name: fs_ops::icon_name_for(&vpath, &name, false),
                        trash_orig: None,
                        trash_info: None,
                        archive_member: Some(member_rel),
                    },
                );
            }
        }
    }

    let mut items: Vec<DirEntryItem> = children.into_values().collect();
    fs_ops::sort_entries(&mut items, sort, desc, folders_first);
    Ok(items)
}

/// Safely extract a single archive file member into `dest_dir` under `out_rel`.
/// Blocks `..`, absolute paths, drive prefixes, NUL bytes, and symlink escapes!
pub fn extract_archive_member_safe(
    archive_path: &Path,
    member_rel: &str,
    dest_dir: &Path,
) -> Result<PathBuf, String> {
    extract_archive_member_to_rel(archive_path, member_rel, member_rel, dest_dir)
}

fn extract_archive_member_to_rel(
    archive_path: &Path,
    member_rel: &str,
    out_rel: &str,
    dest_dir: &Path,
) -> Result<PathBuf, String> {
    let safe_member = safe_archive_member_path(member_rel)?;
    let safe_out = safe_archive_member_path(out_rel)?;
    fs::create_dir_all(dest_dir).map_err(|e| format!("create dest dir: {e}"))?;
    let canon_dest = fs::canonicalize(dest_dir).map_err(|e| format!("canonicalize dest: {e}"))?;

    // Build and validate each parent directory component to block symlink escapes
    let mut cur = canon_dest.clone();
    let comps: Vec<&str> = safe_out.split('/').collect();
    for &dir_seg in &comps[..comps.len().saturating_sub(1)] {
        cur = cur.join(dir_seg);
        if cur.exists() {
            let lmeta = fs::symlink_metadata(&cur).map_err(|e| e.to_string())?;
            if lmeta.file_type().is_symlink() {
                return Err(format!("Blocked symlink directory inside destination: {}", cur.display()));
            }
        } else {
            fs::create_dir(&cur).map_err(|e| format!("mkdir {}: {e}", cur.display()))?;
        }
        let c = fs::canonicalize(&cur).map_err(|e| e.to_string())?;
        if !c.starts_with(&canon_dest) {
            return Err("Blocked path escape outside destination directory".into());
        }
    }
    let file_name = comps.last().ok_or_else(|| "Empty filename".to_string())?;
    let target = cur.join(file_name);
    if target.exists() {
        let lmeta = fs::symlink_metadata(&target).map_err(|e| e.to_string())?;
        if lmeta.file_type().is_symlink() {
            return Err(format!("Refusing to overwrite symlink: {}", target.display()));
        }
    }

    // Match raw archive member name (some tar archives store `./foo` while safe_member is `foo`)
    let raw_lookup = list_archive_all(archive_path)
        .ok()
        .and_then(|all| {
            all.into_iter()
                .find(|m| m.rel_path == safe_member && !m.is_dir)
                .map(|m| m.raw_name)
        })
        .unwrap_or_else(|| safe_member.clone());

    let kind = archive_kind(archive_path)
        .ok_or_else(|| format!("Unsupported archive: {}", archive_path.display()))?;
    let bytes = read_member_bytes(archive_path, kind, &raw_lookup, &safe_member)?;

    // Atomic write via temp sibling inside validated parent directory
    let tmp_path = cur.join(format!(".{file_name}.nfx-part"));
    {
        let mut f = File::create(&tmp_path).map_err(|e| format!("create temp: {e}"))?;
        f.write_all(&bytes).map_err(|e| format!("write temp: {e}"))?;
    }
    fs::rename(&tmp_path, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("rename extracted: {e}")
    })?;
    Ok(target)
}

fn read_member_bytes(
    archive_path: &Path,
    kind: ArchiveKind,
    raw_name: &str,
    safe_member: &str,
) -> Result<Vec<u8>, String> {
    let mut cmd = match kind {
        ArchiveKind::Zip => {
            let mut c = Command::new("unzip");
            c.arg("-p").arg(archive_path).arg(raw_name);
            c
        }
        ArchiveKind::Tar => {
            let mut c = Command::new("tar");
            c.arg("-xOf").arg(archive_path).arg(raw_name);
            c
        }
        ArchiveKind::SevenZip | ArchiveKind::Rar => {
            if let Some(bin) = find_7z_bin() {
                let mut c = Command::new(bin);
                c.args(["e", "-so"]).arg(archive_path).arg(raw_name);
                c
            } else if kind == ArchiveKind::Rar {
                let mut c = Command::new("unrar");
                c.args(["p", "-inul"]).arg(archive_path).arg(raw_name);
                c
            } else {
                return Err("7z is required to extract this archive".into());
            }
        }
    };
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn extractor for {safe_member}: {e}"))?;

    let mut buf = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let mut limited = out.by_ref().take(MAX_EXTRACT_BYTES + 1);
        limited
            .read_to_end(&mut buf)
            .map_err(|e| format!("read member {safe_member}: {e}"))?;
        if buf.len() as u64 > MAX_EXTRACT_BYTES {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Archive member exceeds safety size cap".into());
        }
    }
    let st = child.wait().map_err(|e| format!("wait extractor: {e}"))?;
    if !st.success() {
        return Err(format!("Extractor failed for {safe_member} (exit {st})"));
    }
    Ok(buf)
}

/// Extract a single archive file into a per-PID preview directory and return its path.
pub fn extract_member_for_preview(archive_path: &Path, member_rel: &str) -> Result<PathBuf, String> {
    let safe_member = safe_archive_member_path(member_rel)?;
    let preview_root = std::env::temp_dir().join(format!("nfua-explorer-preview-{}", std::process::id()));
    let arc_tag = archive_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("archive")
        .replace('/', "_");
    let dest = preview_root.join(arc_tag);
    let out = extract_archive_member_safe(archive_path, &safe_member, &dest)?;
    let _ = fs::set_permissions(&out, fs::Permissions::from_mode(0o444));
    Ok(out)
}

/// Extract selected members (files and/or folders) safely into `dest_dir`, stripping `strip_prefix`.
pub fn extract_archive_members_safe(
    archive_path: &Path,
    members: &[String],
    strip_prefix: &str,
    dest_dir: &Path,
) -> Result<Vec<PathBuf>, String> {
    let all = list_archive_all(archive_path)?;
    let strip = normalize_inner_dir(strip_prefix);
    let strip_slash = if strip.is_empty() {
        String::new()
    } else {
        format!("{strip}/")
    };

    let mut wanted_files: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in members {
        let safe = safe_archive_member_path(raw)?;
        let dir_prefix = format!("{safe}/");
        for m in &all {
            if !m.is_dir && (m.rel_path == safe || m.rel_path.starts_with(&dir_prefix)) {
                if seen.insert(m.rel_path.clone()) {
                    wanted_files.push(m.rel_path.clone());
                }
            }
        }
    }
    if wanted_files.is_empty() {
        return Err("No extractable files matched selection".into());
    }
    let mut created = Vec::with_capacity(wanted_files.len());
    for rel in wanted_files {
        let out_rel = if !strip_slash.is_empty() {
            rel.strip_prefix(&strip_slash).unwrap_or(&rel).to_string()
        } else {
            rel.clone()
        };
        let p = extract_archive_member_to_rel(archive_path, &rel, &out_rel, dest_dir)?;
        created.push(p);
    }
    Ok(created)
}
