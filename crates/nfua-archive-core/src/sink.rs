//! Race-free extraction sink.
//!
//! - The destination is opened once; every directory below it is reached component by component
//!   with `openat(O_DIRECTORY | O_NOFOLLOW)` from a descriptor already held, so no symlink or
//!   swapped directory can redirect a write outside the root, however the tree changes meanwhile.
//! - Files are written to `.nfa-<random>.part` (`O_CREAT | O_EXCL | O_NOFOLLOW`, mode 0600),
//!   capped at their declared size, then given their mode and time and moved in place with
//!   `renameat2(RENAME_NOREPLACE)`. An existing regular file is only replaced on purpose;
//!   directories and symlinks never are.
//! - setuid, setgid and sticky bits are always dropped, the umask applies, `+x` is dropped on
//!   `.desktop` / `.AppImage`. Nothing is ever `chown`ed.
//! - Devices, FIFOs and sockets are skipped. Symlinks are skipped unless the policy allows ones
//!   that stay inside, and those are created last. Hardlinks become copies of members already
//!   written by the same job.
//! - Extraction goes to a private stage directory on the destination file system, reached only
//!   through the descriptor returned when it was made; its top-level items are then moved into
//!   the destination without replacing anything silently, and every failure puts the
//!   destination back exactly as it was (replaced files included).

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::path_guard::{safe_archive_member_path, sanitize_controls, split_member, symlink_stays_inside, symlink_target_ok};
use crate::{Error, JobControl, Result};

/// What to do with symlinks found in an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SymlinkPolicy {
    /// Never create them (default).
    #[default]
    Skip,
    /// Create relative links whose target stays inside the destination.
    SafeRelative,
}

/// Kinds of members that are never written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Special {
    Device,
    Fifo,
    Socket,
    Other,
}

/// What a finished extraction did besides writing files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    pub links: u64,
    /// Names refused by the path guard.
    pub rejected: Vec<String>,
    /// Devices, FIFOs, sockets.
    pub skipped_special: u64,
    /// Symlinks skipped (policy, or pointing outside).
    pub skipped_links: u64,
    /// Hardlinks whose target was not part of this job.
    pub skipped_hardlinks: u64,
    /// Names whose control characters were replaced: `(original, written)`.
    pub renamed: Vec<(String, String)>,
    /// Members whose mode could not be set (the file system refused `chmod`).
    pub mode_failed: Vec<String>,
}

/// Most names kept in a report list; the rest are only counted.
const REPORT_NAMES: usize = 1000;

fn note(list: &mut Vec<String>, name: &str) {
    if list.len() < REPORT_NAMES {
        list.push(name.to_string());
    }
}

fn cstr(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in name"))
}

fn last_err() -> io::Error {
    io::Error::last_os_error()
}

/// Open a directory relative to `dir` without following a symlink.
fn openat_dir(dir: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: `dir` is an open descriptor and `name` a valid C string.
    let fd = unsafe {
        libc::openat(dir, name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
    };
    if fd < 0 {
        return Err(last_err());
    }
    // SAFETY: `fd` is a fresh descriptor owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Open the destination root itself (it may not be a symlink).
pub fn open_root(path: &Path) -> io::Result<OwnedFd> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    // SAFETY: valid C string.
    let fd = unsafe {
        libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
    };
    if fd < 0 {
        return Err(last_err());
    }
    // SAFETY: fresh descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fstatat_nofollow(dir: RawFd, name: &CStr) -> io::Result<libc::stat> {
    // SAFETY: zeroed stat is a valid out-buffer; `dir` and `name` are valid.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(last_err());
    }
    Ok(st)
}

fn rename_noreplace(from_dir: RawFd, from: &CStr, to_dir: RawFd, to: &CStr) -> io::Result<()> {
    // SAFETY: valid descriptors and C strings.
    let r = unsafe { libc::renameat2(from_dir, from.as_ptr(), to_dir, to.as_ptr(), libc::RENAME_NOREPLACE) };
    if r != 0 {
        return Err(last_err());
    }
    Ok(())
}

fn rename_replace(from_dir: RawFd, from: &CStr, to_dir: RawFd, to: &CStr) -> io::Result<()> {
    // SAFETY: valid descriptors and C strings.
    if unsafe { libc::renameat(from_dir, from.as_ptr(), to_dir, to.as_ptr()) } != 0 {
        return Err(last_err());
    }
    Ok(())
}

fn unlink_file(dir: RawFd, name: &CStr) {
    // SAFETY: valid descriptor and C string; a failure leaves the name in place.
    unsafe {
        libc::unlinkat(dir, name.as_ptr(), 0);
    }
}

/// Remove `name` below `dir` recursively without following any symlink.
pub fn remove_tree_at(dir: RawFd, name: &str) -> io::Result<()> {
    let c = cstr(name)?;
    let st = match fstatat_nofollow(dir, &c) {
        Ok(st) => st,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
        let sub = openat_dir(dir, &c)?;
        // Make sure we may delete inside even if the archive made it read-only.
        // SAFETY: valid descriptor.
        unsafe {
            libc::fchmod(sub.as_raw_fd(), 0o700);
        }
        for child in list_dir(sub.as_raw_fd())? {
            remove_tree_at(sub.as_raw_fd(), &child)?;
        }
        // SAFETY: valid descriptor and C string.
        if unsafe { libc::unlinkat(dir, c.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
            return Err(last_err());
        }
    } else {
        // SAFETY: valid descriptor and C string.
        if unsafe { libc::unlinkat(dir, c.as_ptr(), 0) } != 0 {
            return Err(last_err());
        }
    }
    Ok(())
}

/// Names in an open directory (not `.` / `..`). Non-UTF-8 names are skipped: this crate never
/// creates them.
fn list_dir(dir: RawFd) -> io::Result<Vec<String>> {
    // SAFETY: duplicate so `closedir` does not close the caller's descriptor.
    let dup = unsafe { libc::fcntl(dir, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(last_err());
    }
    // SAFETY: `dup` is ours; `fdopendir` takes it over.
    let dp = unsafe { libc::fdopendir(dup) };
    if dp.is_null() {
        // SAFETY: `fdopendir` failed, so `dup` is still ours to close.
        unsafe { libc::close(dup) };
        return Err(last_err());
    }
    // SAFETY: rewind in case the descriptor was read before.
    unsafe { libc::rewinddir(dp) };
    let mut out = Vec::new();
    loop {
        // SAFETY: `dp` is a valid stream until `closedir`.
        let ent = unsafe { libc::readdir(dp) };
        if ent.is_null() {
            break;
        }
        // SAFETY: `d_name` is NUL-terminated inside the entry.
        let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        let b = name.to_bytes();
        if b == b"." || b == b".." {
            continue;
        }
        if let Ok(s) = std::str::from_utf8(b) {
            out.push(s.to_string());
        }
    }
    // SAFETY: closes `dp` and `dup`.
    unsafe { libc::closedir(dp) };
    Ok(out)
}

/// The process umask, read without changing it (`/proc/self/status`).
fn umask() -> u32 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("Umask:"))
                .and_then(|v| u32::from_str_radix(v.trim(), 8).ok())
        })
        .unwrap_or(0o022)
}

