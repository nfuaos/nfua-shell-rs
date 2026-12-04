//! Virtual Archive Filesystem (ArchiveVfs) for NFUA Commander.
//!
//! Supports browsing inside `.zip`, `.tar`, `.tar.gz`/`.tgz`, `.tar.xz`/`.txz`,
//! `.tar.bz2`/`.tbz2`/`.tbz`, `.tar.zst`/`.tzst`, `.7z`, `.rar`, `.iso`, `.deb`
//! (and other archive formats via `7z` / `tar` / `unzip` / `dpkg-deb`),
//! including nested subdirectories, `..` navigation back to the real filesystem,
//! `F3` temporary member extraction, `F5` extraction to target directory, and
//! password prompting/caching for encrypted archives.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::fs_model::{is_hidden_name, Entry};

/// Archive extensions opened automatically on Enter / double-click when `browse_archives` is on.
pub const BROWSABLE_ARCHIVE_EXTS: &[&str] = &[
    ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tgz", ".tbz2", ".tbz", ".txz", ".tzst",
    ".tar", ".zip", ".7z", ".rar", ".iso", ".deb", ".cab", ".gz", ".bz2", ".xz", ".zst",
];

const TAR_EXTS: &[&str] = &[
    ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tgz", ".tbz2", ".tbz", ".txz", ".tzst", ".tar",
];

pub fn is_browsable_archive(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    BROWSABLE_ARCHIVE_EXTS.iter().any(|ext| low.ends_with(ext))
}

fn is_tar_archive(path: &Path) -> bool {
    let low = path.to_string_lossy().to_ascii_lowercase();
    TAR_EXTS.iter().any(|ext| low.ends_with(ext))
}

fn is_zip_archive(path: &Path) -> bool {
    let low = path.to_string_lossy().to_ascii_lowercase();
    low.ends_with(".zip")
        || low.ends_with(".cbz")
        || low.ends_with(".jar")
        || low.ends_with(".apk")
        || low.ends_with(".epub")
        || low.ends_with(".whl")
}

