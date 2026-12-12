//! File operations that keep working on SMB / CIFS shares, other drives and case-insensitive
//! file systems:
//!
//! * [`remove_tree`]: recursive delete that lists a folder completely (and closes the listing)
//!   before it deletes anything in it, retries `ENOTEMPTY` / `EBUSY` while the server still holds
//!   "delete pending" entries, and clears a read-only attribute (CIFS `ATTR_READONLY`, or a
//!   missing owner write bit) on the items it is deleting anyway. Never follows symlinks.
//! * [`rename_no_clobber`]: rename that never overwrites, and does a case-only rename
//!   (`photo.JPG` -> `photo.jpg`) through a temporary name, because on a case-insensitive share
//!   both names resolve to the same inode and the kernel turns `rename(2)` into a silent no-op.
//! * [`trash_bin_for`]: the FreeDesktop trash for a file: the home trash on the home file system,
//!   `$topdir/.Trash/$uid` or `$topdir/.Trash-$uid` on another local drive, and an `Unsupported`
//!   error (never a copy of the whole tree into the home trash) on network shares and on
//!   file systems without a usable trash.

use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------------------
// Fault injection (tests only): simulate CIFS / cross-device errno values on chosen names
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Unlink,
    Rmdir,
    Rename,
}

#[cfg(test)]
pub(crate) mod faults {
    use super::Op;
    use std::sync::Mutex;

    /// Fail (or run `before`) the next `times` calls of `op` on an entry called `name`.
    pub struct Fault {
        pub op: Op,
        pub name: String,
        pub errno: Option<i32>,
        pub times: u32,
        pub before: Option<Box<dyn FnMut() + Send>>,
    }

    static FAULTS: Mutex<Vec<Fault>> = Mutex::new(Vec::new());

    pub fn add(f: Fault) {
        FAULTS.lock().unwrap_or_else(|e| e.into_inner()).push(f);
    }

    pub fn clear(name: &str) {
        FAULTS.lock().unwrap_or_else(|e| e.into_inner()).retain(|f| f.name != name);
    }

    pub(super) fn hit(op: Op, name: &[u8]) -> Option<i32> {
        let mut before = None;
        let mut errno = None;
        {
            let mut all = FAULTS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(f) = all.iter_mut().find(|f| f.op == op && f.times > 0 && f.name.as_bytes() == name) {
                f.times -= 1;
                before = f.before.take();
                errno = f.errno;
            }
        }
        if let Some(mut b) = before {
            b();
        }
        errno
    }
}

#[cfg(test)]
fn fault(op: Op, name: &[u8]) -> Option<i32> {
    faults::hit(op, name)
}

#[cfg(not(test))]
#[inline(always)]
fn fault(_op: Op, _name: &[u8]) -> Option<i32> {
    None
}

fn last_name(p: &Path) -> &[u8] {
    p.file_name().map(OsStrExt::as_bytes).unwrap_or(b"")
}

// ---------------------------------------------------------------------------
// errno helpers
// ---------------------------------------------------------------------------

fn errno_is(e: &io::Error, codes: &[i32]) -> bool {
    e.raw_os_error().is_some_and(|c| codes.contains(&c))
}

/// `rename(2)` crossed a mount (or a btrfs subvolume): only a copy can move it.
pub fn is_cross_device(e: &io::Error) -> bool {
    errno_is(e, &[libc::EXDEV])
}

fn is_perm(e: &io::Error) -> bool {
    errno_is(e, &[libc::EACCES, libc::EPERM])
}

/// The server still has the entry open (SMB sharing violation) or still lists a deleted,
/// "delete pending" entry: it clears once the other handle closes.
fn is_transient(e: &io::Error) -> bool {
    errno_is(e, &[libc::EBUSY, libc::ETXTBSY, libc::ENOTEMPTY, libc::EEXIST])
}

fn cvt(rc: libc::c_int) -> io::Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn cpath(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path holds a NUL byte"))
}

fn fstatat_nofollow(dfd: RawFd, name: &CStr) -> io::Result<libc::stat> {
    // SAFETY: `st` is written by the kernel on success; `name` is a valid C string.
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        cvt(libc::fstatat(dfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW))?;
        Ok(st)
    }
}

fn is_dir_mode(mode: libc::mode_t) -> bool {
    mode & libc::S_IFMT == libc::S_IFDIR
}