static PART_SEQ: AtomicU64 = AtomicU64::new(0);

/// A temporary name nobody can guess in advance.
fn part_name() -> String {
    let mut r = [0u8; 8];
    // SAFETY: valid buffer; on failure the sequence number still makes it unique.
    unsafe { libc::getrandom(r.as_mut_ptr().cast(), r.len(), 0) };
    let seq = PART_SEQ.fetch_add(1, Ordering::Relaxed);
    format!(".nfa-{:016x}{seq:x}.part", u64::from_le_bytes(r))
}

fn set_times(fd: RawFd, mtime: i64) {
    if mtime <= 0 {
        return;
    }
    let ts = libc::timespec { tv_sec: mtime as libc::time_t, tv_nsec: 0 };
    let times = [ts, ts];
    // SAFETY: valid descriptor and two timespecs.
    unsafe { libc::futimens(fd, times.as_ptr()) };
}

/// A member's file mode as written: permission bits only, umask applied, `+x` dropped where
/// it would make a downloaded launcher runnable.
pub fn final_mode(name: &str, archive_mode: Option<u32>, umask: u32) -> u32 {
    let mut m = archive_mode.map_or(0o666, |m| m & 0o777) & !umask & 0o777;
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".desktop") || lower.ends_with(".appimage") {
        m &= !0o111;
    }
    m
}

/// A file write in progress: data goes to the `.part` file.
pub struct PartFile {
    parent: OwnedFd,
    part: CString,
    final_name: CString,
    file: File,
    written: u64,
    cap: Option<u64>,
}

impl PartFile {
    pub fn written(&self) -> u64 {
        self.written
    }
}

impl Write for PartFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(cap) = self.cap {
            if self.written + buf.len() as u64 > cap {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "member is larger than declared"));
            }
        }
        let n = self.file.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        // Only still here when the write was abandoned.
        unlink_file(self.parent.as_raw_fd(), &self.part);
    }
}

/// The extraction target below one root.
pub struct SafeTree {
    root: OwnedFd,
    policy: SymlinkPolicy,
    umask: u32,
    /// Last opened parent directory, so files of one directory do not re-walk the path.
    cache: Option<(String, OwnedFd)>,
    /// Regular files written: member path -> its final rel path.
    written: HashMap<String, String>,
    links: Vec<(String, String, i64)>,
    hardlinks: Vec<(String, String)>,
    dir_meta: Vec<(String, u32, i64)>,
    /// Bytes written so far and the most this job may write (`budget`).
    bytes: u64,
    cap_total: Option<u64>,
    pub report: Report,
}

impl SafeTree {
    /// Extract below the existing directory `root`.
    pub fn open(root: &Path, policy: SymlinkPolicy) -> io::Result<Self> {
        Ok(Self::from_fd(open_root(root)?, policy))
    }

    pub fn from_fd(root: OwnedFd, policy: SymlinkPolicy) -> Self {
        Self {
            root,
            policy,
            umask: umask(),
            cache: None,
            written: HashMap::new(),
            links: Vec::new(),
            hardlinks: Vec::new(),
            dir_meta: Vec::new(),
            bytes: 0,
            cap_total: None,
            report: Report::default(),
        }
    }

    /// Never write more than `bytes` in total (approved budget + slack).
    pub fn set_total_cap(&mut self, bytes: u64) {
        self.cap_total = Some(bytes);
    }

    pub fn root_fd(&self) -> RawFd {
        self.root.as_raw_fd()
    }

    /// Clean form of a member name, or `None` (counted as rejected).
    fn clean(&mut self, raw: &str) -> Option<String> {
        match safe_archive_member_path(raw) {
            Ok(c) => {
                let (s, changed) = sanitize_controls(&c);
                if changed {
                    self.report.renamed.push((c, s.clone()));
                }
                Some(s)
            }
            Err(_) => {
                self.report.rejected.push(raw.to_string());
                None
            }
        }
    }