fn is_deb_archive(path: &Path) -> bool {
    path.to_string_lossy().to_ascii_lowercase().ends_with(".deb")
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ArchiveVfs {
    pub archive_path: PathBuf,
    /// Path inside the archive with no leading or trailing slash (`""` = archive root).
    pub inner_dir: String,
}

impl ArchiveVfs {
    pub fn root(archive_path: PathBuf) -> Self {
        Self {
            archive_path,
            inner_dir: String::new(),
        }
    }

    pub fn join_dir(&self, sub: &str) -> Self {
        let clean = normalize_inner_path(sub);
        Self {
            archive_path: self.archive_path.clone(),
            inner_dir: clean,
        }
    }

    /// Navigate one level up. Returns `Some(parent_vfs)` while still inside the archive,
    /// or `None` when exiting back out to the real filesystem folder containing the archive.
    pub fn parent_vfs(&self) -> Option<(Self, String)> {
        if self.inner_dir.is_empty() {
            return None;
        }
        match self.inner_dir.rsplit_once('/') {
            Some((par, child)) => Some((
                Self {
                    archive_path: self.archive_path.clone(),
                    inner_dir: par.to_string(),
                },
                child.to_string(),
            )),
            None => Some((
                Self {
                    archive_path: self.archive_path.clone(),
                    inner_dir: String::new(),
                },
                self.inner_dir.clone(),
            )),
        }
    }

    pub fn display_path(&self) -> String {
        if self.inner_dir.is_empty() {
            self.archive_path.display().to_string()
        } else {
            format!("{}/{}", self.archive_path.display(), self.inner_dir)
        }
    }
}

#[derive(Debug, Clone)]
pub struct ArchiveMember {
    /// Normalized path inside archive (no leading/trailing slash).
    pub inner_path: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveError {
    NeedPassword { wrong: bool },
    Message(String),
}

impl std::fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArchiveError::NeedPassword { wrong: false } => write!(f, "Archive is password protected."),
            ArchiveError::NeedPassword { wrong: true } => write!(f, "Incorrect archive password."),
            ArchiveError::Message(m) => write!(f, "{m}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ArchiveIndex {
    pub archive_path: PathBuf,
    pub stamp: (i64, u64),
    pub dirs: HashMap<String, Vec<ArchiveMember>>,
    pub members: HashMap<String, ArchiveMember>,
    pub has_encrypted: bool,
}

impl ArchiveIndex {
    fn new(archive_path: PathBuf, stamp: (i64, u64)) -> Self {
        let mut dirs = HashMap::new();
        dirs.insert(String::new(), Vec::new());
        Self {
            archive_path,
            stamp,
            dirs,
            members: HashMap::new(),
            has_encrypted: false,
        }
    }

    fn insert_member(&mut self, raw_path: &str, is_dir: bool, size: u64, mtime: i64, encrypted: bool) {
        let norm = normalize_inner_path(raw_path);
        if norm.is_empty() {
            return;
        }
        let parts: Vec<&str> = norm.split('/').collect();
        if parts.iter().any(|&p| p == "..") {
            return;
        }
        if encrypted {
            self.has_encrypted = true;
        }

        // Synthesize missing parent directories so nested paths are always browsable.
        let mut parent = String::new();
        for &part in &parts[..parts.len() - 1] {
            let full = if parent.is_empty() {
                part.to_string()
            } else {
                format!("{parent}/{part}")
            };
            self.dirs.entry(full.clone()).or_default();
            if !self.members.contains_key(&full) {
                let dir_m = ArchiveMember {
                    inner_path: full.clone(),
                    name: part.to_string(),
                    is_dir: true,
                    size: 0,
                    mtime: 0,
                };
                self.members.insert(full.clone(), dir_m.clone());
                self.dirs.entry(parent.clone()).or_default().push(dir_m);
            }
            parent = full;
        }

        let name = (*parts.last().unwrap_or(&"")).to_string();
        if is_dir {
            self.dirs.entry(norm.clone()).or_default();
            if let Some(existing) = self.members.get_mut(&norm) {
                if existing.is_dir {
                    if mtime != 0 {
                        existing.mtime = mtime;
                    }
                    return;
                }
            }
        }

        let member = ArchiveMember {
            inner_path: norm.clone(),
            name: name.clone(),
            is_dir,
            size: if is_dir { 0 } else { size },
            mtime,
        };
        let list = self.dirs.entry(parent).or_default();
        if let Some(pos) = list.iter().position(|m| m.name == name) {
            list[pos] = member.clone();
        } else {
            list.push(member.clone());
        }
        self.members.insert(norm, member);
    }

    pub fn list_entries(&self, inner_dir: &str, show_hidden: bool) -> Vec<Entry> {
        let key = normalize_inner_path(inner_dir);
        let Some(items) = self.dirs.get(&key) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(items.len());
        for m in items {
            let hidden = is_hidden_name(&m.name);
            if hidden && !show_hidden {
                continue;
            }
            let virtual_path = self.archive_path.join(&m.inner_path);
            let mut ent = Entry::new(
                m.name.clone(),
                virtual_path,
                m.is_dir,
                false,
                m.size,
                m.mtime,
                hidden,
                false,
                false,
            );
            ent.archive_inner = Some(m.inner_path.clone());
            out.push(ent);
        }
        out
    }
}

pub fn normalize_inner_path(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in normalized.split('/') {
        let t = seg.trim();
        if t.is_empty() || t == "." {
            continue;
        }
        parts.push(t);
    }
    parts.join("/")
}

fn file_stamp(path: &Path) -> Result<(i64, u64), ArchiveError> {
    use std::os::unix::fs::MetadataExt;
    let md = fs::metadata(path).map_err(|e| ArchiveError::Message(format!("Cannot read archive: {e}")))?;
    Ok((md.mtime_nsec() + md.mtime().saturating_mul(1_000_000_000), md.len()))
}

fn parse_iso_datetime(s: &str) -> i64 {
    // Accepts "YYYY-MM-DD HH:MM:SS" or "YYYY-MM-DD HH:MM:SS.nnnn"
    let s = s.trim();
    if s.len() < 16 {
        return 0;
    }
    let y: i32 = s.get(0..4).and_then(|v| v.parse().ok()).unwrap_or(0);
    let mo: i32 = s.get(5..7).and_then(|v| v.parse().ok()).unwrap_or(0);
    let d: i32 = s.get(8..10).and_then(|v| v.parse().ok()).unwrap_or(0);
    let h: i32 = s.get(11..13).and_then(|v| v.parse().ok()).unwrap_or(0);
    let mi: i32 = s.get(14..16).and_then(|v| v.parse().ok()).unwrap_or(0);
    let sec: i32 = s.get(17..19).and_then(|v| v.parse().ok()).unwrap_or(0);
    if y < 1970 || !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return 0;
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = y - 1900;
    tm.tm_mon = mo - 1;
    tm.tm_mday = d;
    tm.tm_hour = h;
    tm.tm_min = mi;
    tm.tm_sec = sec;
    tm.tm_isdst = -1;
    let t = unsafe { libc::mktime(&mut tm) };
    if t < 0 { 0 } else { t as i64 }
}

fn stderr_needs_password(stderr: &str, stdout: &str) -> bool {
    let combined = format!("{stderr}\n{stdout}").to_ascii_lowercase();
    combined.contains("wrong password")
        || combined.contains("can not open encrypted archive")
        || combined.contains("cannot open encrypted archive")
        || combined.contains("enter password")
        || combined.contains("incorrect password")
        || combined.contains("bad password")
        || combined.contains("encrypted") && combined.contains("password")
}

/// Parse `7z l -slt -ba` output into an `ArchiveIndex`.
pub fn parse_7z_slt(archive_path: &Path, stamp: (i64, u64), stdout: &str) -> ArchiveIndex {
    let mut idx = ArchiveIndex::new(archive_path.to_path_buf(), stamp);
    let mut cur_path: Option<String> = None;
    let mut cur_folder = false;
    let mut cur_size: u64 = 0;
    let mut cur_mtime: i64 = 0;
    let mut cur_enc = false;

    let flush = |idx: &mut ArchiveIndex,
                 cur_path: &mut Option<String>,
                 cur_folder: &mut bool,
                 cur_size: &mut u64,
                 cur_mtime: &mut i64,
                 cur_enc: &mut bool| {
        if let Some(p) = cur_path.take() {
            let is_dir = *cur_folder || p.ends_with('/') || p.ends_with('\\');
            idx.insert_member(&p, is_dir, *cur_size, *cur_mtime, *cur_enc);
        }
        *cur_folder = false;
        *cur_size = 0;
        *cur_mtime = 0;
        *cur_enc = false;
    };

    for line in stdout.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            flush(
                &mut idx,
                &mut cur_path,
                &mut cur_folder,
                &mut cur_size,
                &mut cur_mtime,
                &mut cur_enc,
            );
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(" = ") {
            match k.trim() {
                "Path" => {
                    if cur_path.is_some() {
                        flush(
                            &mut idx,
                            &mut cur_path,
                            &mut cur_folder,
                            &mut cur_size,
                            &mut cur_mtime,
                            &mut cur_enc,
                        );
                    }
                    cur_path = Some(v.to_string());
                }
                "Folder" => {
                    cur_folder = v.trim() == "+";
                }
                "Attributes" => {
                    if v.starts_with('D') || v.contains(" d") {
                        cur_folder = true;
                    }
                }
                "Size" => {
                    cur_size = v.trim().parse().unwrap_or(0);
                }
                "Modified" => {
                    cur_mtime = parse_iso_datetime(v);
                }
                "Encrypted" => {
                    cur_enc = v.trim() == "+";
                }
                _ => {}
            }
        }
    }
    flush(
        &mut idx,
        &mut cur_path,
        &mut cur_folder,
        &mut cur_size,
        &mut cur_mtime,
        &mut cur_enc,
    );
    idx
}

/// Parse `tar --utc --full-time -tvf` or `dpkg-deb -c` output into an `ArchiveIndex`.
pub fn parse_tar_tv(archive_path: &Path, stamp: (i64, u64), stdout: &str) -> ArchiveIndex {
    let mut idx = ArchiveIndex::new(archive_path.to_path_buf(), stamp);
    for line in stdout.lines() {
        let line = line.trim_end_matches('\r');
        if line.len() < 10 {
            continue;
        }
        let mut iter = line.split_whitespace();
        let Some(mode) = iter.next() else { continue };
        let Some(_owner) = iter.next() else { continue };
        let Some(size_s) = iter.next() else { continue };
        let Some(date_s) = iter.next() else { continue };
        let Some(time_s) = iter.next() else { continue };

        // Locate the start of the filename after the 5th whitespace-delimited token
        // so filenames with spaces are preserved verbatim.
        let mut pos = 0usize;
        let bytes = line.as_bytes();
        for _ in 0..5 {
            while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
            while pos < bytes.len() && !bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
        }
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if pos >= line.len() {
            continue;
        }
        let mut name_part = &line[pos..];
        if mode.starts_with('l') {
            if let Some((lhs, _)) = name_part.split_once(" -> ") {
                name_part = lhs;
            }
        } else if mode.starts_with('h') {
            if let Some((lhs, _)) = name_part.split_once(" link to ") {
                name_part = lhs;
            }
        }
        let is_dir = mode.starts_with('d') || name_part.ends_with('/');
        let size = size_s.parse::<u64>().unwrap_or(0);
        let dt = format!("{date_s} {time_s}");
        let mtime = parse_iso_datetime(&dt);
        idx.insert_member(name_part, is_dir, size, mtime, false);
    }
    idx
}

fn load_via_tar(archive_path: &Path, stamp: (i64, u64)) -> Result<ArchiveIndex, ArchiveError> {
    let out = Command::new("tar")
        .args(["--utc", "--full-time", "-tvf"])
        .arg(archive_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| ArchiveError::Message(format!("tar not available: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(ArchiveError::Message(if err.is_empty() {
            "Not a readable TAR archive".into()
        } else {
            err
        }));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(parse_tar_tv(archive_path, stamp, &stdout))
}

fn load_via_deb(archive_path: &Path, stamp: (i64, u64)) -> Result<ArchiveIndex, ArchiveError> {
    let out = Command::new("dpkg-deb")
        .arg("-c")
        .arg(archive_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| ArchiveError::Message(format!("dpkg-deb not available: {e}")))?;
    if !out.status.success() {
        return load_via_7z(archive_path, stamp, None);
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(parse_tar_tv(archive_path, stamp, &stdout))
}

fn load_via_7z(
    archive_path: &Path,
    stamp: (i64, u64),
    password: Option<&str>,
) -> Result<ArchiveIndex, ArchiveError> {
    let mut cmd = Command::new("7z");
    cmd.args(["l", "-slt", "-ba"]);
    if password.is_none() {
        cmd.arg("-p");
    }
    cmd.arg("--").arg(archive_path);
    let out = run_7z(cmd, password)
        .map_err(|e| ArchiveError::Message(format!("7z not available: {e}")))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        if stderr_needs_password(&stderr, &stdout) {
            return Err(ArchiveError::NeedPassword {
                wrong: password.is_some(),
            });
        }
        let msg = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("Cannot read archive")
            .trim()
            .to_string();
        return Err(ArchiveError::Message(msg));
    }
    Ok(parse_7z_slt(archive_path, stamp, &stdout))
}

/// Read an archive's directory tree index.
pub fn load_archive_index(
    archive_path: &Path,
    password: Option<&str>,
) -> Result<ArchiveIndex, ArchiveError> {
    let stamp = file_stamp(archive_path)?;
    if is_tar_archive(archive_path) {
        return load_via_tar(archive_path, stamp);
    }
    if is_deb_archive(archive_path) {
        return load_via_deb(archive_path, stamp);
    }
    load_via_7z(archive_path, stamp, password)
}

/// Session cache of parsed archive indices and user-entered passwords.
#[derive(Default)]
pub struct ArchiveCache {
    indices: HashMap<PathBuf, ArchiveIndex>,
    passwords: HashMap<PathBuf, String>,
}

impl ArchiveCache {
    pub fn get_password(&self, archive_path: &Path) -> Option<&str> {
        self.passwords.get(archive_path).map(String::as_str)
    }

    pub fn set_password(&mut self, archive_path: &Path, pw: String) {
        self.passwords.insert(archive_path.to_path_buf(), pw);
        self.indices.remove(archive_path);
    }

    pub fn invalidate(&mut self, archive_path: &Path) {
        self.indices.remove(archive_path);
    }

    pub fn load(&mut self, archive_path: &Path) -> Result<&ArchiveIndex, ArchiveError> {
        let stamp = file_stamp(archive_path)?;
        let fresh = self
            .indices
            .get(archive_path)
            .is_some_and(|idx| idx.stamp == stamp);
        if !fresh {
            let pw = self.passwords.get(archive_path).map(String::as_str);
            let idx = load_archive_index(archive_path, pw)?;
            self.indices.insert(archive_path.to_path_buf(), idx);
        }
        Ok(self.indices.get(archive_path).unwrap())
    }
}

/// Run a prepared `7z` command. A password is written to 7z's stdin (it asks for one there)
/// instead of a `-p<password>` argument, which every local user could read from
/// `/proc/<pid>/cmdline`. Callers pass an empty `-p` when there is no password, so 7z never
/// waits for one.
fn run_7z(mut cmd: Command, password: Option<&str>) -> io::Result<std::process::Output> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let Some(pw) = password else {
        return cmd.stdin(Stdio::null()).output();
    };
    let mut child = cmd.stdin(Stdio::piped()).spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let mut line = Vec::with_capacity(pw.len() + 1);
        line.extend_from_slice(pw.as_bytes());
        line.push(b'\n');
        // A few bytes always fit the pipe buffer; an archive that needs no password lets 7z
        // exit without reading them (EPIPE is fine). Dropping `stdin` sends EOF.
        let _ = stdin.write_all(&line);
    }
    child.wait_with_output()
}

