//! File work relative to open folders. Every step opens one name with `O_NOFOLLOW`, so a folder that
//! is swapped for a link while root works in it stops the work instead of redirecting it.

use std::ffi::{CString, OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

const DIR_FLAGS: libc::c_int = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
/// Each level holds one open file; deeper trees are refused, not half done.
const MAX_DEPTH: usize = 400;

/// Kernel `open_how` struct for `openat2(2)`.
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

const RESOLVE_NO_XDEV: u64 = 0x01;
const RESOLVE_NO_SYMLINKS: u64 = 0x04;

const STATX_MNT_ID: u32 = 0x0000_1000;
const STATX_MNT_ID_UNIQUE: u32 = 0x0000_4000;

/// Mount identity returned by `statx` or `/proc/self/fdinfo` / `mountinfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountId {
    Unique(u64),
    Legacy(u64),
}

pub type Stat = libc::stat;

fn parse_fdinfo_mnt_id(fdinfo: &str) -> Option<u64> {
    for line in fdinfo.lines() {
        if let Some(rest) = line.strip_prefix("mnt_id:") {
            if let Ok(id) = rest.trim().parse::<u64>() {
                return Some(id);
            }
        }
    }
    None
}

fn unescape_mountinfo_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = &bytes[i + 1..i + 4];
            if oct.iter().all(|b| (b'0'..=b'7').contains(b)) {
                let val = ((oct[0] - b'0') << 6) | ((oct[1] - b'0') << 3) | (oct[2] - b'0');
                out.push(val);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Find the mount ID covering `target` by longest mount-point prefix in `/proc/self/mountinfo`.
fn mount_id_from_mountinfo(mountinfo: &str, target: &Path) -> Option<u64> {
    let mut best: Option<(usize, u64)> = None;
    for line in mountinfo.lines() {
        let mut fields = line.split(' ');
        let id = fields.next()?.parse::<u64>().ok()?;
        let _parent = fields.next()?;
        let _major_minor = fields.next()?;
        let _root = fields.next()?;
        let mp_raw = fields.next()?;
        let mp = unescape_mountinfo_path(mp_raw);
        let mp_path = Path::new(&mp);
        if target == mp_path || target.starts_with(mp_path) {
            let score = mp.len();
            if best.is_none_or(|(b, _)| score > b) {
                best = Some((score, id));
            }
        }
    }
    best.map(|(_, id)| id)
}

fn statx_mount_id(dirfd: RawFd, name: *const libc::c_char, flags: libc::c_int) -> io::Result<Option<MountId>> {
    // Prefer STATX_MNT_ID_UNIQUE (Linux 6.8+), then fall back to STATX_MNT_ID (Linux 5.8+).
    for (bit, unique) in [(STATX_MNT_ID_UNIQUE, true), (STATX_MNT_ID, false)] {
        // SAFETY: an all-zero value is valid for this plain C struct.
        let mut stx: libc::statx = unsafe { std::mem::zeroed() };
        // SAFETY: valid descriptor (and C string) for the call; the out-parameter lives for the call.
        let rc = unsafe { libc::statx(dirfd, name, flags, bit, &mut stx) };
        if rc == 0 {
            if stx.stx_mask & bit != 0 {
                return Ok(Some(if unique {
                    MountId::Unique(stx.stx_mnt_id)
                } else {
                    MountId::Legacy(stx.stx_mnt_id)
                }));
            }
            continue;
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOSYS) {
            return Ok(None);
        }
        if err.raw_os_error() == Some(libc::EINVAL) && unique {
            continue;
        }
        return Err(err);
    }
    Ok(None)
}

/// `fstat` of an open file.
pub fn fstat(f: &File) -> io::Result<Stat> {
    // SAFETY: an all-zero `stat` is a valid value of this plain C struct.
    let mut st: Stat = unsafe { std::mem::zeroed() };
    // SAFETY: `f` is open for the call and `st` a valid out-parameter.
    check(unsafe { libc::fstat(f.as_raw_fd(), &mut st) })?;
    Ok(st)
}

pub fn kind(st: &Stat) -> libc::mode_t {
    st.st_mode & libc::S_IFMT
}
pub fn is_dir(st: &Stat) -> bool {
    kind(st) == libc::S_IFDIR
}

/// Bytes a file takes on disk.
pub fn allocated(st: &Stat) -> u64 {
    st.st_blocks as u64 * 512
}

fn check(rc: libc::c_int) -> io::Result<()> {
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// One name, never a path.
fn cname(name: &OsStr) -> io::Result<CString> {
    let b = name.as_bytes();
    if b.is_empty() || b == b"." || b == b".." || b.contains(&b'/') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a plain name"));
    }
    CString::new(b).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "not a plain name"))
}