    /// The directory `rel` (`""` = root), created (0700 for now) when `create`.
    fn dir(&mut self, rel: &str, create: bool) -> io::Result<OwnedFd> {
        if let Some((k, fd)) = &self.cache {
            if k == rel {
                // SAFETY: duplicate a descriptor we hold.
                let d = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
                if d >= 0 {
                    // SAFETY: fresh descriptor.
                    return Ok(unsafe { OwnedFd::from_raw_fd(d) });
                }
            }
        }
        // SAFETY: duplicate the root so the walk owns its own descriptor.
        let d = unsafe { libc::fcntl(self.root.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if d < 0 {
            return Err(last_err());
        }
        // SAFETY: fresh descriptor.
        let mut cur = unsafe { OwnedFd::from_raw_fd(d) };
        let mut walked = String::new();
        for comp in rel.split('/').filter(|c| !c.is_empty()) {
            let c = cstr(comp)?;
            if !walked.is_empty() {
                walked.push('/');
            }
            walked.push_str(comp);
            cur = match openat_dir(cur.as_raw_fd(), &c) {
                Ok(fd) => fd,
                Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                    // SAFETY: valid descriptor and C string.
                    if unsafe { libc::mkdirat(cur.as_raw_fd(), c.as_ptr(), 0o700) } != 0 {
                        let e = last_err();
                        if e.kind() != io::ErrorKind::AlreadyExists {
                            return Err(e);
                        }
                    } else {
                        self.report.dirs += 1;
                    }
                    openat_dir(cur.as_raw_fd(), &c)?
                }
                // ELOOP / ENOTDIR: a symlink or a file sits where a directory should be.
                Err(e) => return Err(e),
            };
        }
        // SAFETY: duplicate for the cache.
        let d = unsafe { libc::fcntl(cur.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if d >= 0 {
            // SAFETY: fresh descriptor.
            self.cache = Some((rel.to_string(), unsafe { OwnedFd::from_raw_fd(d) }));
        }
        Ok(cur)
    }

    /// A directory member.
    pub fn mkdir(&mut self, raw: &str, mode: Option<u32>, mtime: i64) -> Result<()> {
        let Some(rel) = self.clean(raw) else { return Ok(()) };
        self.dir(&rel, true).map_err(|e| refused(&rel, e))?;
        self.dir_meta.push((rel, mode.unwrap_or(0o755), mtime));
        Ok(())
    }

    /// Start writing regular file `raw`; `size` (when known) caps the data. Returns `None` when
    /// the name was refused (counted in the report).
    pub fn begin_file(&mut self, raw: &str, size: Option<u64>) -> Result<Option<(String, PartFile)>> {
        let Some(rel) = self.clean(raw) else { return Ok(None) };
        let (parent_rel, name) = split_member(&rel);
        let parent = self.dir(parent_rel, true).map_err(|e| refused(&rel, e))?;
        let part = cstr(&part_name())?;
        // SAFETY: valid descriptor and C string.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                part.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(refused(&rel, last_err()));
        }
        let cap = match (size, self.cap_total) {
            (Some(s), Some(t)) => Some(s.min(t.saturating_sub(self.bytes))),
            (Some(s), None) => Some(s),
            (None, Some(t)) => Some(t.saturating_sub(self.bytes)),
            (None, None) => None,
        };
        let pf = PartFile {
            final_name: cstr(name)?,
            part,
            parent,
            // SAFETY: fresh descriptor.
            file: unsafe { File::from_raw_fd(fd) },
            written: 0,
            cap,
        };
        Ok(Some((rel, pf)))
    }

    /// Finish a file: check the size, set mode and time, move it in place. `replace` lets a
    /// later member of the same name replace a regular file this job wrote.
    pub fn commit_file(
        &mut self,
        rel: &str,
        mut pf: PartFile,
        expect: Option<u64>,
        mode: Option<u32>,
        mtime: i64,
    ) -> Result<u64> {
        if let Some(e) = expect {
            if pf.written != e {
                return Err(Error::Damaged(format!("{rel}: {} of {e} bytes", pf.written)));
            }
        }
        pf.file.flush()?;
        let m = final_mode(rel, mode, self.umask);
        // SAFETY: valid descriptor.
        if unsafe { libc::fchmod(pf.file.as_raw_fd(), m) } != 0 {
            note(&mut self.report.mode_failed, rel);
        }
        set_times(pf.file.as_raw_fd(), mtime);
        let parent = pf.parent.as_raw_fd();
        match rename_noreplace(parent, &pf.part, parent, &pf.final_name) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                // Only a regular file this job wrote may be replaced (duplicate member names);
                // never a directory, a symlink or anything that was there before.
                let st = fstatat_nofollow(parent, &pf.final_name)?;
                if st.st_mode & libc::S_IFMT != libc::S_IFREG || !self.written.contains_key(rel) {
                    return Err(Error::Refused(format!("{rel}: already exists")));
                }
                rename_replace(parent, &pf.part, parent, &pf.final_name)?;
            }
            Err(e) => return Err(refused(rel, e)),
        }
        // Moved: nothing left to clean up.
        pf.part = CString::default();
        let n = pf.written;
        self.bytes += n;
        self.report.files += 1;
        self.report.bytes += n;
        self.written.insert(rel.to_string(), rel.to_string());
        Ok(n)
    }