/// Fresh private (`0700`) folder in the temp dir for extracted members. It is always newly
/// created, never an existing (possibly foreign or symlinked) folder, and other users can't
/// read decrypted archive content from it.
fn make_temp_extract_dir(tag: &str) -> io::Result<PathBuf> {
    let base = std::env::temp_dir();
    let mut last_err = None;
    for attempt in 0..16u32 {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = base.join(format!("nfua-cmd-arc-{tag}-{}-{ts}-{attempt}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last_err = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("no free temp folder name")))
}

fn extract_raw_to_dir(
    archive_path: &Path,
    inner_paths: &[String],
    temp_dir: &Path,
    password: Option<&str>,
) -> Result<(), ArchiveError> {
    if is_tar_archive(archive_path) {
        // Note: tar members sometimes have leading "./"; extract both forms cleanly by trying exact paths first.
        let mut cmd = Command::new("tar");
        cmd.arg("-xf").arg(archive_path).arg("-C").arg(temp_dir).arg("--");
        for p in inner_paths {
            cmd.arg(p);
        }
        let out = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| ArchiveError::Message(format!("tar extract failed: {e}")))?;
        if !out.status.success() {
            // Retry with `./` prefix in case tar entries were packed as `./foo`
            let mut cmd2 = Command::new("tar");
            cmd2.arg("-xf").arg(archive_path).arg("-C").arg(temp_dir).arg("--");
            for p in inner_paths {
                cmd2.arg(format!("./{p}"));
            }
            let out2 = cmd2
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| ArchiveError::Message(format!("tar extract failed: {e}")))?;
            if !out2.status.success() {
                let err = String::from_utf8_lossy(&out2.stderr).trim().to_string();
                return Err(ArchiveError::Message(if err.is_empty() {
                    "tar extract failed".into()
                } else {
                    err
                }));
            }
        }
        return Ok(());
    }

    if is_deb_archive(archive_path) {
        let out = Command::new("dpkg-deb")
            .arg("-x")
            .arg(archive_path)
            .arg(temp_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| ArchiveError::Message(format!("dpkg-deb extract failed: {e}")))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(ArchiveError::Message(if err.is_empty() {
                "dpkg-deb extract failed".into()
            } else {
                err
            }));
        }
        return Ok(());
    }

    // 7z handles .zip, .7z, .rar, .iso, encrypted zips, etc.
    let mut out_arg = std::ffi::OsString::from("-o");
    out_arg.push(temp_dir.as_os_str());
    let mut cmd = Command::new("7z");
    cmd.args(["x", "-y", "-bb0"]);
    if password.is_none() {
        cmd.arg("-p");
    }
    cmd.arg(out_arg).arg("--").arg(archive_path);
    for p in inner_paths {
        cmd.arg(p);
    }
    let out = run_7z(cmd, password)
        .map_err(|e| {
            // Fallback to unzip for .zip if 7z isn't installed
            if is_zip_archive(archive_path) {
                ArchiveError::Message(format!("7z not available: {e}"))
            } else {
                ArchiveError::Message(format!("7z extract failed: {e}"))
            }
        })?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        if stderr_needs_password(&stderr, &stdout) {
            return Err(ArchiveError::NeedPassword {
                wrong: password.is_some(),
            });
        }
        let msg = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("Archive extraction failed")
            .trim()
            .to_string();
        return Err(ArchiveError::Message(msg));
    }
    Ok(())
}