/// An open folder.
pub struct Dir(File);

impl Dir {
    /// The last part of the path must be a real folder, not a link.
    pub fn open(path: &Path) -> io::Result<Self> {
        OpenOptions::new().read(true).custom_flags(DIR_FLAGS).open(path).map(Dir)
    }

    /// `rel` below `base`; no part of `rel` may be a link.
    pub fn open_below(base: &Path, rel: &str) -> io::Result<Self> {
        let mut d = Self::open(base)?;
        for c in Path::new(rel.trim_start_matches('/')).components() {
            match c {
                Component::Normal(n) => d = d.sub(n)?,
                _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a plain path")),
            }
        }
        Ok(d)
    }

    pub fn fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
    /// A path to this very folder, wherever it is now.
    pub fn proc_path(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.fd()))
    }
    pub fn file(&self) -> &File {
        &self.0
    }

    pub fn sub(&self, name: &OsStr) -> io::Result<Self> {
        let n = cname(name)?;
        // SAFETY: the name is a valid C string and the folder descriptor is open for the call.
        let fd = unsafe { libc::openat(self.fd(), n.as_ptr(), libc::O_RDONLY | DIR_FLAGS) };
        // SAFETY: a fresh descriptor that nothing else owns.
        if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(Dir(unsafe { File::from_raw_fd(fd) })) }
    }

    /// Mount identity of this open folder (`statx` `STATX_MNT_ID_UNIQUE` / `STATX_MNT_ID`,
    /// falling back to `/proc/self/fdinfo` or `/proc/self/mountinfo`).
    pub fn mount_id(&self) -> io::Result<Option<MountId>> {
        static EMPTY: [libc::c_char; 1] = [0];
        if let Some(id) = statx_mount_id(self.fd(), EMPTY.as_ptr(), libc::AT_EMPTY_PATH)? {
            return Ok(Some(id));
        }
        if let Ok(info) = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", self.fd())) {
            if let Some(id) = parse_fdinfo_mnt_id(&info) {
                return Ok(Some(MountId::Legacy(id)));
            }
        }
        if let (Ok(path), Ok(mi)) = (
            std::fs::read_link(self.proc_path()),
            std::fs::read_to_string("/proc/self/mountinfo"),
        ) {
            if let Some(id) = mount_id_from_mountinfo(&mi, &path) {
                return Ok(Some(MountId::Legacy(id)));
            }
        }
        Ok(None)
    }

    /// Mount identity of entry `name` without following links.
    pub fn mount_id_at(&self, name: &OsStr) -> io::Result<Option<MountId>> {
        let n = cname(name)?;
        if let Some(id) = statx_mount_id(self.fd(), n.as_ptr(), libc::AT_SYMLINK_NOFOLLOW)? {
            return Ok(Some(id));
        }
        if let (Ok(base), Ok(mi)) = (
            std::fs::read_link(self.proc_path()),
            std::fs::read_to_string("/proc/self/mountinfo"),
        ) {
            let full = base.join(name);
            if let Some(id) = mount_id_from_mountinfo(&mi, &full) {
                return Ok(Some(MountId::Legacy(id)));
            }
        }
        Ok(None)
    }

    /// Open child directory `name` while atomically rejecting any mount crossing (including
    /// same-filesystem bind mounts) via `openat2(RESOLVE_NO_XDEV)`. Falls back to comparing
    /// mount IDs if `openat2` returns `ENOSYS`.
    pub fn sub_same_mount(&self, name: &OsStr) -> io::Result<Self> {
        let n = cname(name)?;
        let how = OpenHow {
            flags: (libc::O_RDONLY | DIR_FLAGS) as u64,
            mode: 0,
            resolve: RESOLVE_NO_XDEV | RESOLVE_NO_SYMLINKS,
        };
        // SAFETY: an open folder, a valid C string and an `open_how` of exactly the size passed, all
        // alive for the call.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                self.fd(),
                n.as_ptr(),
                &how as *const OpenHow,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if fd >= 0 {
            // SAFETY: a fresh descriptor that nothing else owns.
            return Ok(Dir(unsafe { File::from_raw_fd(fd as RawFd) }));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOSYS) {
            return self.sub_same_mount_fallback(name);
        }
        Err(err)
    }

    fn sub_same_mount_fallback(&self, name: &OsStr) -> io::Result<Self> {
        let parent_st = self.stat()?;
        let parent_mnt = self.mount_id()?;
        let child = self.sub(name)?;
        let child_st = child.stat()?;
        if child_st.st_dev != parent_st.st_dev {
            return Err(io::Error::from_raw_os_error(libc::EXDEV));
        }
        let child_mnt = child.mount_id()?;
        if parent_mnt.is_some() && child_mnt != parent_mnt {
            return Err(io::Error::from_raw_os_error(libc::EXDEV));
        }
        Ok(child)
    }

    /// True only if entry `name` is on the same device AND same mount as `(expected_dev, expected_mnt)`.
    pub fn same_mount_at(
        &self,
        name: &OsStr,
        expected_dev: libc::dev_t,
        expected_mnt: Option<MountId>,
        st: &Stat,
    ) -> bool {
        if st.st_dev != expected_dev {
            return false;
        }
        let Some(want) = expected_mnt else {
            return true;
        };
        matches!(self.mount_id_at(name), Ok(Some(got)) if got == want)
    }

    pub fn stat(&self) -> io::Result<Stat> {
        // SAFETY: an all-zero value is valid for this plain C struct.
        let mut st: Stat = unsafe { std::mem::zeroed() };
        // SAFETY: valid descriptor (and C string) for the call; the out-parameter lives for the call.
        check(unsafe { libc::fstat(self.fd(), &mut st) })?;
        Ok(st)
    }

    /// Never follows a link.
    pub fn stat_at(&self, name: &OsStr) -> io::Result<Stat> {
        let n = cname(name)?;
        // SAFETY: an all-zero value is valid for this plain C struct.
        let mut st: Stat = unsafe { std::mem::zeroed() };
        // SAFETY: valid descriptor (and C string) for the call; the out-parameter lives for the call.
        check(unsafe { libc::fstatat(self.fd(), n.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) })?;
        Ok(st)
    }

    pub fn exists(&self, name: &OsStr) -> io::Result<bool> {
        match self.stat_at(name) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn names(&self) -> io::Result<Vec<OsString>> {
        std::fs::read_dir(self.proc_path())?.map(|e| e.map(|e| e.file_name())).collect()
    }

    pub fn mkdir(&self, name: &OsStr, mode: libc::mode_t) -> io::Result<()> {
        let n = cname(name)?;
        // SAFETY: the name is a valid C string and the folder descriptor is open for the call.
        check(unsafe { libc::mkdirat(self.fd(), n.as_ptr(), mode) })
    }

    pub fn unlink(&self, name: &OsStr) -> io::Result<()> {
        let n = cname(name)?;
        // SAFETY: the name is a valid C string and the folder descriptor is open for the call.
        check(unsafe { libc::unlinkat(self.fd(), n.as_ptr(), 0) })
    }

    pub fn rmdir(&self, name: &OsStr) -> io::Result<()> {
        let n = cname(name)?;
        // SAFETY: the name is a valid C string and the folder descriptor is open for the call.
        check(unsafe { libc::unlinkat(self.fd(), n.as_ptr(), libc::AT_REMOVEDIR) })
    }

    /// Fails when the new name exists.
    pub fn rename_new(&self, name: &OsStr, to: &Dir, new: &OsStr) -> io::Result<()> {
        let (a, b) = (cname(name)?, cname(new)?);
        // SAFETY: valid C strings and open folders for the call.
        check(unsafe {
            libc::renameat2(self.fd(), a.as_ptr(), to.fd(), b.as_ptr(), libc::RENAME_NOREPLACE)
        })
    }

    /// Never follows a link.
    pub fn chown(&self, name: &OsStr, uid: u32, gid: u32) -> io::Result<()> {
        let n = cname(name)?;
        // SAFETY: the name is a valid C string and the folder descriptor is open for the call.
        check(unsafe { libc::fchownat(self.fd(), n.as_ptr(), uid, gid, libc::AT_SYMLINK_NOFOLLOW) })
    }

    /// Never follows a link: the entry is opened with `O_NOFOLLOW` (a link fails with `ELOOP`) and
    /// changed through that descriptor, so a name swapped for a link changes nothing outside.
    pub fn chmod(&self, name: &OsStr, mode: libc::mode_t) -> io::Result<()> {
        let f = self.open_file(name, libc::O_RDONLY)?;
        // SAFETY: `f` is an open descriptor owned by this function for the whole call.
        check(unsafe { libc::fchmod(f.as_raw_fd(), mode) })
    }

    /// Open entry `name` itself (never through a link): `O_NOFOLLOW | O_NONBLOCK | O_NOCTTY` plus
    /// `flags`, so a FIFO or a terminal swapped in never blocks or becomes the controlling terminal.
    pub fn open_file(&self, name: &OsStr, flags: libc::c_int) -> io::Result<File> {
        let n = cname(name)?;
        let all = flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC;
        // SAFETY: `n` is a valid C string and `self.fd()` an open folder for the whole call.
        let fd = unsafe { libc::openat(self.fd(), n.as_ptr(), all) };
        // SAFETY: a fresh descriptor that nothing else owns.
        if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(unsafe { File::from_raw_fd(fd) }) }
    }

    /// Make a new file `name` (fails when anything of that name exists, a link included).
    pub fn create_new(&self, name: &OsStr, mode: libc::mode_t) -> io::Result<File> {
        let n = cname(name)?;
        let flags = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `n` is a valid C string, `self.fd()` an open folder; `mode` is passed as the
        // variadic `mode_t` argument that `O_CREAT` needs.
        let fd = unsafe { libc::openat(self.fd(), n.as_ptr(), flags, mode as libc::c_uint) };
        // SAFETY: a fresh descriptor that nothing else owns.
        if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(unsafe { File::from_raw_fd(fd) }) }
    }

    /// Target of the link `name`.
    pub fn readlink(&self, name: &OsStr) -> io::Result<PathBuf> {
        cname(name)?;
        std::fs::read_link(self.proc_path().join(name))
    }

    /// Visit every entry below this folder: a folder first, then what is in it. Links are visited,
    /// never followed; other file systems and bind mounts are visited at their top only.
    pub fn walk(&self, visit: &mut dyn FnMut(&Dir, &OsStr, &Path, &Stat) -> io::Result<()>) -> io::Result<()> {
        let dev = self.stat()?.st_dev;
        let mnt = self.mount_id()?;
        self.walk_in(dev, mnt, Path::new(""), 0, visit)
    }

    fn walk_in(
        &self,
        dev: libc::dev_t,
        mnt: Option<MountId>,
        rel: &Path,
        depth: usize,
        visit: &mut dyn FnMut(&Dir, &OsStr, &Path, &Stat) -> io::Result<()>,
    ) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Err(io::Error::other("the folders are nested too deeply"));
        }
        for n in self.names()? {
            let st = match self.stat_at(&n) {
                Ok(s) => s,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let path = rel.join(&n);
            visit(self, &n, &path, &st)?;
            if is_dir(&st) && self.same_mount_at(&n, dev, mnt, &st) {
                match self.sub_same_mount(&n) {
                    Ok(d) => d.walk_in(dev, mnt, &path, depth + 1, visit)?,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    /// Remove `name` and everything in it, never through a link and never into another file system
    /// or mount point (including same-filesystem bind mounts). Returns what could not be removed.
    pub fn remove_tree(&self, name: &OsStr) -> Vec<PathBuf> {
        let mut left = Vec::new();
        let parent_st = match self.stat() {
            Ok(s) => s,
            Err(_) => {
                left.push(name.into());
                return left;
            }
        };
        let parent_mnt = self.mount_id().ok().flatten();
        match self.stat_at(name) {
            Ok(st) => {
                if !self.same_mount_at(name, parent_st.st_dev, parent_mnt, &st) {
                    left.push(name.into());
                    return left;
                }
                self.remove_in(name, parent_st.st_dev, parent_mnt, Path::new(""), 0, &mut left);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => left.push(name.into()),
        }
        left
    }

    fn remove_in(
        &self,
        name: &OsStr,
        dev: libc::dev_t,
        mnt: Option<MountId>,
        rel: &Path,
        depth: usize,
        left: &mut Vec<PathBuf>,
    ) {
        let path = rel.join(name);
        let before = left.len();
        let res = (|| {
            let st = self.stat_at(name)?;
            if !self.same_mount_at(name, dev, mnt, &st) {
                return Err(io::Error::from_raw_os_error(libc::EXDEV));
            }
            if !is_dir(&st) {
                return self.unlink(name);
            }
            if depth > MAX_DEPTH {
                return Err(io::Error::other("not entered"));
            }
            let d = self.sub_same_mount(name)?;
            for n in d.names()? {
                d.remove_in(&n, dev, mnt, &path, depth + 1, left);
            }
            self.rmdir(name)
        })();
        match res {
            Err(e) if e.kind() != io::ErrorKind::NotFound && left.len() == before => left.push(path),
            _ => {}
        }
    }
}

/// `FICLONE`: share the extents of a whole file (btrfs, XFS); anything else copies.
const FICLONE: libc::c_ulong = 0x4004_9409;

/// Plain components of a relative path (no `..`, no root, no empty parts).
fn parts(rel: &str) -> io::Result<Vec<&OsStr>> {
    let mut v = Vec::new();
    for c in Path::new(rel.trim_start_matches('/')).components() {
        match c {
            Component::Normal(n) => v.push(n),
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a plain relative path")),
        }
    }
    if v.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "an empty path"));
    }
    Ok(v)
}

/// Owner and mode of an open file or folder, through its descriptor; then checked.
fn set_owner_mode(f: &File, uid: libc::uid_t, gid: libc::gid_t, mode: libc::mode_t) -> io::Result<()> {
    // SAFETY: `f` is open for both calls; nothing is looked up by name. The owner is set first,
    // because a change of owner clears set-id bits.
    check(unsafe { libc::fchown(f.as_raw_fd(), uid, gid) })?;
    // SAFETY: as above.
    check(unsafe { libc::fchmod(f.as_raw_fd(), mode & 0o7777) })?;
    let st = fstat(f)?;
    if st.st_uid != uid || st.st_gid != gid || st.st_mode & 0o7777 != mode & 0o7777 {
        return Err(io::Error::other("owner or mode did not stick"));
    }
    Ok(())
}

impl Dir {
    /// The same folder on a second descriptor.
    pub fn dup(&self) -> io::Result<Dir> {
        self.0.try_clone().map(Dir)
    }

    /// `rel` below this folder; no part of it may be a link.
    pub fn below(&self, rel: &str) -> io::Result<Dir> {
        let mut d = self.dup()?;
        for n in parts(rel)? {
            d = d.sub(n)?;
        }
        Ok(d)
    }

    /// Replace `new` in `to` with `name` of this folder (a file or link; never follows either).
    pub fn rename_over(&self, name: &OsStr, to: &Dir, new: &OsStr) -> io::Result<()> {
        let (a, b) = (cname(name)?, cname(new)?);
        // SAFETY: valid C strings and open folders for the call.
        check(unsafe { libc::renameat(self.fd(), a.as_ptr(), to.fd(), b.as_ptr()) })
    }

    /// Folders `rel` below this one, made where missing with the owner and mode of the same folder
    /// below the first of `models` that has it (else this process's own, 0755). Existing parts must be
    /// real folders. Returns the deepest folder, opened without following any link.
    pub fn mkdirs_like(&self, models: &[&Dir], rel: &str) -> io::Result<Dir> {
        let mut here = self.dup()?;
        let mut m: Vec<Option<Dir>> = models.iter().map(|d| d.dup().ok()).collect();
        for name in parts(rel)? {
            let next: Vec<Option<Dir>> = m.iter().map(|d| d.as_ref().and_then(|d| d.sub(name).ok())).collect();
            match here.sub(name) {
                Ok(d) => here = d,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    let (uid, gid, mode) = match next.iter().flatten().next() {
                        Some(md) => {
                            let st = md.stat()?;
                            (st.st_uid, st.st_gid, st.st_mode & 0o7777)
                        }
                        // SAFETY: `geteuid`/`getegid` have no preconditions.
                        None => unsafe { (libc::geteuid(), libc::getegid(), 0o755) },
                    };
                    here.mkdir(name, 0o700)?;
                    let d = here.sub(name)?;
                    set_owner_mode(d.file(), uid, gid, mode)?;
                    here = d;
                }
                Err(e) => return Err(e),
            }
            m = next;
        }
        Ok(here)
    }

    /// Copy `rel` from below `src` to below this folder, never through a link on either side:
    /// regular files (extents shared where the filesystem can), folders (recursively) and links, each
    /// with its owner and mode, which are checked afterwards. Missing parent folders get the owner
    /// and mode of the source's. A file or link replaces the old one in one rename; on any error the
    /// half-made copy is removed and the old entry is left as it was.
    pub fn copy_confined_from(&self, src: &Dir, rel: &str) -> io::Result<()> {
        let names = parts(rel)?;
        let (leaf, parents) = names.split_last().ok_or_else(|| io::Error::other("an empty path"))?;
        let parent_rel: PathBuf = parents.iter().collect();
        let (sp, dp) = if parents.is_empty() {
            (src.dup()?, self.dup()?)
        } else {
            let rel_text = parent_rel.to_string_lossy();
            (src.below(&rel_text)?, self.mkdirs_like(&[src], &rel_text)?)
        };
        copy_entry(&sp, &dp, leaf, 0)
    }
}