fn unlinkat(dfd: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<()> {
    let op = if flags & libc::AT_REMOVEDIR != 0 { Op::Rmdir } else { Op::Unlink };
    if let Some(e) = fault(op, name.to_bytes()) {
        return Err(io::Error::from_raw_os_error(e));
    }
    // SAFETY: plain syscall on a valid fd / C string.
    cvt(unsafe { libc::unlinkat(dfd, name.as_ptr(), flags) })
}

fn open_dir_at(dfd: RawFd, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: plain syscall; the returned fd is owned below.
    let fd = unsafe {
        libc::openat(dfd, name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a fresh descriptor nobody else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Every name in the folder `dfd` (without `.` / `..`). Uses its own open file description
/// and closes it before returning, so no directory search stays open on the server while
/// the entries are deleted (deleting during an SMB enumeration can skip entries).
fn list_names(dfd: RawFd) -> io::Result<Vec<CString>> {
    let dot = c".";
    // SAFETY: plain syscall.
    let fd = unsafe { libc::openat(dfd, dot.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is ours; on success `fdopendir` takes it over and `closedir` closes it.
    let dir = unsafe { libc::fdopendir(fd) };
    if dir.is_null() {
        let e = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed, so `fd` is still ours to close.
        unsafe { libc::close(fd) };
        return Err(e);
    }
    let mut out = Vec::new();
    let res = loop {
        // SAFETY: errno is thread-local; reset it so end-of-folder and errors can be told apart.
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: `dir` is a valid DIR stream until `closedir` below.
        let ent = unsafe { libc::readdir(dir) };
        if ent.is_null() {
            let e = io::Error::last_os_error();
            break if e.raw_os_error().unwrap_or(0) == 0 { Ok(()) } else { Err(e) };
        }
        // SAFETY: `d_name` is a NUL-terminated name inside the entry readdir returned.
        let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
        let b = name.to_bytes();
        if b != b"." && b != b".." {
            out.push(name.to_owned());
        }
    };
    // SAFETY: `dir` came from `fdopendir` and is closed exactly once.
    unsafe { libc::closedir(dir) };
    res.map(|()| out)
}

/// Add owner permission `bits` to `name` in `dfd` (only items that are being deleted anyway).
/// On CIFS a mode change that keeps a write bit clears the DOS read-only attribute, so `force`
/// sends the chmod even when the bits already show as set.
fn add_owner_bits_at(dfd: RawFd, name: &CStr, bits: libc::mode_t, force: bool) -> bool {
    let Ok(st) = fstatat_nofollow(dfd, name) else {
        return false;
    };
    if st.st_mode & libc::S_IFMT == libc::S_IFLNK {
        return false;
    }
    let mode = st.st_mode & 0o7777;
    if !force && mode & bits == bits {
        return false;
    }
    // SAFETY: plain syscall; symlinks were excluded above.
    unsafe { libc::fchmodat(dfd, name.as_ptr(), mode | bits, 0) == 0 }
}

// ---------------------------------------------------------------------------
// Recursive delete
// ---------------------------------------------------------------------------

/// Passes over a folder that still is not empty (delete pending / skipped entries), and the
/// pause before each retry.
const RMDIR_BACKOFF_MS: [u64; 7] = [10, 25, 50, 100, 200, 400, 800];
/// Retries of a file the server reports as in use.
const BUSY_BACKOFF_MS: [u64; 4] = [20, 60, 150, 300];

struct RemoveCtx<'a> {
    cancel: Option<&'a AtomicBool>,
    /// Called with the size of every removed non-folder entry.
    on_file: &'a mut dyn FnMut(u64),
}

impl RemoveCtx<'_> {
    fn check(&self, at: &Path) -> Result<(), RmErr> {
        if self.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            Err(RmErr::new(io::Error::new(io::ErrorKind::Interrupted, "cancelled"), at))
        } else {
            Ok(())
        }
    }
}

/// An error and the entry (relative to the deleted item) where it happened.
struct RmErr {
    e: io::Error,
    at: PathBuf,
}

impl RmErr {
    fn new(e: io::Error, at: &Path) -> Self {
        Self { e, at: at.to_path_buf() }
    }
    fn cancelled(&self) -> bool {
        self.e.kind() == io::ErrorKind::Interrupted
    }
}

/// Delete `path` and everything below it. Symlinks are removed, never followed.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    remove_tree_with(path, None, &mut |_| {})
}

/// [`remove_tree`] with a cancel flag (`Interrupted` once set) and a callback per removed
/// non-folder entry with its size (progress). An error inside the folder names the entry that
/// failed.
pub fn remove_tree_with(path: &Path, cancel: Option<&AtomicBool>, on_file: &mut dyn FnMut(u64)) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "refusing to delete a path without a final name"))?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let pfd = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(parent)?;
    let cname = CString::new(name.as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in name"))?;
    let mut ctx = RemoveCtx { cancel, on_file };
    match remove_at(pfd.as_raw_fd(), &cname, Path::new(name), &mut ctx, true) {
        Ok(()) => Ok(()),
        Err(r) if r.at.as_os_str() == name || r.cancelled() => Err(r.e),
        Err(r) => {
            let kind = r.e.kind();
            Err(io::Error::new(kind, format!("{}: {}", r.at.display(), r.e)))
        }
    }
}

fn remove_at(parent: RawFd, name: &CStr, rel: &Path, ctx: &mut RemoveCtx<'_>, top: bool) -> Result<(), RmErr> {
    ctx.check(rel)?;
    let st = match fstatat_nofollow(parent, name) {
        Ok(s) => s,
        Err(e) if !top && errno_is(&e, &[libc::ENOENT]) => return Ok(()),
        Err(e) => return Err(RmErr::new(e, rel)),
    };
    if !is_dir_mode(st.st_mode) {
        return unlink_file_at(parent, name, rel, ctx, st.st_size.max(0) as u64);
    }
    let mut opened_up = false;
    let mut pass = 0usize;
    loop {
        ctx.check(rel)?;
        // 1. Empty the folder: list it completely (and close the listing) first, then delete.
        match open_dir_at(parent, name).and_then(|d| list_names(d.as_raw_fd()).map(|n| (d, n))) {
            Ok((dfd, names)) => {
                for n in &names {
                    let child_rel = rel.join(OsStr::from_bytes(n.to_bytes()));
                    match remove_at(dfd.as_raw_fd(), n, &child_rel, ctx, false) {
                        Ok(()) => {}
                        Err(r) if r.cancelled() => return Err(r),
                        Err(r) if is_perm(&r.e) && !opened_up => {
                            // A folder without the owner write bit (or a read-only CIFS folder):
                            // open it up, it is being deleted anyway, and try the entry again.
                            opened_up = true;
                            add_owner_bits_at(parent, name, libc::S_IRWXU, true);
                            remove_at(dfd.as_raw_fd(), n, &child_rel, ctx, false)?;
                        }
                        // The child already did its own retries: report it (a busy file
                        // explains a folder that stays non-empty better than ENOTEMPTY).
                        Err(r) => return Err(r),
                    }
                }
            }
            Err(e) if errno_is(&e, &[libc::ENOENT]) => return Ok(()),
            Err(e) if errno_is(&e, &[libc::ENOTDIR, libc::ELOOP]) => return unlink_file_at(parent, name, rel, ctx, 0),
            Err(e) if is_perm(&e) && !opened_up => {
                opened_up = true;
                add_owner_bits_at(parent, name, libc::S_IRWXU, true);
                continue;
            }
            Err(e) => return Err(RmErr::new(e, rel)),
        }
        // 2. Remove the folder. Every listed entry is gone, so a "not empty" answer means the
        // server still shows deleted (delete pending) or not yet listed entries: list again.
        match unlinkat(parent, name, libc::AT_REMOVEDIR) {
            Ok(()) => return Ok(()),
            Err(e) if errno_is(&e, &[libc::ENOENT]) => return Ok(()),
            Err(e) if is_perm(&e) && !opened_up => {
                // CIFS: a folder with the DOS read-only attribute cannot be deleted.
                opened_up = true;
                add_owner_bits_at(parent, name, libc::S_IRWXU, true);
            }
            Err(e) if is_transient(&e) && pass < RMDIR_BACKOFF_MS.len() => {
                std::thread::sleep(Duration::from_millis(RMDIR_BACKOFF_MS[pass]));
                pass += 1;
            }
            Err(e) => return Err(RmErr::new(e, rel)),
        }
    }
}