/// Extract one member from an archive into a temporary directory (for F3 View / opening).
/// Returns `(temp_root_to_cleanup, extracted_file_path)`.
pub fn extract_member_to_temp(
    archive_path: &Path,
    inner_path: &str,
    password: Option<&str>,
) -> Result<(PathBuf, PathBuf), ArchiveError> {
    let norm = normalize_inner_path(inner_path);
    if norm.is_empty() {
        return Err(ArchiveError::Message("Empty archive member path".into()));
    }
    let tmp = make_temp_extract_dir("view")
        .map_err(|e| ArchiveError::Message(format!("Cannot create temp directory: {e}")))?;
    if let Err(e) = extract_raw_to_dir(archive_path, &[norm.clone()], &tmp, password) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    let extracted = tmp.join(&norm);
    if extracted.exists() {
        return Ok((tmp, extracted));
    }
    let _ = fs::remove_dir_all(&tmp);
    Err(ArchiveError::Message(format!(
        "Extracted member not found: {norm}"
    )))
}

/// Extract selected archive members (relative to `base_inner_dir`) directly into `dest_dir`.
#[cfg(test)]
pub fn extract_members_to_dir(
    archive_path: &Path,
    inner_paths: &[String],
    base_inner_dir: &str,
    dest_dir: &Path,
    password: Option<&str>,
) -> Result<Vec<PathBuf>, ArchiveError> {
    let norm_paths: Vec<String> = inner_paths
        .iter()
        .map(|p| normalize_inner_path(p))
        .filter(|p| !p.is_empty())
        .collect();
    if norm_paths.is_empty() {
        return Ok(Vec::new());
    }
    let tmp = make_temp_extract_dir("extract")
        .map_err(|e| ArchiveError::Message(format!("Cannot create temp directory: {e}")))?;
    if let Err(e) = extract_raw_to_dir(archive_path, &norm_paths, &tmp, password) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }

    fs::create_dir_all(dest_dir)
        .map_err(|e| ArchiveError::Message(format!("Cannot create destination directory: {e}")))?;

    let base_norm = normalize_inner_path(base_inner_dir);
    let mut produced = Vec::new();
    for inner in &norm_paths {
        let src_in_tmp = tmp.join(inner);
        if !src_in_tmp.exists() {
            continue;
        }
        let rel = if !base_norm.is_empty() {
            inner
                .strip_prefix(&format!("{base_norm}/"))
                .unwrap_or(inner.as_str())
        } else {
            inner.as_str()
        };
        let dst = dest_dir.join(rel);
        if let Some(par) = dst.parent() {
            let _ = fs::create_dir_all(par);
        }
        copy_tree_overwrite(&src_in_tmp, &dst)
            .map_err(|e| ArchiveError::Message(format!("Failed writing {}: {e}", dst.display())))?;
        produced.push(dst);
    }

    let _ = fs::remove_dir_all(&tmp);
    Ok(produced)
}