    /// Write regular file `raw` from `data` (at most `size` bytes when known).
    pub fn write_file(
        &mut self,
        raw: &str,
        data: &mut dyn Read,
        size: Option<u64>,
        mode: Option<u32>,
        mtime: i64,
        ctl: &JobControl,
    ) -> Result<u64> {
        let Some((rel, mut pf)) = self.begin_file(raw, size)? else { return Ok(0) };
        ctl.set_current(&rel);
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            ctl.checkpoint()?;
            let n = match data.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if crate::is_cancel(&e) || ctl.is_cancelled() => return Err(Error::Cancelled),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::InvalidData => return Err(Error::Damaged(format!("{rel}: {e}"))),
                Err(e) => return Err(e.into()),
            };
            pf.write_all(&buf[..n]).map_err(|e| {
                if e.kind() == io::ErrorKind::InvalidData {
                    if self.cap_total.is_some_and(|t| self.bytes + pf.written + n as u64 > t) {
                        Error::Refused(format!("{rel}: the archive unpacks to more than approved"))
                    } else {
                        Error::Damaged(format!("{rel}: more data than declared"))
                    }
                } else {
                    Error::Io(e)
                }
            })?;
            ctl.add_done(n as u64);
        }
        self.commit_file(&rel, pf, size, mode, mtime)
    }

    /// A symlink member: created at the end when the policy allows and it stays inside.
    pub fn symlink(&mut self, raw: &str, target: &str, mtime: i64) {
        let Some(rel) = self.clean(raw) else { return };
        if self.policy == SymlinkPolicy::Skip || !symlink_stays_inside(&rel, target) {
            self.report.skipped_links += 1;
            return;
        }
        self.links.push((rel, target.to_string(), mtime));
    }

    /// A symlink member that is not looked at (its target is too long).
    pub fn skip_symlink(&mut self) {
        self.report.skipped_links += 1;
    }

    /// A hardlink member: becomes a copy of `target` if this job writes that member.
    pub fn hardlink(&mut self, raw: &str, target: &str) {
        let (Some(rel), Ok(t)) = (self.clean(raw), safe_archive_member_path(target)) else {
            self.report.skipped_hardlinks += 1;
            return;
        };
        self.hardlinks.push((rel, t));
    }

    /// A device, FIFO or socket: never written.
    pub fn special(&mut self, _raw: &str, _kind: Special) {
        self.report.skipped_special += 1;
    }

    /// Hardlink copies, then symlinks (so no file write could ever pass through one), then the
    /// directories' own modes and times, deepest first.
    pub fn finish(mut self, ctl: &JobControl) -> Result<Report> {
        for (rel, target) in std::mem::take(&mut self.hardlinks) {
            if !self.written.contains_key(&target) {
                self.report.skipped_hardlinks += 1;
                continue;
            }
            let (tp, tn) = split_member(&target);
            let tdir = self.dir(tp, false)?;
            let tname = cstr(tn)?;
            // SAFETY: valid descriptor and C string.
            let fd = unsafe {
                libc::openat(tdir.as_raw_fd(), tname.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            };
            if fd < 0 {
                self.report.skipped_hardlinks += 1;
                continue;
            }
            // SAFETY: fresh descriptor.
            let mut src = unsafe { File::from_raw_fd(fd) };
            let meta = src.metadata()?;
            let mtime = meta.mtime_secs();
            self.write_file(&rel, &mut src, Some(meta.len()), Some(meta.mode_bits()), mtime, ctl)?;
        }
        let links = std::mem::take(&mut self.links);
        let link_set: std::collections::HashSet<&str> = links.iter().map(|(r, _, _)| r.as_str()).collect();
        for (rel, target, _mtime) in &links {
            if !symlink_target_ok(rel, target, &|p| link_set.contains(p)) {
                self.report.skipped_links += 1;
                continue;
            }
            let (lp, ln) = split_member(rel);
            let dir = self.dir(lp, true).map_err(|e| refused(rel, e))?;
            let (t, n) = (cstr(target)?, cstr(ln)?);
            // SAFETY: valid descriptor and C strings.
            if unsafe { libc::symlinkat(t.as_ptr(), dir.as_raw_fd(), n.as_ptr()) } == 0 {
                self.report.links += 1;
            } else {
                self.report.skipped_links += 1;
            }
        }
        let mut metas = std::mem::take(&mut self.dir_meta);
        metas.sort_by_key(|(rel, _, _)| std::cmp::Reverse(rel.matches('/').count()));
        for (rel, mode, mtime) in metas {
            if let Ok(d) = self.dir(&rel, false) {
                // The owner keeps full access, so the tree can always be moved and removed.
                let m = (mode & 0o777 & !self.umask) | 0o700;
                // SAFETY: valid descriptor.
                if unsafe { libc::fchmod(d.as_raw_fd(), m) } != 0 {
                    note(&mut self.report.mode_failed, &rel);
                }
                set_times(d.as_raw_fd(), mtime);
            }
        }
        Ok(self.report)
    }
}

trait MetaBits {
    fn mtime_secs(&self) -> i64;
    fn mode_bits(&self) -> u32;
}

impl MetaBits for std::fs::Metadata {
    fn mtime_secs(&self) -> i64 {
        std::os::unix::fs::MetadataExt::mtime(self)
    }
    fn mode_bits(&self) -> u32 {
        std::os::unix::fs::MetadataExt::mode(self)
    }
}

fn refused(rel: &str, e: io::Error) -> Error {
    match e.raw_os_error() {
        Some(libc::ELOOP) | Some(libc::ENOTDIR) => {
            Error::Refused(format!("{rel}: a symlink or file is in the way, not written"))
        }
        Some(libc::ENOSPC) => Error::Refused("the disk is full".into()),
        _ => Error::Io(io::Error::new(e.kind(), format!("{rel}: {e}"))),
    }
}

// ---------------------------------------------------------------------------
// Private stage and publishing
// ---------------------------------------------------------------------------

/// Prefix of private stage directories.
pub const STAGE_PREFIX: &str = ".nfua-extract-";

/// What to do when a top-level item already exists in the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Conflict {
    Skip,
    /// `name (2)`, `name (3)`, ...
    KeepBoth,
    /// Replace an existing regular file (never a directory or symlink).
    Replace,
    /// Stop and undo everything.
    Abort,
}

/// A fresh private (0700) directory `<prefix><random>` in `parent_fd`, and a descriptor on it
/// (opened without following anything, so later work never goes through the name again).
pub fn create_private_dir(parent_fd: RawFd, prefix: &str) -> io::Result<(String, OwnedFd)> {
    for _ in 0..100 {
        let mut r = [0u8; 8];
        // SAFETY: valid buffer; a short read only makes a clash (and a retry) likelier.
        unsafe { libc::getrandom(r.as_mut_ptr().cast(), r.len(), 0) };
        let name = format!("{prefix}{:016x}{:x}", u64::from_le_bytes(r), PART_SEQ.fetch_add(1, Ordering::Relaxed));
        let c = cstr(&name)?;
        // SAFETY: valid descriptor and C string.
        if unsafe { libc::mkdirat(parent_fd, c.as_ptr(), 0o700) } == 0 {
            match openat_dir(parent_fd, &c) {
                Ok(fd) => return Ok((name, fd)),
                Err(e) => {
                    // SAFETY: valid descriptor and C string; only an empty directory goes.
                    unsafe { libc::unlinkat(parent_fd, c.as_ptr(), libc::AT_REMOVEDIR) };
                    return Err(e);
                }
            }
        }
        let e = last_err();
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e);
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "no free private name"))
}