fn unlink_file_at(parent: RawFd, name: &CStr, rel: &Path, ctx: &mut RemoveCtx<'_>, size: u64) -> Result<(), RmErr> {
    let mut busy = 0usize;
    let mut opened_up = false;
    loop {
        match unlinkat(parent, name, 0) {
            Ok(()) => {
                (ctx.on_file)(size);
                return Ok(());
            }
            Err(e) if errno_is(&e, &[libc::ENOENT]) => return Ok(()),
            // Became a folder in the meantime.
            Err(e) if errno_is(&e, &[libc::EISDIR]) => return remove_at(parent, name, rel, ctx, false),
            // CIFS read-only attribute on the file itself (the bits show as r-x then).
            Err(e) if is_perm(&e) && !opened_up => {
                opened_up = true;
                if !add_owner_bits_at(parent, name, libc::S_IWUSR, false) {
                    return Err(RmErr::new(e, rel));
                }
            }
            Err(e) if errno_is(&e, &[libc::EBUSY, libc::ETXTBSY]) && busy < BUSY_BACKOFF_MS.len() => {
                ctx.check(rel)?;
                std::thread::sleep(Duration::from_millis(BUSY_BACKOFF_MS[busy]));
                busy += 1;
            }
            Err(e) => return Err(RmErr::new(e, rel)),
        }
    }
}

// ---------------------------------------------------------------------------
// Rename
// ---------------------------------------------------------------------------

/// `rename(2)` (with the test fault hook).
pub fn rename(src: &Path, dst: &Path) -> io::Result<()> {
    if let Some(e) = fault(Op::Rename, last_name(src)) {
        return Err(io::Error::from_raw_os_error(e));
    }
    fs::rename(src, dst)
}

pub fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

fn dir_has_exact_name(dir: &Path, name: &OsStr) -> bool {
    fs::read_dir(dir).is_ok_and(|rd| rd.flatten().any(|e| e.file_name() == name))
}

/// `dst` only "exists" because the file system ignores case: same folder, names equal
/// ignoring case, and either the same inode or no entry spelled exactly like `dst`.
pub fn is_case_alias(src: &Path, dst: &Path) -> bool {
    let (Some(sp), Some(dp)) = (src.parent(), dst.parent()) else {
        return false;
    };
    let (Some(sn), Some(dn)) = (src.file_name(), dst.file_name()) else {
        return false;
    };
    if sp != dp || sn == dn {
        return false;
    }
    let (Some(s), Some(d)) = (sn.to_str(), dn.to_str()) else {
        return false;
    };
    if s.to_lowercase() != d.to_lowercase() || fs::symlink_metadata(dst).is_err() {
        return false;
    }
    same_file(src, dst) || !dir_has_exact_name(dp, dn)
}

fn rename_noreplace(src: &Path, dst: &Path) -> io::Result<()> {
    if let Some(e) = fault(Op::Rename, last_name(src)) {
        return Err(io::Error::from_raw_os_error(e));
    }
    let (s, d) = (cpath(src)?, cpath(dst)?);
    // SAFETY: plain syscall on valid C strings.
    let rc = unsafe {
        libc::renameat2(libc::AT_FDCWD, s.as_ptr(), libc::AT_FDCWD, d.as_ptr(), libc::RENAME_NOREPLACE)
    };
    if rc == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if errno_is(&e, &[libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP]) {
        // File system without RENAME_NOREPLACE (some FUSE / NTFS drivers): checked just before.
        if fs::symlink_metadata(dst).is_ok() {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        return fs::rename(src, dst);
    }
    Err(e)
}

fn temp_sibling(p: &Path) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dir = p.parent().unwrap_or(Path::new("."));
    dir.join(format!(".nfua-rename-{}-{nanos}", std::process::id()))
}

/// Rename that never replaces an existing item. A case-only rename goes through a temporary
/// name: on a case-insensitive SMB share (or vfat / exfat / ntfs3 / casefolded ext4) both
/// names are the same inode and `rename(2)` would "succeed" without changing anything.
pub fn rename_no_clobber(src: &Path, dst: &Path) -> io::Result<()> {
    if src == dst {
        return Ok(());
    }
    if fs::symlink_metadata(dst).is_ok() {
        if is_case_alias(src, dst) {
            return rename_case_only(src, dst);
        }
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("'{}' already exists", dst.display())));
    }
    rename_noreplace(src, dst)
}