/// Extract selected archive members into a private temp staging folder and return
/// `(temp_root, staged_top_level_paths)` so the caller can feed them through `spawn_file_op_interactive`
/// with full conflict resolution & progress modal!
pub fn stage_members_for_copy(
    archive_path: &Path,
    inner_paths: &[String],
    base_inner_dir: &str,
    password: Option<&str>,
) -> Result<(PathBuf, Vec<PathBuf>), ArchiveError> {
    let norm_paths: Vec<String> = inner_paths
        .iter()
        .map(|p| normalize_inner_path(p))
        .filter(|p| !p.is_empty())
        .collect();
    if norm_paths.is_empty() {
        return Err(ArchiveError::Message("No archive members selected".into()));
    }
    let tmp = make_temp_extract_dir("stage")
        .map_err(|e| ArchiveError::Message(format!("Cannot create temp directory: {e}")))?;
    if let Err(e) = extract_raw_to_dir(archive_path, &norm_paths, &tmp, password) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    let base_norm = normalize_inner_path(base_inner_dir);
    let mut staged = Vec::new();
    for inner in &norm_paths {
        let p = tmp.join(inner);
        if p.exists() {
            staged.push(p);
        } else if !base_norm.is_empty() {
            let alt = tmp.join(&base_norm).join(inner);
            if alt.exists() {
                staged.push(alt);
            }
        }
    }
    if staged.is_empty() {
        let _ = fs::remove_dir_all(&tmp);
        return Err(ArchiveError::Message("No matching archive members extracted".into()));
    }
    Ok((tmp, staged))
}