fn copy_entry(sp: &Dir, dp: &Dir, name: &OsStr, depth: usize) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(io::Error::other("the folders are nested too deeply"));
    }
    let st = sp.stat_at(name)?;
    let tmp_name = {
        let mut t = OsString::from(".nfua-copy-");
        t.push(name);
        t
    };
    let tmp = tmp_name.as_os_str();
    match kind(&st) {
        libc::S_IFREG => {
            let from = sp.open_file(name, libc::O_RDONLY)?;
            let fst = fstat(&from)?;
            if kind(&fst) != libc::S_IFREG {
                return Err(io::Error::other("not a plain file any more"));
            }
            let _ = dp.unlink(tmp);
            let mut to = dp.create_new(tmp, 0o600)?;
            let done = (|| {
                // SAFETY: both descriptors are open for the call; FICLONE takes the source fd.
                let cloned = unsafe { libc::ioctl(to.as_raw_fd(), FICLONE, from.as_raw_fd()) } == 0;
                if !cloned {
                    io::copy(&mut &from, &mut to)?;
                }
                set_owner_mode(&to, fst.st_uid, fst.st_gid, fst.st_mode)?;
                to.sync_all()?;
                if dp.stat_at(name).is_ok_and(|d| is_dir(&d)) && !dp.remove_tree(name).is_empty() {
                    return Err(io::Error::other("the old folder could not be replaced"));
                }
                dp.rename_over(tmp, dp, name)
            })();
            if done.is_err() {
                let _ = dp.unlink(tmp);
            }
            done
        }
        libc::S_IFLNK => {
            let target = sp.readlink(name)?;
            let (t, n) = (
                CString::new(target.as_os_str().as_bytes()).map_err(|_| io::Error::other("NUL in a link"))?,
                cname(tmp)?,
            );
            let _ = dp.unlink(tmp);
            // SAFETY: valid C strings and an open folder for the call.
            check(unsafe { libc::symlinkat(t.as_ptr(), dp.fd(), n.as_ptr()) })?;
            let done = (|| {
                // SAFETY: as above; the link itself is changed, never its target.
                check(unsafe { libc::fchownat(dp.fd(), n.as_ptr(), st.st_uid, st.st_gid, libc::AT_SYMLINK_NOFOLLOW) })?;
                if dp.stat_at(name).is_ok_and(|d| is_dir(&d)) && !dp.remove_tree(name).is_empty() {
                    return Err(io::Error::other("the old folder could not be replaced"));
                }
                dp.rename_over(tmp, dp, name)
            })();
            if done.is_err() {
                let _ = dp.unlink(tmp);
            }
            done
        }
        libc::S_IFDIR => {
            let from = sp.sub(name)?;
            if dp.exists(name)? && !dp.remove_tree(name).is_empty() {
                return Err(io::Error::other("the old entry could not be replaced"));
            }
            dp.mkdir(name, 0o700)?;
            let to = dp.sub(name)?;
            let done = (|| {
                for n in from.names()? {
                    copy_entry(&from, &to, &n, depth + 1)?;
                }
                let fst = from.stat()?;
                set_owner_mode(to.file(), fst.st_uid, fst.st_gid, fst.st_mode)
            })();
            if done.is_err() {
                dp.remove_tree(name);
            }
            done
        }
        // Sockets, pipes and devices are never copied.
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::temp_root;

    #[test]
    fn names_are_never_paths_and_links_are_never_opened() {
        let r = temp_root("dirfd");
        r.write("/a/b/file", "x");
        r.link("/a/out", "/");
        let d = Dir::open(&r.path("/a")).unwrap();
        for no in ["", ".", "..", "b/file", "/etc"] {
            assert!(d.stat_at(OsStr::new(no)).is_err(), "{no}");
            assert!(d.unlink(OsStr::new(no)).is_err(), "{no}");
        }
        assert!(d.sub(OsStr::new("out")).is_err());
        assert!(Dir::open(&r.path("/a/out")).is_err());
        assert!(Dir::open_below(&r.path("/"), "/a/out/etc").is_err());
        assert!(Dir::open_below(&r.path("/"), "/a/../a").is_err());
        assert!(Dir::open_below(&r.path("/"), "/a/b").is_ok());
    }

    #[test]
    fn trees_are_removed_without_following_links() {
        let r = temp_root("dirfd-rm");
        r.write("/keep/file", "x");
        r.write("/t/x/y/file", "x");
        r.link("/t/x/link", r.path("/keep").to_str().unwrap());
        let top = Dir::open(&r.path("/")).unwrap();
        assert!(top.remove_tree(OsStr::new("t")).is_empty());
        assert!(!r.path("/t").exists());
        assert_eq!(r.read("/keep/file"), "x");
        assert!(top.remove_tree(OsStr::new("gone")).is_empty());
    }

    #[test]
    fn sub_same_mount_rejects_mount_crossings_and_symlinks() {
        let r = temp_root("dirfd-mnt");
        r.write("/a/b/file", "x");
        r.link("/a/link", "b");
        let a = Dir::open(&r.path("/a")).unwrap();
        assert!(a.sub_same_mount(OsStr::new("b")).is_ok());
        assert!(a.sub_same_mount(OsStr::new("link")).is_err());

        // Real mount crossing on Linux: "/" -> "proc" must be rejected with EXDEV by both
        // openat2(RESOLVE_NO_XDEV) and the statx/mountinfo fallback.
        if let Ok(root) = Dir::open(Path::new("/")) {
            if root.exists(OsStr::new("proc")).unwrap_or(false) {
                let err = root.sub_same_mount(OsStr::new("proc")).err().unwrap();
                assert_eq!(err.raw_os_error(), Some(libc::EXDEV));
                let fb_err = root.sub_same_mount_fallback(OsStr::new("proc")).err().unwrap();
                assert_eq!(fb_err.raw_os_error(), Some(libc::EXDEV));
                let root_mnt = root.mount_id().unwrap();
                let proc_mnt = root.mount_id_at(OsStr::new("proc")).unwrap();
                assert!(root_mnt.is_some() && proc_mnt.is_some());
                assert_ne!(root_mnt, proc_mnt);
            }
        }
    }

    #[test]
    fn mountinfo_fallback_detects_same_filesystem_bind_mounts() {
        // Two mounts sharing major:minor 259:2 (same st_dev), with different mount IDs.
        let mi = "\
28 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw\n\
91 28 259:2 /etc /var/crash/bind\\040dir rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw\n";
        let crash_id = mount_id_from_mountinfo(mi, Path::new("/var/crash"));
        let bind_id = mount_id_from_mountinfo(mi, Path::new("/var/crash/bind dir"));
        let nested_id = mount_id_from_mountinfo(mi, Path::new("/var/crash/bind dir/passwd"));
        assert_eq!(crash_id, Some(28));
        assert_eq!(bind_id, Some(91));
        assert_eq!(nested_id, Some(91));
        assert_ne!(crash_id, bind_id);
        assert_eq!(parse_fdinfo_mnt_id("pos:\t0\nflags:\t02000000\nmnt_id:\t91\n"), Some(91));
    }
}