fn rename_case_only(src: &Path, dst: &Path) -> io::Result<()> {
    let tmp = temp_sibling(src);
    rename_noreplace(src, &tmp)?;
    if let Err(e) = rename(&tmp, dst) {
        let _ = fs::rename(&tmp, src);
        return Err(e);
    }
    if fs::symlink_metadata(&tmp).is_ok() {
        // A stale cached alias made the kernel skip the second step: put the item back.
        let _ = fs::rename(&tmp, src);
        return Err(io::Error::other("the file system did not apply the case-only rename"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Mount table and per-volume trash (FreeDesktop Trash spec 1.0)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    pub mount_point: PathBuf,
    pub fstype: String,
}

pub fn unescape_mount_field(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            let v = (b[i + 1] - b'0') as u32 * 64 + (b[i + 2] - b'0') as u32 * 8 + (b[i + 3] - b'0') as u32;
            out.push(v as u8);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Mount table, one entry per mount point; a later (over-)mount on the same point wins, as the
/// kernel resolves it (an autofs trigger with the real CIFS mount on top reads as CIFS).
pub fn parse_mounts(text: &str) -> Vec<MountEntry> {
    let mut out: Vec<MountEntry> = Vec::new();
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let (Some(_src), Some(mp), Some(fstype)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        let mount_point = PathBuf::from(unescape_mount_field(mp));
        out.retain(|m| m.mount_point != mount_point);
        out.push(MountEntry { mount_point, fstype: fstype.to_string() });
    }
    out
}

pub fn read_mounts() -> Vec<MountEntry> {
    fs::read_to_string("/proc/self/mounts").map(|t| parse_mounts(&t)).unwrap_or_default()
}

/// File systems whose data lives on another computer (or behind a trigger that mounts one).
pub fn is_network_fstype(t: &str) -> bool {
    matches!(
        t,
        "cifs" | "smb3" | "smbfs" | "nfs" | "nfs4" | "9p" | "ceph" | "glusterfs" | "afs" | "autofs"
            | "davfs" | "fuse.sshfs" | "fuse.gvfsd-fuse" | "fuse.rclone" | "fuse.davfs2" | "fuse.smbnetfs"
            | "fuse.curlftpfs" | "fuse.s3fs"
    )
}

/// Local disk file systems that can hold a `$topdir` trash.
pub fn is_local_trash_fstype(t: &str) -> bool {
    matches!(
        t,
        "ext2" | "ext3" | "ext4" | "xfs" | "btrfs" | "f2fs" | "bcachefs" | "jfs" | "reiserfs" | "nilfs2" | "zfs"
            | "vfat" | "msdos" | "exfat" | "ntfs" | "ntfs3" | "fuseblk" | "hfsplus"
    )
}

/// The mount `path` lives on (longest mount point that is a prefix of it).
pub fn mount_of<'a>(path: &Path, mounts: &'a [MountEntry]) -> Option<&'a MountEntry> {
    mounts
        .iter()
        .filter(|m| path.starts_with(&m.mount_point))
        .max_by_key(|m| m.mount_point.as_os_str().len())
}

/// A trash folder (holds `files/` and `info/`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashBin {
    pub root: PathBuf,
    /// `Some($topdir)` for a per-volume trash (its `Path=` keys are relative to it).
    pub topdir: Option<PathBuf>,
}

impl TrashBin {
    pub fn files(&self) -> PathBuf {
        self.root.join("files")
    }
    pub fn info(&self) -> PathBuf {
        self.root.join("info")
    }

    /// The `Path=` value for `orig` (an absolute path whose parent is already resolved).
    pub fn info_path_value(&self, orig: &Path) -> PathBuf {
        match &self.topdir {
            Some(t) => orig.strip_prefix(t).map(Path::to_path_buf).unwrap_or_else(|_| orig.to_path_buf()),
            None => orig.to_path_buf(),
        }
    }

    /// The original location for a decoded `Path=` value.
    pub fn resolve_orig(&self, value: &Path) -> PathBuf {
        if value.is_absolute() {
            return value.to_path_buf();
        }
        match &self.topdir {
            Some(t) => t.join(value),
            // Home trash: relative to the folder holding it ($XDG_DATA_HOME).
            None => self.root.parent().unwrap_or(Path::new("/")).join(value),
        }
    }
}

pub fn unsupported(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, msg.to_string())
}

const NO_TRASH: &str = "this drive has no Recycle Bin";
const NET_TRASH: &str = "items on a network share cannot go to the Recycle Bin";

fn uid() -> u32 {
    // SAFETY: getuid never fails.
    unsafe { libc::getuid() }
}

fn mkdir_private(p: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

/// A trash folder we may use: a real folder (not a symlink), owned by us.
fn own_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_dir() && m.uid() == uid())
}

fn access_ok(p: &Path, mode: libc::c_int) -> bool {
    cpath(p).is_ok_and(|c| {
        // SAFETY: plain syscall on a valid C string.
        unsafe { libc::access(c.as_ptr(), mode) == 0 }
    })
}