#[cfg(test)]
fn copy_tree_overwrite(src: &Path, dst: &Path) -> io::Result<()> {
    let md = fs::symlink_metadata(src)?;
    if md.is_dir() && !md.file_type().is_symlink() {
        fs::create_dir_all(dst)?;
        for ent in fs::read_dir(src)? {
            let ent = ent?;
            copy_tree_overwrite(&ent.path(), &dst.join(ent.file_name()))?;
        }
        Ok(())
    } else {
        if let Some(par) = dst.parent() {
            fs::create_dir_all(par)?;
        }
        fs::copy(src, dst)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_tmp(tag: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("nfua-cmd-arctest-{tag}-{}-{ts}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn test_archive_vfs_zip_browse_subdir_extract_and_exit() {
        let tmp = mk_tmp("zip");
        let src_dir = tmp.join("src");
        fs::create_dir_all(src_dir.join("docs/nested")).unwrap();
        fs::write(src_dir.join("readme.txt"), "hello archive root").unwrap();
        fs::write(src_dir.join("docs/guide.md"), "guide body").unwrap();
        fs::write(src_dir.join("docs/nested/deep.txt"), "deep payload 123").unwrap();

        let zip_path = tmp.join("bundle.zip");
        let st = Command::new("zip")
            .args(["-r", "-q"])
            .arg(&zip_path)
            .args(["readme.txt", "docs"])
            .current_dir(&src_dir)
            .status()
            .expect("zip tool must be installed");
        assert!(st.success(), "creating temp zip failed");
        assert!(is_browsable_archive("bundle.zip"));
        assert!(is_browsable_archive("pkg.deb"));
        assert!(is_browsable_archive("data.tar.zst"));

        // 1. Load archive index and browse root
        let mut cache = ArchiveCache::default();
        let idx = cache.load(&zip_path).expect("load zip index");
        let vfs_root = ArchiveVfs::root(zip_path.clone());
        let root_entries = idx.list_entries(&vfs_root.inner_dir, false);
        let root_names: Vec<&str> = root_entries.iter().map(|e| e.name.as_str()).collect();
        assert!(root_names.contains(&"readme.txt"), "root missing readme.txt: {root_names:?}");
        assert!(root_names.contains(&"docs"), "root missing docs dir: {root_names:?}");
        let docs_ent = root_entries.iter().find(|e| e.name == "docs").unwrap();
        assert!(docs_ent.is_dir);
        assert_eq!(docs_ent.archive_inner.as_deref(), Some("docs"));

        // 2. Navigate into nested subdirectory
        let vfs_docs = vfs_root.join_dir("docs");
        let docs_entries = idx.list_entries(&vfs_docs.inner_dir, false);
        assert!(docs_entries.iter().any(|e| e.name == "guide.md" && !e.is_dir));
        assert!(docs_entries.iter().any(|e| e.name == "nested" && e.is_dir));

        let vfs_nested = vfs_docs.join_dir("docs/nested");
        let nested_entries = idx.list_entries(&vfs_nested.inner_dir, false);
        assert_eq!(nested_entries.len(), 1);
        assert_eq!(nested_entries[0].name, "deep.txt");
        assert_eq!(nested_entries[0].size, 16);

        // 3. Extract single member to temp (F3 View flow)
        let (view_tmp, extracted_file) =
            extract_member_to_temp(&zip_path, "docs/nested/deep.txt", None).unwrap();
        assert_eq!(fs::read_to_string(&extracted_file).unwrap(), "deep payload 123");
        let _ = fs::remove_dir_all(&view_tmp);

        // 4. Extract member to opposite pane destination (F5 Copy flow)
        let out_dir = tmp.join("out");
        let produced = extract_members_to_dir(
            &zip_path,
            &["docs/nested/deep.txt".to_string()],
            "docs/nested",
            &out_dir,
            None,
        )
        .unwrap();
        assert_eq!(produced.len(), 1);
        assert_eq!(fs::read_to_string(out_dir.join("deep.txt")).unwrap(), "deep payload 123");

        // 5. Navigate `..` step-by-step back out to real filesystem
        let (up1, sel1) = vfs_nested.parent_vfs().unwrap();
        assert_eq!(up1.inner_dir, "docs");
        assert_eq!(sel1, "nested");
        let (up2, sel2) = up1.parent_vfs().unwrap();
        assert_eq!(up2.inner_dir, "");
        assert_eq!(sel2, "docs");
        assert!(up2.parent_vfs().is_none(), "at archive root, parent_vfs returns None to exit to real FS");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_archive_vfs_tar_gz_and_7z_parser() {
        let tmp = mk_tmp("tar");
        let src_dir = tmp.join("src");
        fs::create_dir_all(src_dir.join("sub")).unwrap();
        fs::write(src_dir.join("sub/hello.txt"), "tar-content").unwrap();
        let tar_path = tmp.join("sample.tar.gz");
        let st = Command::new("tar")
            .args(["-czf"])
            .arg(&tar_path)
            .args(["-C"])
            .arg(&src_dir)
            .arg("sub/hello.txt")
            .status()
            .unwrap();
        assert!(st.success());

        let idx = load_archive_index(&tar_path, None).unwrap();
        let root = idx.list_entries("", false);
        assert!(root.iter().any(|e| e.name == "sub" && e.is_dir));
        let sub = idx.list_entries("sub", false);
        assert!(sub.iter().any(|e| e.name == "hello.txt" && !e.is_dir));

        let (vt, ef) = extract_member_to_temp(&tar_path, "sub/hello.txt", None).unwrap();
        assert_eq!(fs::read_to_string(&ef).unwrap(), "tar-content");
        let _ = fs::remove_dir_all(&vt);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn w2_temp_extract_dir_is_private_and_fresh() {
        use std::os::unix::fs::PermissionsExt;
        let a = make_temp_extract_dir("w2priv").unwrap();
        let b = make_temp_extract_dir("w2priv").unwrap();
        assert_ne!(a, b, "every call gets its own new folder");
        let mode = fs::metadata(&a).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "extracted (maybe decrypted) members stay private");
        let _ = fs::remove_dir_all(&a);
        let _ = fs::remove_dir_all(&b);
    }

    #[test]
    fn w2_archive_password_goes_through_stdin_not_argv() {
        if Command::new("7z").arg("i").stdout(Stdio::null()).stderr(Stdio::null()).status().is_err() {
            return; // 7z not installed
        }
        let tmp = mk_tmp("w2pw");
        let src = tmp.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("secret.txt"), "hidden payload").unwrap();
        let arc = tmp.join("locked.7z");
        // Header encryption: even the listing needs the password.
        let st = Command::new("7z")
            .args(["a", "-pw2-test-pass", "-mhe=on", "-bd", "-y"])
            .arg(&arc)
            .arg(src.join("secret.txt"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(st.success());

        assert!(matches!(load_archive_index(&arc, None), Err(ArchiveError::NeedPassword { wrong: false })));
        assert!(matches!(
            load_archive_index(&arc, Some("not-it")),
            Err(ArchiveError::NeedPassword { wrong: true })
        ));
        let idx = load_archive_index(&arc, Some("w2-test-pass")).expect("listing with password");
        assert!(idx.list_entries("", true).iter().any(|e| e.name == "secret.txt"));
        let (vt, ef) = extract_member_to_temp(&arc, "secret.txt", Some("w2-test-pass")).unwrap();
        assert_eq!(fs::read_to_string(&ef).unwrap(), "hidden payload");
        assert!(matches!(
            extract_member_to_temp(&arc, "secret.txt", Some("nope")),
            Err(ArchiveError::NeedPassword { wrong: true })
        ));
        let _ = fs::remove_dir_all(&vt);
        let _ = fs::remove_dir_all(&tmp);
    }
}