/// A fresh private stage in the destination: its name and a descriptor every write goes through.
pub fn create_stage(dest_fd: RawFd) -> io::Result<(String, OwnedFd)> {
    create_private_dir(dest_fd, STAGE_PREFIX)
}

fn same_inode(a: &libc::stat, b: &libc::stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

fn fstat_fd(fd: RawFd) -> io::Result<libc::stat> {
    // SAFETY: zeroed stat is a valid out-buffer for an open descriptor.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(last_err());
    }
    Ok(st)
}

/// Remove everything inside the directory held by `fd` (never following a symlink).
pub fn empty_dir(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: valid descriptor; the owner may always delete inside.
    unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) };
    for child in list_dir(fd.as_raw_fd())? {
        remove_tree_at(fd.as_raw_fd(), &child)?;
    }
    Ok(())
}

/// Empty the private directory held by `fd`, then remove its entry `name` in `parent_fd` only
/// while that name is still this very directory.
pub fn remove_private_dir(parent_fd: RawFd, name: &str, fd: &OwnedFd) -> io::Result<()> {
    empty_dir(fd)?;
    let c = cstr(name)?;
    match fstatat_nofollow(parent_fd, &c) {
        Ok(st) if same_inode(&st, &fstat_fd(fd.as_raw_fd())?) => {
            // SAFETY: valid descriptor and C string.
            if unsafe { libc::unlinkat(parent_fd, c.as_ptr(), libc::AT_REMOVEDIR) } != 0 {
                return Err(last_err());
            }
            Ok(())
        }
        Ok(_) => Err(io::Error::other("the private folder was moved")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn rename_exchange(a_dir: RawFd, a: &CStr, b_dir: RawFd, b: &CStr) -> io::Result<()> {
    // SAFETY: valid descriptors and C strings.
    if unsafe { libc::renameat2(a_dir, a.as_ptr(), b_dir, b.as_ptr(), libc::RENAME_EXCHANGE) } != 0 {
        return Err(last_err());
    }
    Ok(())
}

/// `name (2)`, keeping a final extension: `a.txt` -> `a (2).txt`.
pub fn numbered(name: &str, n: u32) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() && !ext.contains(' ') => {
            format!("{stem} ({n}).{ext}")
        }
        _ => format!("{name} ({n})"),
    }
}

/// One step [`publish`] can undo.
enum Undo {
    /// `name` was moved in (`st`: its inode, so only it is ever moved back out).
    Created { name: String, st: libc::stat },
    /// `name` in the destination and `staged` in the stage were swapped: the original file
    /// waits in the stage until the job has succeeded.
    Replaced { name: String, staged: CString, new: libc::stat },
}

/// Move the stage's top-level items into the destination without replacing anything the user
/// did not agree to. A replaced file is swapped into the stage (`RENAME_EXCHANGE`), never
/// overwritten. Any failure, cancel or [`Conflict::Abort`] moves every published item back into
/// the stage and swaps every replaced original back into place before the stage is removed, so
/// the destination is exactly as it was. Returns the names now in the destination.
pub fn publish(
    dest_fd: RawFd,
    stage: &str,
    stage_fd: &OwnedFd,
    ctl: &JobControl,
    ask: &mut dyn FnMut(&str, bool) -> Conflict,
) -> Result<Vec<String>> {
    let sfd = stage_fd.as_raw_fd();
    let mut undo: Vec<Undo> = Vec::new();
    let result = (|| -> Result<()> {
        let mut items = list_dir(sfd)?;
        items.sort();
        for name in items {
            ctl.checkpoint()?;
            let from = cstr(&name)?;
            let mut target = name.clone();
            let mut n = 2;
            loop {
                let to = cstr(&target)?;
                match rename_noreplace(sfd, &from, dest_fd, &to) {
                    Ok(()) => {
                        let st = fstatat_nofollow(dest_fd, &to)?;
                        undo.push(Undo::Created { name: target, st });
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        let existing = fstatat_nofollow(dest_fd, &to)?;
                        let incoming = fstatat_nofollow(sfd, &from)?;
                        let both_files = existing.st_mode & libc::S_IFMT == libc::S_IFREG
                            && incoming.st_mode & libc::S_IFMT == libc::S_IFREG;
                        if target != name {
                            // Already numbering: try the next number.
                            target = numbered(&name, n);
                            n += 1;
                            continue;
                        }
                        match ask(&name, both_files) {
                            Conflict::Skip => break,
                            Conflict::Abort => return Err(Error::Cancelled),
                            Conflict::Replace if both_files => {
                                ctl.checkpoint()?;
                                rename_exchange(sfd, &from, dest_fd, &to)?;
                                // The swap must have taken exactly the file that was asked about.
                                let out = fstatat_nofollow(sfd, &from)?;
                                if !same_inode(&out, &existing) || out.st_mode & libc::S_IFMT != libc::S_IFREG {
                                    let _ = rename_exchange(sfd, &from, dest_fd, &to);
                                    return Err(Error::Refused(format!("{name}: changed while extracting, not replaced")));
                                }
                                undo.push(Undo::Replaced { name: target, staged: from, new: incoming });
                                break;
                            }
                            Conflict::Replace | Conflict::KeepBoth => {
                                target = numbered(&name, n);
                                n += 1;
                            }
                        }
                    }
                    Err(e) => return Err(refused(&name, e)),
                }
            }
        }
        // Last chance to cancel: after this the job has succeeded.
        ctl.checkpoint()?;
        Ok(())
    })();
    if result.is_err() {
        roll_back(dest_fd, sfd, std::mem::take(&mut undo));
    }
    let _ = remove_private_dir(dest_fd, stage, stage_fd);
    result.map(|()| {
        undo.into_iter()
            .map(|u| match u {
                Undo::Created { name, .. } | Undo::Replaced { name, .. } => name,
            })
            .collect()
    })
}

/// Undo [`publish`]'s steps, last first.
fn roll_back(dest_fd: RawFd, sfd: RawFd, steps: Vec<Undo>) {
    for (i, step) in steps.into_iter().enumerate().rev() {
        match step {
            Undo::Created { name, st } => {
                let Ok(c) = cstr(&name) else { continue };
                // Only what this job moved in goes back out, never something put there since.
                if fstatat_nofollow(dest_fd, &c).is_ok_and(|now| same_inode(&now, &st)) {
                    let Ok(back) = cstr(&format!(".undo-{i}")) else { continue };
                    if rename_noreplace(dest_fd, &c, sfd, &back).is_err() {
                        let _ = remove_tree_at(dest_fd, &name);
                    }
                }
            }
            Undo::Replaced { name, staged, new } => {
                let Ok(c) = cstr(&name) else { continue };
                if fstatat_nofollow(dest_fd, &c).is_ok_and(|now| same_inode(&now, &new)) {
                    let _ = rename_exchange(sfd, &staged, dest_fd, &c);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(tag: &str) -> Self {
            let d = std::env::temp_dir().join(format!("nfua-arc-sink-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Self(d)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::process::Command::new("chmod").args(["-R", "u+rwx"]).arg(&self.0).status();
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn snapshot(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = walk(dir).into_iter().map(|p| p.strip_prefix(dir).unwrap().display().to_string()).collect();
        v.sort();
        v
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            out.push(p.clone());
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                out.extend(walk(&p));
            }
        }
        out
    }

    #[test]
    fn writes_files_dirs_modes_and_refuses_escapes() {
        let t = Tmp::new("basic");
        let root = t.0.join("dest");
        fs::create_dir(&root).unwrap();
        let outside = snapshot(&t.0);
        let ctl = JobControl::new();
        let mut tree = SafeTree::open(&root, SymlinkPolicy::Skip).unwrap();
        tree.mkdir("Звіт_2026/", Some(0o755), 1_700_000_000).unwrap();
        tree.write_file("Звіт_2026/їжак ґанок є.txt", &mut &b"hello"[..], Some(5), Some(0o4755), 1_700_000_000, &ctl).unwrap();
        tree.write_file("run.desktop", &mut &b"x"[..], Some(1), Some(0o755), 0, &ctl).unwrap();
        tree.write_file("../evil", &mut &b"x"[..], Some(1), None, 0, &ctl).unwrap();
        tree.write_file("/etc/evil", &mut &b"x"[..], Some(1), None, 0, &ctl).unwrap();
        tree.write_file("a\nb.txt", &mut &b"x"[..], Some(1), None, 0, &ctl).unwrap();
        tree.special("dev/null", Special::Device);
        tree.symlink("l", "/etc", 0);
        let rep = tree.finish(&ctl).unwrap();
        assert_eq!(rep.files, 3);
        assert_eq!(rep.rejected, ["../evil", "/etc/evil"]);
        assert_eq!(rep.skipped_special, 1);
        assert_eq!(rep.skipped_links, 1);
        assert_eq!(rep.renamed, [("a\nb.txt".to_string(), "a_b.txt".to_string())]);
        let f = root.join("Звіт_2026/їжак ґанок є.txt");
        assert_eq!(fs::read(&f).unwrap(), b"hello");
        let m = fs::metadata(&f).unwrap().permissions().mode() & 0o7777;
        assert_eq!(m & 0o7000, 0, "setuid stripped");
        assert_eq!(m, 0o755 & !umask());
        assert_eq!(fs::metadata(root.join("run.desktop")).unwrap().permissions().mode() & 0o111, 0);
        assert_eq!(std::os::unix::fs::MetadataExt::mtime(&fs::metadata(&f).unwrap()), 1_700_000_000);
        // Nothing appeared outside the destination, no .part file is left.
        let after: Vec<String> = snapshot(&t.0).into_iter().filter(|p| !p.starts_with("dest")).collect();
        assert_eq!(after, outside.into_iter().filter(|p| !p.starts_with("dest")).collect::<Vec<_>>());
        assert!(snapshot(&root).iter().all(|p| !p.contains(".part")));
    }

    #[test]
    fn planted_symlinks_are_never_followed() {
        let t = Tmp::new("planted");
        let root = t.0.join("dest");
        let out = t.0.join("out");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&out).unwrap();
        std::os::unix::fs::symlink(&out, root.join("sub")).unwrap();
        std::os::unix::fs::symlink(out.join("f"), root.join("file")).unwrap();
        let ctl = JobControl::new();
        let mut tree = SafeTree::open(&root, SymlinkPolicy::SafeRelative).unwrap();
        let e = tree.write_file("sub/x", &mut &b"x"[..], Some(1), None, 0, &ctl).unwrap_err();
        assert!(matches!(e, Error::Refused(_)), "{e}");
        // A file over an existing symlink is refused, not written through it.
        let e = tree.write_file("file", &mut &b"x"[..], Some(1), None, 0, &ctl).unwrap_err();
        assert!(matches!(e, Error::Refused(_)), "{e}");
        assert!(fs::read_dir(&out).unwrap().next().is_none(), "nothing written outside");
        // The root itself may not be a symlink.
        std::os::unix::fs::symlink(&out, t.0.join("rootlink")).unwrap();
        assert!(SafeTree::open(&t.0.join("rootlink"), SymlinkPolicy::Skip).is_err());
    }

    #[test]
    fn archive_symlink_then_write_through_it_is_refused() {
        // tar: `l -> ..`, then `l/escape`: the link only exists at the end, and writes never
        // follow links anyway.
        let t = Tmp::new("linkfirst");
        let root = t.0.join("dest");
        fs::create_dir(&root).unwrap();
        let ctl = JobControl::new();
        let mut tree = SafeTree::open(&root, SymlinkPolicy::SafeRelative).unwrap();
        tree.symlink("l", "..", 0);
        tree.symlink("top/in", "sub/target", 0);
        // Top-level links and links into another top-level item are never made.
        tree.symlink("in", "top/sub/target", 0);
        tree.symlink("top/out", "../other/f", 0);
        tree.write_file("l/escape", &mut &b"x"[..], Some(1), None, 0, &ctl).unwrap();
        let rep = tree.finish(&ctl).unwrap();
        assert!(!t.0.join("escape").exists());
        assert!(root.join("l/escape").is_file(), "l became a real directory");
        assert_eq!(rep.links, 1, "only the link inside its own item");
        assert_eq!(rep.skipped_links, 3);
        assert_eq!(fs::read_link(root.join("top/in")).unwrap(), Path::new("sub/target"));
    }

    #[test]
    fn race_flipping_dir_and_symlink_never_escapes() {
        let t = Tmp::new("race");
        let root = t.0.join("dest");
        let out = t.0.join("out");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&out).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flipper = {
            let (root, out, stop) = (root.clone(), out.clone(), stop.clone());
            std::thread::spawn(move || {
                let d = root.join("d");
                while !stop.load(Ordering::Relaxed) {
                    let _ = fs::remove_dir_all(&d);
                    let _ = fs::remove_file(&d);
                    let _ = std::os::unix::fs::symlink(&out, &d);
                    std::thread::yield_now();
                    let _ = fs::remove_file(&d);
                    let _ = fs::create_dir(&d);
                }
            })
        };
        let ctl = JobControl::new();
        for i in 0..1000 {
            let mut tree = SafeTree::open(&root, SymlinkPolicy::Skip).unwrap();
            let _ = tree.write_file(&format!("d/f{i}"), &mut &b"x"[..], Some(1), None, 0, &ctl);
        }
        stop.store(true, Ordering::Relaxed);
        flipper.join().unwrap();
        assert!(fs::read_dir(&out).unwrap().next().is_none(), "a write escaped through the flipping link");
    }

    #[test]
    fn sizes_caps_and_duplicates() {
        let t = Tmp::new("caps");
        let root = t.0.join("dest");
        fs::create_dir(&root).unwrap();
        let ctl = JobControl::new();
        let mut tree = SafeTree::open(&root, SymlinkPolicy::Skip).unwrap();
        // Lying sizes: more or fewer bytes than declared are damage, and nothing stays.
        assert!(matches!(tree.write_file("big", &mut &[0u8; 100][..], Some(10), None, 0, &ctl), Err(Error::Damaged(_))));
        assert!(matches!(tree.write_file("short", &mut &[0u8; 5][..], Some(10), None, 0, &ctl), Err(Error::Damaged(_))));
        assert!(!root.join("big").exists() && !root.join("short").exists());
        // Duplicate member names: the later one wins, still a regular file.
        tree.write_file("dup", &mut &b"one"[..], Some(3), None, 0, &ctl).unwrap();
        tree.write_file("dup", &mut &b"two"[..], Some(3), None, 0, &ctl).unwrap();
        assert_eq!(fs::read(root.join("dup")).unwrap(), b"two");
        // A directory is never replaced by a file.
        tree.mkdir("adir", None, 0).unwrap();
        assert!(tree.write_file("adir", &mut &b"x"[..], Some(1), None, 0, &ctl).is_err());
        // Global cap.
        tree.set_total_cap(tree.bytes + 4);
        assert!(matches!(tree.write_file("over", &mut &[1u8; 8][..], None, None, 0, &ctl), Err(Error::Refused(_))));
        // Cancel mid-file leaves no .part.
        let ctl2 = JobControl::new();
        ctl2.cancel();
        assert!(matches!(tree.write_file("c", &mut &[1u8; 4][..], Some(4), None, 0, &ctl2), Err(Error::Cancelled)));
        assert!(snapshot(&root).iter().all(|p| !p.contains(".part")));
    }

    #[test]
    fn hardlinks_copy_only_members_of_this_job() {
        let t = Tmp::new("hard");
        let root = t.0.join("dest");
        fs::create_dir(&root).unwrap();
        let ctl = JobControl::new();
        let mut tree = SafeTree::open(&root, SymlinkPolicy::Skip).unwrap();
        tree.write_file("a/orig", &mut &b"data"[..], Some(4), Some(0o640), 0, &ctl).unwrap();
        tree.hardlink("copy", "a/orig");
        tree.hardlink("shadow", "/etc/shadow");
        tree.hardlink("up", "../x");
        tree.hardlink("later", "not/written");
        let rep = tree.finish(&ctl).unwrap();
        assert_eq!(fs::read(root.join("copy")).unwrap(), b"data");
        use std::os::unix::fs::MetadataExt;
        assert_ne!(fs::metadata(root.join("copy")).unwrap().ino(), fs::metadata(root.join("a/orig")).unwrap().ino());
        assert_eq!(rep.skipped_hardlinks, 3);
    }

    fn fill(stage_fd: &OwnedFd, files: &[(&str, &[u8])]) {
        let ctl = JobControl::new();
        let mut tree = SafeTree::from_fd(stage_fd.try_clone().unwrap(), SymlinkPolicy::Skip);
        for (name, data) in files {
            tree.write_file(name, &mut &data[..], Some(data.len() as u64), None, 0, &ctl).unwrap();
        }
        tree.finish(&ctl).unwrap();
    }

    #[test]
    fn stage_publish_conflicts_and_undo() {
        let t = Tmp::new("stage");
        let dest = t.0.join("dest");
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("a.txt"), "old").unwrap();
        fs::create_dir(dest.join("dir")).unwrap();
        let dfd = open_root(&dest).unwrap();
        let ctl = JobControl::new();
        let content: &[(&str, &[u8])] = &[("a.txt", b"new"), ("dir/x", b"x"), ("fresh", b"f")];
        // Keep both.
        let (s, sfd) = create_stage(dfd.as_raw_fd()).unwrap();
        fill(&sfd, content);
        let names = publish(dfd.as_raw_fd(), &s, &sfd, &ctl, &mut |_, _| Conflict::KeepBoth).unwrap();
        assert_eq!(names, ["a (2).txt", "dir (2)", "fresh"]);
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "old");
        assert!(!dest.join(&s).exists(), "stage removed");
        // Replace: files only; a directory is never replaced.
        fs::remove_file(dest.join("fresh")).unwrap();
        let (s, sfd) = create_stage(dfd.as_raw_fd()).unwrap();
        fill(&sfd, content);
        let names = publish(dfd.as_raw_fd(), &s, &sfd, &ctl, &mut |_, _| Conflict::Replace).unwrap();
        assert_eq!(names, ["a.txt", "dir (3)", "fresh"]);
        assert_eq!(fs::read_to_string(dest.join("a.txt")).unwrap(), "new");
        assert!(!dest.join(&s).exists(), "stage (and the replaced original) removed");
        // Abort undoes what was moved.
        let before = snapshot(&dest);
        let (s, sfd) = create_stage(dfd.as_raw_fd()).unwrap();
        fill(&sfd, content);
        let mut asked = 0;
        let r = publish(dfd.as_raw_fd(), &s, &sfd, &ctl, &mut |_, _| {
            asked += 1;
            if asked == 2 { Conflict::Abort } else { Conflict::KeepBoth }
        });
        assert!(matches!(r, Err(Error::Cancelled)));
        assert_eq!(snapshot(&dest), before, "undo left the destination as it was");
        assert_eq!(numbered("a.tar.gz", 2), "a.tar (2).gz");
        assert_eq!(numbered("noext", 3), "noext (3)");
    }

    #[test]
    fn replace_then_abort_restores_the_original_byte_for_byte() {
        let t = Tmp::new("replace-abort");
        let dest = t.0.join("dest");
        fs::create_dir(&dest).unwrap();
        let original: Vec<u8> = (0..70_000u32).map(|i| (i * 7 + 3) as u8).collect();
        fs::write(dest.join("a.txt"), &original).unwrap();
        fs::set_permissions(dest.join("a.txt"), fs::Permissions::from_mode(0o640)).unwrap();
        let ino = std::os::unix::fs::MetadataExt::ino(&fs::metadata(dest.join("a.txt")).unwrap());
        fs::write(dest.join("b.txt"), "keep me").unwrap();
        let dfd = open_root(&dest).unwrap();
        let ctl = JobControl::new();
        let before = snapshot(&dest);
        let (s, sfd) = create_stage(dfd.as_raw_fd()).unwrap();
        fill(&sfd, &[("a.txt", b"replacement"), ("b.txt", b"second"), ("c.txt", b"new")]);
        // Replace a.txt, then abort on b.txt.
        let r = publish(dfd.as_raw_fd(), &s, &sfd, &ctl, &mut |name, _| if name == "a.txt" { Conflict::Replace } else { Conflict::Abort });
        assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
        assert_eq!(fs::read(dest.join("a.txt")).unwrap(), original, "the original is back");
        let m = fs::metadata(dest.join("a.txt")).unwrap();
        assert_eq!((std::os::unix::fs::MetadataExt::ino(&m), m.permissions().mode() & 0o777), (ino, 0o640), "the very same file");
        assert_eq!(fs::read_to_string(dest.join("b.txt")).unwrap(), "keep me");
        assert_eq!(snapshot(&dest), before);
        // Cancel after a replace: the same.
        let (s, sfd) = create_stage(dfd.as_raw_fd()).unwrap();
        fill(&sfd, &[("a.txt", b"replacement"), ("z.txt", b"z")]);
        let cancel = JobControl::new();
        let r = publish(dfd.as_raw_fd(), &s, &sfd, &cancel, &mut |_, _| {
            cancel.cancel();
            Conflict::Replace
        });
        assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
        assert_eq!(fs::read(dest.join("a.txt")).unwrap(), original);
        assert_eq!(snapshot(&dest), before);
    }

    #[test]
    fn stage_is_reached_only_through_its_descriptor_and_never_pruned() {
        let t = Tmp::new("stagefd");
        let dest = t.0.join("dest");
        let elsewhere = t.0.join("elsewhere");
        fs::create_dir_all(&dest).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        // A folder that only looks like a dead process's stage is the user's: it stays.
        let lookalike = dest.join(format!("{STAGE_PREFIX}999999999-1"));
        fs::create_dir(&lookalike).unwrap();
        fs::write(lookalike.join("data"), "mine").unwrap();
        let dfd = open_root(&dest).unwrap();
        let (s, sfd) = create_stage(dfd.as_raw_fd()).unwrap();
        assert!(s.starts_with(STAGE_PREFIX));
        // Swap the stage's name for a symlink elsewhere: writes still land in the real stage.
        let real = t.0.join("moved-stage");
        fs::rename(dest.join(&s), &real).unwrap();
        std::os::unix::fs::symlink(&elsewhere, dest.join(&s)).unwrap();
        fill(&sfd, &[("f", b"x")]);
        assert!(real.join("f").is_file(), "written through the descriptor");
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0, "nothing followed the swapped name");
        // Removal never deletes what the name points to now.
        assert!(remove_private_dir(dfd.as_raw_fd(), &s, &sfd).is_err());
        assert!(dest.join(&s).is_symlink() && elsewhere.is_dir());
        assert_eq!(fs::read_to_string(lookalike.join("data")).unwrap(), "mine");
    }

    #[test]
    fn read_only_directories_can_still_be_removed() {
        let t = Tmp::new("ro");
        let dest = t.0.join("dest");
        fs::create_dir(&dest).unwrap();
        let ctl = JobControl::new();
        let mut tree = SafeTree::open(&dest, SymlinkPolicy::Skip).unwrap();
        tree.mkdir("ro", Some(0o555), 0).unwrap();
        tree.write_file("ro/f", &mut &b"x"[..], Some(1), Some(0o444), 0, &ctl).unwrap();
        tree.finish(&ctl).unwrap();
        let dfd = open_root(&dest).unwrap();
        remove_tree_at(dfd.as_raw_fd(), "ro").unwrap();
        assert!(!dest.join("ro").exists());
    }
}