/// `$topdir/.Trash/$uid` when the admin made `$topdir/.Trash` (sticky, not a symlink),
/// else `$topdir/.Trash-$uid`. `create` makes the folders; without it, `Ok` means "would work".
fn topdir_bin(topdir: &Path, create: bool) -> io::Result<TrashBin> {
    let shared = topdir.join(".Trash");
    if let Ok(m) = fs::symlink_metadata(&shared) {
        if m.file_type().is_dir() && m.mode() & libc::S_ISVTX != 0 {
            let root = shared.join(uid().to_string());
            if own_dir(&root) || (create && mkdir_private(&root).is_ok() && own_dir(&root)) {
                return Ok(TrashBin { root, topdir: Some(topdir.to_path_buf()) });
            }
            if !create && !root.exists() && access_ok(&shared, libc::W_OK | libc::X_OK) {
                return Ok(TrashBin { root, topdir: Some(topdir.to_path_buf()) });
            }
        }
    }
    let root = topdir.join(format!(".Trash-{}", uid()));
    if fs::symlink_metadata(&root).is_ok() {
        return if own_dir(&root) {
            Ok(TrashBin { root, topdir: Some(topdir.to_path_buf()) })
        } else {
            Err(unsupported(NO_TRASH))
        };
    }
    if create {
        mkdir_private(&root).map_err(|_| unsupported(NO_TRASH))?;
        if !own_dir(&root) {
            return Err(unsupported(NO_TRASH));
        }
    } else if !access_ok(topdir, libc::W_OK | libc::X_OK) {
        return Err(unsupported(NO_TRASH));
    }
    Ok(TrashBin { root, topdir: Some(topdir.to_path_buf()) })
}

/// The device of `p`, or of its closest existing parent.
fn dev_of_existing(p: &Path) -> Option<u64> {
    let mut cur = Some(p);
    while let Some(c) = cur {
        if let Ok(m) = fs::metadata(c) {
            return Some(m.dev());
        }
        cur = c.parent();
    }
    None
}

/// The absolute path of `src` with its parent resolved (`src` itself is never followed).
pub fn resolved_location(src: &Path) -> io::Result<PathBuf> {
    let name = src.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let parent = match src.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    Ok(fs::canonicalize(parent)?.join(name))
}

/// Which trash `src` goes to. `home_root` is the home trash (`$XDG_DATA_HOME/Trash`).
/// Network shares and drives without a usable trash give `ErrorKind::Unsupported`.
pub fn trash_bin_for(src: &Path, home_root: &Path, mounts: &[MountEntry], create: bool) -> io::Result<TrashBin> {
    let loc = resolved_location(src)?;
    let src_dev = fs::symlink_metadata(src)?.dev();
    if let Some(m) = mount_of(&loc, mounts) {
        if is_network_fstype(&m.fstype) {
            return Err(unsupported(NET_TRASH));
        }
    }
    if loc.to_string_lossy().contains("/gvfs/") {
        return Err(unsupported(NET_TRASH));
    }
    if create {
        fs::create_dir_all(home_root)?;
    }
    if dev_of_existing(home_root) == Some(src_dev) {
        let bin = TrashBin { root: home_root.to_path_buf(), topdir: None };
        if create {
            mkdir_private(&bin.files())?;
            mkdir_private(&bin.info())?;
        }
        return Ok(bin);
    }
    let m = mount_of(&loc, mounts).ok_or_else(|| unsupported(NO_TRASH))?;
    if !is_local_trash_fstype(&m.fstype) || fs::metadata(&m.mount_point).map(|x| x.dev()).ok() != Some(src_dev) {
        // tmpfs, overlay, a btrfs subvolume that is not its own mount, ...
        return Err(unsupported(NO_TRASH));
    }
    if loc == m.mount_point || loc.starts_with(m.mount_point.join(format!(".Trash-{}", uid()))) {
        return Err(unsupported(NO_TRASH));
    }
    let bin = topdir_bin(&m.mount_point, create)?;
    if create {
        mkdir_private(&bin.files()).map_err(|_| unsupported(NO_TRASH))?;
        mkdir_private(&bin.info()).map_err(|_| unsupported(NO_TRASH))?;
    }
    Ok(bin)
}

/// Existing per-volume trash folders on mounted local drives (never wakes an automount: only
/// local disk file systems are looked at).
pub fn topdir_bins(home_root: &Path, mounts: &[MountEntry]) -> Vec<TrashBin> {
    let home_dev = dev_of_existing(home_root);
    let mut out: Vec<TrashBin> = Vec::new();
    for m in mounts.iter().filter(|m| is_local_trash_fstype(&m.fstype)) {
        if fs::metadata(&m.mount_point).map(|x| x.dev()).ok() == home_dev {
            continue;
        }
        let shared = m.mount_point.join(".Trash");
        let cands = [shared.join(uid().to_string()), m.mount_point.join(format!(".Trash-{}", uid()))];
        for root in cands {
            if own_dir(&root) && root.join("files").is_dir() && !out.iter().any(|b| b.root == root) {
                out.push(TrashBin { root, topdir: Some(m.mount_point.clone()) });
            }
        }
    }
    out
}

pub fn percent_encode(s: &[u8]) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn local_stamp() -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as libc::time_t;
    // SAFETY: `tm` is filled by localtime_r.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&now, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Move `src` into `bin`: claims a unique `.trashinfo` name atomically (`O_EXCL`), then one
/// `rename(2)`. Never copies: a rename that cannot happen undoes the claim and fails.
pub fn trash_into(src: &Path, bin: &TrashBin) -> io::Result<(PathBuf, PathBuf)> {
    let loc = resolved_location(src)?;
    let base = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "item".into());
    let value = bin.info_path_value(&loc);
    let body = format!(
        "[Trash Info]\nPath={}\nDeletionDate={}\n",
        percent_encode(value.as_os_str().as_bytes()),
        local_stamp()
    );
    let (files, info) = (bin.files(), bin.info());
    for n in 0u32..10_000 {
        let name = if n == 0 { base.clone() } else { format!("{base}.{n}") };
        let dest = files.join(&name);
        if fs::symlink_metadata(&dest).is_ok() {
            continue;
        }
        let info_path = info.join(format!("{name}.trashinfo"));
        let mut f = match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&info_path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        if let Err(e) = io::Write::write_all(&mut f, body.as_bytes()) {
            let _ = fs::remove_file(&info_path);
            return Err(e);
        }
        drop(f);
        return match rename(src, &dest) {
            Ok(()) => Ok((dest, info_path)),
            Err(e) => {
                let _ = fs::remove_file(&info_path);
                if is_cross_device(&e) {
                    Err(unsupported(NO_TRASH))
                } else {
                    Err(e)
                }
            }
        };
    }
    Err(io::Error::other("no free name in the Recycle Bin"))
}

#[cfg(test)]
mod tests {
    use super::faults::{self, Fault};
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(base: &str, tag: &str) -> Self {
            let p = PathBuf::from(base).join(format!("nfua-fsrobust-{tag}-{}", std::process::id()));
            let _ = remove_tree(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = remove_tree(&self.0);
        }
    }

    fn tree(root: &Path) {
        for d in ["a/b/c", "a/e", "f"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        for (i, f) in ["a/1.txt", "a/b/2.txt", "a/b/c/3.txt", "a/e/4.txt", "f/5.txt", "6.txt"].iter().enumerate() {
            fs::write(root.join(f), vec![b'x'; i * 10]).unwrap();
        }
    }

    #[test]
    fn remove_tree_counts_files_and_never_follows_symlinks() {
        let t = TempDir::new("/tmp", "symlink");
        let keep = t.0.join("keep");
        fs::create_dir_all(&keep).unwrap();
        fs::write(keep.join("precious.txt"), b"x").unwrap();
        let victim = t.0.join("victim");
        tree(&victim);
        std::os::unix::fs::symlink(&keep, victim.join("a/link_to_keep")).unwrap();
        std::os::unix::fs::symlink("/nonexistent/dangling", victim.join("dangling")).unwrap();
        let mut n = 0;
        let mut bytes = 0;
        remove_tree_with(&victim, None, &mut |b| {
            n += 1;
            bytes += b;
        })
        .unwrap();
        // Files 0+10+..+50 bytes; a symlink's size is the length of its target.
        let link_sizes = keep.as_os_str().len() as u64 + "/nonexistent/dangling".len() as u64;
        assert_eq!(bytes, 150 + link_sizes);
        assert!(fs::symlink_metadata(&victim).is_err());
        assert_eq!(n, 8, "6 files + 2 symlinks");
        assert!(keep.join("precious.txt").is_file(), "symlink target must survive");
        // A plain file and a symlink as the item itself.
        let f = t.0.join("lone.txt");
        fs::write(&f, b"1").unwrap();
        remove_tree(&f).unwrap();
        assert!(!f.exists());
        let l = t.0.join("lone_link");
        std::os::unix::fs::symlink(&keep, &l).unwrap();
        remove_tree(&l).unwrap();
        assert!(fs::symlink_metadata(&l).is_err() && keep.is_dir());
        // Missing item: NotFound, and "/" style paths are refused.
        assert_eq!(remove_tree(&t.0.join("missing")).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(remove_tree(Path::new("/")).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn remove_tree_opens_up_read_only_folders() {
        if unsafe { libc::geteuid() } == 0 {
            return; // root ignores the bits; nothing to prove
        }
        let t = TempDir::new("/tmp", "readonly");
        let victim = t.0.join("ro");
        tree(&victim);
        // Folders without owner write (and one without read/exec) - like CIFS read-only folders.
        fs::set_permissions(victim.join("a/b"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(victim.join("a/e"), fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(victim.join("6.txt"), fs::Permissions::from_mode(0o444)).unwrap();
        remove_tree(&victim).unwrap();
        assert!(fs::symlink_metadata(&victim).is_err());
    }

    #[test]
    fn remove_tree_retries_delete_pending_and_skipped_entries() {
        // CIFS: the first rmdir sees an entry the first listing did not return (skipped during
        // an SMB enumeration / still "delete pending"); the next pass must pick it up.
        let t = TempDir::new("/tmp", "pending");
        let victim = t.0.join("pend_victim");
        fs::create_dir_all(victim.join("pend_sub/deeper")).unwrap();
        fs::write(victim.join("pend_sub/deeper/x.bin"), b"x").unwrap();
        let late = victim.join("pend_sub/late.bin");
        let late2 = late.clone();
        faults::add(Fault {
            op: Op::Rmdir,
            name: "pend_sub".into(),
            errno: None,
            times: 1,
            before: Some(Box::new(move || {
                let _ = fs::write(&late2, b"late");
            })),
        });
        remove_tree(&victim).unwrap();
        faults::clear("pend_sub");
        assert!(fs::symlink_metadata(&victim).is_err());

        // ENOTEMPTY from the server a few times (delete pending) and a file busy twice, then
        // both clear.
        let victim = t.0.join("pend_busy_srv");
        fs::create_dir_all(victim.join("d")).unwrap();
        fs::write(victim.join("d/pend_busy_file.txt"), b"x").unwrap();
        faults::add(Fault { op: Op::Rmdir, name: "pend_busy_srv".into(), errno: Some(libc::ENOTEMPTY), times: 3, before: None });
        faults::add(Fault { op: Op::Unlink, name: "pend_busy_file.txt".into(), errno: Some(libc::EBUSY), times: 2, before: None });
        remove_tree(&victim).unwrap();
        faults::clear("pend_busy_srv");
        faults::clear("pend_busy_file.txt");
        assert!(fs::symlink_metadata(&victim).is_err());
    }

    #[test]
    fn remove_tree_reports_a_file_that_stays_busy() {
        let t = TempDir::new("/tmp", "staybusy");
        let victim = t.0.join("stay");
        fs::create_dir_all(victim.join("sub")).unwrap();
        fs::write(victim.join("sub/locked_movie.mkv"), b"x").unwrap();
        fs::write(victim.join("free.txt"), b"x").unwrap();
        faults::add(Fault {
            op: Op::Unlink,
            name: "locked_movie.mkv".into(),
            errno: Some(libc::EBUSY),
            times: u32::MAX,
            before: None,
        });
        let err = remove_tree(&victim).unwrap_err();
        faults::clear("locked_movie.mkv");
        let msg = err.to_string();
        assert!(msg.contains("busy"), "{msg}");
        assert!(msg.contains("sub/locked_movie.mkv"), "error names the entry: {msg}");
        // Everything else is gone, the busy file stays for the Busy Unlocker retry.
        assert!(!victim.join("free.txt").exists());
        assert!(victim.join("sub/locked_movie.mkv").exists());
    }

    #[test]
    fn remove_tree_stops_when_cancelled() {
        let t = TempDir::new("/tmp", "cancel");
        let victim = t.0.join("c");
        tree(&victim);
        let cancel = AtomicBool::new(false);
        let mut n = 0;
        let err = remove_tree_with(&victim, Some(&cancel), &mut |_| {
            n += 1;
            if n == 2 {
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(victim.exists());
    }

    #[test]
    fn rename_no_clobber_refuses_existing_and_handles_case_alias() {
        let t = TempDir::new("/tmp", "rename");
        let a = t.0.join("Photo.JPG");
        let b = t.0.join("other.txt");
        fs::write(&a, b"a").unwrap();
        fs::write(&b, b"b").unwrap();
        let err = rename_no_clobber(&a, &b).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&b).unwrap(), b"b");
        // Dangling symlink at the destination is not overwritten either.
        let dl = t.0.join("dl");
        std::os::unix::fs::symlink("/nonexistent", &dl).unwrap();
        assert!(rename_no_clobber(&a, &dl).is_err());

        // A case-insensitive share: "photo.jpg" resolves to the same inode as "Photo.JPG" (a
        // hard link stands in for the server's case-insensitive lookup) and stops resolving
        // once "Photo.JPG" is gone (the hook drops the link right before the first rename).
        let alias = t.0.join("photo.jpg");
        fs::hard_link(&a, &alias).unwrap();
        assert!(is_case_alias(&a, &alias));
        assert!(!is_case_alias(&a, &b));
        let alias2 = alias.clone();
        faults::add(Fault {
            op: Op::Rename,
            name: "Photo.JPG".into(),
            errno: None,
            times: 1,
            before: Some(Box::new(move || {
                let _ = fs::remove_file(&alias2);
            })),
        });
        rename_no_clobber(&a, &alias).unwrap();
        faults::clear("Photo.JPG");
        assert!(!a.exists());
        assert_eq!(fs::read(&alias).unwrap(), b"a");
        let names = |d: &Path| -> Vec<String> {
            fs::read_dir(d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()
        };
        assert!(names(&t.0).contains(&"photo.jpg".to_string()));
        assert!(!names(&t.0).iter().any(|n| n.starts_with(".nfua-rename-")));

        // A stale alias that keeps resolving makes the kernel skip the second rename (POSIX:
        // rename between two links of one inode does nothing): detected and rolled back.
        let up = t.0.join("CLIP.MKV");
        let low = t.0.join("clip.mkv");
        fs::write(&up, b"v").unwrap();
        fs::hard_link(&up, &low).unwrap();
        let err = rename_no_clobber(&up, &low).unwrap_err();
        assert!(err.to_string().contains("case-only"), "{err}");
        assert_eq!(fs::read(&up).unwrap(), b"v", "original name restored");
        assert!(!names(&t.0).iter().any(|n| n.starts_with(".nfua-rename-")));
        fs::remove_file(&low).unwrap();

        // Plain rename.
        let c = t.0.join("c.txt");
        rename_no_clobber(&up, &c).unwrap();
        assert!(c.is_file() && !up.exists());
    }

    #[test]
    fn mounts_parse_overmounts_and_escapes() {
        let text = "systemd-1 /mnt/desktop/16TB\\040Share autofs rw 0 0\n\
                    /dev/nvme0n1p2 / ext4 rw 0 0\n\
                    //srv/16TB\\040Share /mnt/desktop/16TB\\040Share cifs rw 0 0\n\
                    /dev/sda1 /run/media/u/Torrent ext4 rw 0 0\n";
        let m = parse_mounts(text);
        assert_eq!(m.len(), 3);
        let share = mount_of(Path::new("/mnt/desktop/16TB Share/x/y.mkv"), &m).unwrap();
        assert_eq!(share.fstype, "cifs");
        assert_eq!(mount_of(Path::new("/run/media/u/Torrent/a"), &m).unwrap().fstype, "ext4");
        assert_eq!(mount_of(Path::new("/home/u"), &m).unwrap().mount_point, PathBuf::from("/"));
        assert!(is_network_fstype("cifs") && is_network_fstype("autofs") && !is_network_fstype("ext4"));
        assert!(is_local_trash_fstype("ntfs3") && !is_local_trash_fstype("tmpfs"));
    }

    #[test]
    fn trash_refuses_network_shares_without_copying() {
        let home = TempDir::new("/tmp", "nethome");
        let share = TempDir::new("/dev/shm", "netshare");
        let f = share.0.join("movie.mkv");
        fs::write(&f, b"data").unwrap();
        let mounts = vec![MountEntry { mount_point: share.0.clone(), fstype: "cifs".into() }];
        let err = trash_bin_for(&f, &home.0.join("Trash"), &mounts, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(f.is_file(), "source untouched");
        assert!(!home.0.join("Trash/files").exists(), "nothing copied into the home trash");
    }

    #[test]
    fn trash_home_same_device_and_topdir_on_other_drive() {
        let home = TempDir::new("/tmp", "home");
        let home_trash = home.0.join("Trash");
        // Same device as the home trash: home trash, absolute Path=.
        let f = home.0.join("doc one.txt");
        fs::write(&f, b"1").unwrap();
        let bin = trash_bin_for(&f, &home_trash, &[], true).unwrap();
        assert_eq!(bin, TrashBin { root: home_trash.clone(), topdir: None });
        let (dest, info) = trash_into(&f, &bin).unwrap();
        assert!(dest.is_file() && !f.exists());
        let txt = fs::read_to_string(&info).unwrap();
        assert!(txt.contains(&format!("Path={}", percent_encode(f.as_os_str().as_bytes()))), "{txt}");
        assert!(txt.contains("%20"));
        // Same name again gets "name.1" and its own info file.
        fs::write(&f, b"2").unwrap();
        let (dest2, info2) = trash_into(&f, &bin).unwrap();
        assert_ne!(dest, dest2);
        assert!(info2.to_string_lossy().ends_with("doc one.txt.1.trashinfo"));

        // Another device (/dev/shm is its own tmpfs): with a local disk type in the mount table
        // the per-volume trash is used, with a Path= relative to $topdir, and rename is instant.
        let vol = TempDir::new("/dev/shm", "vol");
        fs::create_dir_all(vol.0.join("Movies")).unwrap();
        let big = vol.0.join("Movies/big folder");
        tree(&big);
        let mounts = vec![MountEntry { mount_point: vol.0.clone(), fstype: "ext4".into() }];
        assert!(trash_bin_for(&big, &home_trash, &mounts, false).is_ok(), "would work without creating");
        assert!(!vol.0.join(format!(".Trash-{}", uid())).exists(), "probe creates nothing");
        let vbin = trash_bin_for(&big, &home_trash, &mounts, true).unwrap();
        assert_eq!(vbin.root, vol.0.join(format!(".Trash-{}", uid())));
        let (vdest, vinfo) = trash_into(&big, &vbin).unwrap();
        assert!(vdest.join("a/b/c/3.txt").is_file());
        let vtxt = fs::read_to_string(&vinfo).unwrap();
        assert!(vtxt.contains("Path=Movies/big%20folder\n"), "{vtxt}");
        assert_eq!(vbin.resolve_orig(Path::new("Movies/big folder")), big);
        assert_eq!(topdir_bins(&home_trash, &mounts), vec![vbin.clone()]);
        assert_eq!(fs::metadata(&vbin.root).unwrap().permissions().mode() & 0o777, 0o700);

        // Another device without a usable trash (tmpfs, or not in the mount table): Unsupported,
        // never a copy into the home trash.
        let g = vol.0.join("loose.txt");
        fs::write(&g, b"x").unwrap();
        let tmpfs = vec![MountEntry { mount_point: vol.0.clone(), fstype: "tmpfs".into() }];
        assert_eq!(trash_bin_for(&g, &home_trash, &tmpfs, true).unwrap_err().kind(), io::ErrorKind::Unsupported);
        assert_eq!(trash_bin_for(&g, &home_trash, &[], true).unwrap_err().kind(), io::ErrorKind::Unsupported);
        assert!(g.is_file());
    }

    #[test]
    fn trash_into_undoes_its_claim_when_rename_crosses_devices() {
        let home = TempDir::new("/tmp", "exdev");
        let bin = TrashBin { root: home.0.join("Trash"), topdir: None };
        fs::create_dir_all(bin.files()).unwrap();
        fs::create_dir_all(bin.info()).unwrap();
        let f = home.0.join("exdev_victim.bin");
        fs::write(&f, b"x").unwrap();
        faults::add(Fault { op: Op::Rename, name: "exdev_victim.bin".into(), errno: Some(libc::EXDEV), times: 1, before: None });
        let err = trash_into(&f, &bin).unwrap_err();
        faults::clear("exdev_victim.bin");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
        assert!(f.is_file());
        assert_eq!(fs::read_dir(bin.info()).unwrap().count(), 0, "no orphan .trashinfo");
        assert_eq!(fs::read_dir(bin.files()).unwrap().count(), 0);
    }

    #[test]
    fn info_path_values_follow_the_spec() {
        let home = TrashBin { root: PathBuf::from("/h/.local/share/Trash"), topdir: None };
        assert_eq!(home.info_path_value(Path::new("/x/y")), PathBuf::from("/x/y"));
        assert_eq!(home.resolve_orig(Path::new("docs/a")), PathBuf::from("/h/.local/share/docs/a"));
        let vol = TrashBin { root: PathBuf::from("/media/d/.Trash-1000"), topdir: Some(PathBuf::from("/media/d")) };
        assert_eq!(vol.info_path_value(Path::new("/media/d/m/a")), PathBuf::from("m/a"));
        assert_eq!(vol.resolve_orig(Path::new("m/a")), PathBuf::from("/media/d/m/a"));
        assert_eq!(vol.resolve_orig(Path::new("/abs")), PathBuf::from("/abs"));
        assert_eq!(unescape_mount_field("a\\040b\\011c"), "a b\tc");
    }
}
