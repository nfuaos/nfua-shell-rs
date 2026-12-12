//! File operations confined to a root directory.
//!
//! Every path is resolved by the kernel from a descriptor of the root with
//! `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS)`: absolute symlinks and `..` are re-rooted,
//! so no symlink inside a fake root can lead a read, write or delete outside it, and nothing can
//! swap a checked directory for a symlink between a check and the write. Files are written to an
//! exclusive temp file (`O_CREAT | O_EXCL | O_NOFOLLOW`, unique per process and call), synced,
//! and published with a rename relative to the parent's descriptor. Recursive deletion walks
//! descriptors with `O_NOFOLLOW` and never follows a symlink.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
const RESOLVE_IN_ROOT: u64 = 0x10;
/// Temp-file marker; `sync` sweeps stale ones (an interrupted write) from the EFI partition.
pub const TMP_MARK: &str = ".nfua-tmp-";

/// `struct open_how` (`<linux/openat2.h>`).
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// What a path is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

fn kind_of(mode: libc::mode_t) -> Kind {
    match mode & libc::S_IFMT {
        libc::S_IFREG => Kind::File,
        libc::S_IFDIR => Kind::Dir,
        libc::S_IFLNK => Kind::Symlink,
        _ => Kind::Other,
    }
}

fn cstr(b: &[u8]) -> io::Result<CString> {
    CString::new(b).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))
}

fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

/// `openat(dir, name, flags | O_CLOEXEC, mode)` for a single path component.
pub fn openat(dir: BorrowedFd<'_>, name: &OsStr, flags: libc::c_int, mode: libc::mode_t) -> io::Result<OwnedFd> {
    let n = component(name)?;
    // SAFETY: valid descriptor and NUL-terminated name; the result is checked.
    let fd = cvt(unsafe { libc::openat(dir.as_raw_fd(), n.as_ptr(), flags | libc::O_CLOEXEC, mode as libc::c_uint) })?;
    // SAFETY: a fresh descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// A single path component (no `/`, not `.` or `..`, not empty).
fn component(name: &OsStr) -> io::Result<CString> {
    let b = name.as_bytes();
    if b.is_empty() || b == b"." || b == b".." || b.contains(&b'/') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("bad file name {name:?}")));
    }
    cstr(b)
}

fn stat_at(dir: BorrowedFd<'_>, name: &CStr, flags: libc::c_int) -> io::Result<libc::stat> {
    // SAFETY: zeroed out-struct, valid descriptor and name.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    cvt(unsafe { libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, flags) })?;
    Ok(st)
}

pub fn fstat(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
    // SAFETY: zeroed out-struct, valid descriptor.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    cvt(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) })?;
    Ok(st)
}

/// Entries of an open directory: `(name, kind)` with the kind of the entry itself (a symlink is
/// [`Kind::Symlink`]), `.` and `..` left out.
pub fn list(dir: BorrowedFd<'_>) -> io::Result<Vec<(String, Kind)>> {
    // fdopendir takes the descriptor; give it a duplicate positioned at the start
    // SAFETY: dup of a valid descriptor, checked.
    let dup = cvt(unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) })?;
    // SAFETY: rewinding our own duplicate (shares the offset with `dir`, which we only list).
    unsafe { libc::lseek(dup, 0, libc::SEEK_SET) };
    // SAFETY: `dup` is a directory descriptor we own; on success the stream owns it.
    let d = unsafe { libc::fdopendir(dup) };
    if d.is_null() {
        let e = io::Error::last_os_error();
        // SAFETY: still ours after a failed fdopendir.
        unsafe { libc::close(dup) };
        return Err(e);
    }
    let mut out = Vec::new();
    let res = loop {
        // SAFETY: errno reset so end-of-directory and errors can be told apart.
        unsafe { *libc::__errno_location() = 0 };
        // SAFETY: `d` is an open stream.
        let e = unsafe { libc::readdir64(d) };
        if e.is_null() {
            let err = io::Error::last_os_error();
            break if err.raw_os_error().unwrap_or(0) == 0 { Ok(()) } else { Err(err) };
        }
        // SAFETY: readdir returns a valid entry with a NUL-terminated name until the next call.
        let name = unsafe { CStr::from_ptr((*e).d_name.as_ptr()) };
        let nb = name.to_bytes();
        if nb == b"." || nb == b".." {
            continue;
        }
        let kind = stat_at(dir, name, libc::AT_SYMLINK_NOFOLLOW).map(|s| kind_of(s.st_mode)).unwrap_or(Kind::Other);
        out.push((String::from_utf8_lossy(nb).into_owned(), kind));
    };
    // SAFETY: closing the stream we opened (closes `dup`).
    unsafe { libc::closedir(d) };
    res.map(|()| out)
}

/// A unique temp name next to `name` (process id, call counter and clock).
pub fn tmp_name(name: &OsStr) -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    format!(".{}{TMP_MARK}{}-{}-{nanos:08x}", name.to_string_lossy(), std::process::id(), crate::unique())
}

/// Write `data` as `dir/name` atomically: exclusive temp file, fsync, rename over `name` (a
/// symlink there is replaced, never followed), fsync of the directory.
pub fn write_at(dir: BorrowedFd<'_>, name: &OsStr, data: &[u8], mode: u32) -> io::Result<()> {
    let target = component(name)?;
    let tmp = tmp_name(name);
    let tmp_c = cstr(tmp.as_bytes())?;
    let f = openat(dir, OsStr::new(&tmp), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW, 0o600)?;
    let res = (|| {
        let mut file = std::fs::File::from(f);
        std::io::Write::write_all(&mut file, data)?;
        // SAFETY: fchmod on our open file.
        cvt(unsafe { libc::fchmod(file.as_raw_fd(), mode & 0o7777) })?;
        file.sync_all()?;
        drop(file);
        // SAFETY: both names are NUL-terminated components relative to the same directory.
        cvt(unsafe { libc::renameat(dir.as_raw_fd(), tmp_c.as_ptr(), dir.as_raw_fd(), target.as_ptr()) })?;
        Ok(())
    })();
    if res.is_err() {
        // SAFETY: removing our own temp file.
        unsafe { libc::unlinkat(dir.as_raw_fd(), tmp_c.as_ptr(), 0) };
        return res;
    }
    sync_fd(dir)
}

/// `fsync` a directory (FAT and most file systems; `EINVAL` = not supported, ignored).
pub fn sync_fd(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: fsync on a valid descriptor.
    match cvt(unsafe { libc::fsync(fd.as_raw_fd()) }) {
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        r => r.map(|_| ()),
    }
}

/// Remove `dir/name`: a file or symlink is unlinked, a directory is removed with everything in
/// it, never following a symlink. `Ok(false)` when it did not exist.
pub fn remove_tree_at(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<bool> {
    remove_tree_depth(dir, name, 0)
}

fn remove_tree_depth(dir: BorrowedFd<'_>, name: &OsStr, depth: u32) -> io::Result<bool> {
    let n = component(name)?;
    if depth > 64 {
        return Err(io::Error::other("directory tree too deep"));
    }
    match openat(dir, name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW, 0) {
        Ok(sub) => {
            for (child, kind) in list(sub.as_fd_borrow())? {
                if kind == Kind::Dir {
                    remove_tree_depth(sub.as_fd_borrow(), OsStr::new(&child), depth + 1)?;
                } else {
                    let c = cstr(child.as_bytes())?;
                    // SAFETY: valid descriptor and name.
                    cvt(unsafe { libc::unlinkat(sub.as_raw_fd(), c.as_ptr(), 0) })?;
                }
            }
            // SAFETY: valid descriptor and name.
            cvt(unsafe { libc::unlinkat(dir.as_raw_fd(), n.as_ptr(), libc::AT_REMOVEDIR) })?;
            Ok(true)
        }
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(false),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) => {
            // SAFETY: valid descriptor and name; unlinks the link or file itself.
            cvt(unsafe { libc::unlinkat(dir.as_raw_fd(), n.as_ptr(), 0) })?;
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

trait AsFdBorrow {
    fn as_fd_borrow(&self) -> BorrowedFd<'_>;
}

impl AsFdBorrow for OwnedFd {
    fn as_fd_borrow(&self) -> BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(self)
    }
}

/// A root directory every operation is confined to.
#[derive(Debug)]
pub struct Root {
    fd: OwnedFd,
    path: PathBuf,
}

impl Root {
    /// Open `path` (already canonical) as the root.
    pub fn open(path: &Path) -> io::Result<Root> {
        let c = cstr(path.as_os_str().as_bytes())?;
        // SAFETY: NUL-terminated path; the result is checked.
        let fd = cvt(unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) })?;
        // SAFETY: a fresh descriptor we own.
        Ok(Root { fd: unsafe { OwnedFd::from_raw_fd(fd) }, path: path.to_path_buf() })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// `host` (a path under the root's path) relative to the root, checked lexically.
    fn rel(&self, host: &Path) -> io::Result<CString> {
        let r = host.strip_prefix(&self.path).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, format!("{} is outside the root", host.display())))?;
        let mut out: Vec<u8> = Vec::new();
        for c in r.components() {
            match c {
                Component::Normal(n) => {
                    if !out.is_empty() {
                        out.push(b'/');
                    }
                    out.extend_from_slice(n.as_bytes());
                }
                Component::CurDir => {}
                _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} leaves the root", host.display()))),
            }
        }
        if out.is_empty() {
            out.push(b'.');
        }
        cstr(&out)
    }

    /// `openat2` of `host` inside the root (symlinks resolved inside the root).
    pub fn open_in(&self, host: &Path, flags: libc::c_int, mode: libc::mode_t) -> io::Result<OwnedFd> {
        let rel = self.rel(host)?;
        let how = OpenHow { flags: (flags | libc::O_CLOEXEC) as u64, mode: u64::from(mode), resolve: RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS };
        for _ in 0..16 {
            // SAFETY: valid root descriptor, NUL-terminated relative path, `how` of the size passed.
            let r = unsafe { libc::syscall(libc::SYS_openat2, self.fd.as_raw_fd(), rel.as_ptr(), &how as *const OpenHow, std::mem::size_of::<OpenHow>()) };
            if r >= 0 {
                // SAFETY: a fresh descriptor we own.
                return Ok(unsafe { OwnedFd::from_raw_fd(r as RawFd) });
            }
            let e = io::Error::last_os_error();
            // EAGAIN: a concurrent rename raced the in-root resolution; try again
            if e.raw_os_error() != Some(libc::EAGAIN) {
                return Err(e);
            }
        }
        Err(io::Error::from_raw_os_error(libc::EAGAIN))
    }

    pub fn read(&self, host: &Path) -> io::Result<Vec<u8>> {
        let fd = self.open_in(host, libc::O_RDONLY, 0)?;
        let mut f = std::fs::File::from(fd);
        let mut v = Vec::new();
        std::io::Read::read_to_end(&mut f, &mut v)?;
        Ok(v)
    }

    /// What `host` is, following symlinks inside the root; `None` when it does not exist.
    pub fn kind(&self, host: &Path) -> Option<Kind> {
        let fd = self.open_in(host, libc::O_PATH, 0).ok()?;
        fstat(std::os::fd::AsFd::as_fd(&fd)).ok().map(|s| kind_of(s.st_mode))
    }

    pub fn read_dir(&self, host: &Path) -> io::Result<Vec<(String, Kind)>> {
        let fd = self.open_in(host, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        list(std::os::fd::AsFd::as_fd(&fd))
    }

    /// Descriptor of directory `host`, created (with parents, mode 0755) when `create`.
    pub fn dir(&self, host: &Path, create: bool) -> io::Result<OwnedFd> {
        match self.open_in(host, libc::O_RDONLY | libc::O_DIRECTORY, 0) {
            Err(e) if create && e.raw_os_error() == Some(libc::ENOENT) && host != self.path => {
                let (parent, name) = split(host)?;
                let pfd = self.dir(parent, true)?;
                let n = component(name)?;
                // SAFETY: valid descriptor and name.
                match cvt(unsafe { libc::mkdirat(pfd.as_raw_fd(), n.as_ptr(), 0o755) }) {
                    Ok(_) => {}
                    Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
                    Err(e) => return Err(e),
                }
                openat(std::os::fd::AsFd::as_fd(&pfd), name, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW, 0)
            }
            r => r,
        }
    }

    /// Atomic write of `host` (parents created).
    pub fn write(&self, host: &Path, data: &[u8], mode: u32) -> io::Result<()> {
        let (parent, name) = split(host)?;
        let d = self.dir(parent, true)?;
        write_at(std::os::fd::AsFd::as_fd(&d), name, data, mode)
    }

    /// Unlink a file or symlink; `Ok(false)` when it (or its directory) does not exist.
    pub fn remove(&self, host: &Path) -> io::Result<bool> {
        let (parent, name) = split(host)?;
        let d = match self.dir(parent, false) {
            Ok(d) => d,
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(false),
            Err(e) => return Err(e),
        };
        let n = component(name)?;
        // SAFETY: valid descriptor and name.
        match cvt(unsafe { libc::unlinkat(d.as_raw_fd(), n.as_ptr(), 0) }) {
            Ok(_) => Ok(true),
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Remove a directory tree (or a file); `Ok(false)` when it does not exist.
    pub fn remove_tree(&self, host: &Path) -> io::Result<bool> {
        let (parent, name) = split(host)?;
        match self.dir(parent, false) {
            Ok(d) => remove_tree_at(std::os::fd::AsFd::as_fd(&d), name),
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Rename inside one directory without replacing an existing target.
    pub fn rename_noreplace(&self, from: &Path, to: &Path) -> io::Result<()> {
        let (pa, na) = split(from)?;
        let (pb, nb) = split(to)?;
        if pa != pb {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "rename across directories"));
        }
        let d = self.dir(pa, false)?;
        let (a, b) = (component(na)?, component(nb)?);
        // SAFETY: valid descriptor and names.
        cvt(unsafe { libc::renameat2(d.as_raw_fd(), a.as_ptr(), d.as_raw_fd(), b.as_ptr(), libc::RENAME_NOREPLACE) })?;
        sync_fd(std::os::fd::AsFd::as_fd(&d))
    }

    /// Rename inside one directory, replacing the target (a symlink there is replaced).
    pub fn rename_replace(&self, from: &Path, to: &Path) -> io::Result<()> {
        let (pa, na) = split(from)?;
        let (pb, nb) = split(to)?;
        if pa != pb {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "rename across directories"));
        }
        let d = self.dir(pa, false)?;
        let (a, b) = (component(na)?, component(nb)?);
        // SAFETY: valid descriptor and names.
        cvt(unsafe { libc::renameat(d.as_raw_fd(), a.as_ptr(), d.as_raw_fd(), b.as_ptr()) })?;
        sync_fd(std::os::fd::AsFd::as_fd(&d))
    }

    /// `chmod` a regular file (never through a final symlink).
    pub fn chmod(&self, host: &Path, mode: u32) -> io::Result<()> {
        let fd = self.open_in(host, libc::O_RDONLY | libc::O_NOFOLLOW, 0)?;
        // SAFETY: fchmod on our open file.
        cvt(unsafe { libc::fchmod(fd.as_raw_fd(), mode & 0o7777) }).map(|_| ())
    }

    /// Flush the file system that holds `host` (`syncfs`).
    pub fn syncfs(&self, host: &Path) -> io::Result<()> {
        let fd = self.open_in(host, libc::O_RDONLY, 0)?;
        // SAFETY: syncfs on a valid descriptor.
        cvt(unsafe { libc::syncfs(fd.as_raw_fd()) }).map(|_| ())
    }

    /// `(st_dev, st_ino)` of `host`.
    pub fn dev_ino(&self, host: &Path) -> io::Result<(u64, u64)> {
        let fd = self.open_in(host, libc::O_PATH, 0)?;
        let st = fstat(std::os::fd::AsFd::as_fd(&fd))?;
        Ok((st.st_dev, st.st_ino))
    }
}

fn split(host: &Path) -> io::Result<(&Path, &OsStr)> {
    match (host.parent(), host.file_name()) {
        (Some(p), Some(n)) => Ok((p, n)),
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, format!("{} has no parent", host.display()))),
    }
}

/// `(st_dev, st_ino)` of a host path (following symlinks).
pub fn dev_ino(p: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(p)?;
    Ok((m.dev(), m.ino()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-bootctl-fsx-{tag}-{}-{}", std::process::id(), crate::unique()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(d).unwrap()
    }

    #[test]
    fn symlinks_are_resolved_inside_the_root() {
        let base = tmpdir("in");
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"host").unwrap();
        let r = Root::open(&root).unwrap();
        // an absolute symlink is re-rooted
        std::fs::write(root.join("etc/real"), b"inside").unwrap();
        std::os::unix::fs::symlink("/etc/real", root.join("etc/abs")).unwrap();
        assert_eq!(r.read(&root.join("etc/abs")).unwrap(), b"inside");
        // `..` never climbs above the root
        std::os::unix::fs::symlink("../../outside/secret", root.join("etc/up")).unwrap();
        assert!(r.read(&root.join("etc/up")).is_err());
        // a directory symlink to the outside is re-rooted: writes land inside (or fail), never outside
        std::os::unix::fs::symlink(&outside, root.join("esc")).unwrap();
        let _ = r.write(&root.join("esc/x"), b"1", 0o644);
        assert!(!outside.join("x").exists(), "nothing written outside the root");
        // recursive delete through a symlinked ancestor stays inside
        std::os::unix::fs::symlink(&outside, root.join("work")).unwrap();
        let _ = r.remove_tree(&root.join("work/secret"));
        assert!(outside.join("secret").exists(), "nothing deleted outside the root");
        // removing the symlink itself only removes the link
        assert!(r.remove_tree(&root.join("work")).unwrap());
        assert!(outside.join("secret").exists());
        // a path outside the root's path is refused lexically
        assert!(r.read(&outside.join("secret")).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn writes_are_exclusive_atomic_and_replace_symlinks() {
        let base = tmpdir("w");
        let r = Root::open(&base).unwrap();
        let target = base.join("a/b/c.txt");
        r.write(&target, b"one", 0o640).unwrap();
        r.write(&target, b"two", 0o644).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"two");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o644);
        // a final-component symlink is replaced, its target untouched
        std::fs::write(base.join("victim"), b"keep").unwrap();
        std::os::unix::fs::symlink(base.join("victim"), base.join("a/link")).unwrap();
        r.write(&base.join("a/link"), b"new", 0o644).unwrap();
        assert_eq!(std::fs::read(base.join("victim")).unwrap(), b"keep");
        assert!(!std::fs::symlink_metadata(base.join("a/link")).unwrap().file_type().is_symlink());
        // no temp files left; temp names are unique
        assert!(r.read_dir(&base.join("a/b")).unwrap().iter().all(|(n, _)| !n.contains(TMP_MARK)));
        assert_ne!(tmp_name(OsStr::new("x")), tmp_name(OsStr::new("x")));
        // remove + remove_tree
        assert!(r.remove(&target).unwrap());
        assert!(!r.remove(&target).unwrap());
        assert!(!r.remove(&base.join("nope/x")).unwrap());
        r.write(&base.join("t/u/v/w"), b"1", 0o644).unwrap();
        assert!(r.remove_tree(&base.join("t")).unwrap());
        assert!(!base.join("t").exists());
        // rename without replacing
        r.write(&base.join("a/x"), b"x", 0o644).unwrap();
        r.write(&base.join("a/y"), b"y", 0o644).unwrap();
        assert!(r.rename_noreplace(&base.join("a/x"), &base.join("a/y")).is_err());
        r.rename_noreplace(&base.join("a/x"), &base.join("a/z")).unwrap();
        assert_eq!(std::fs::read(base.join("a/z")).unwrap(), b"x");
        std::fs::remove_dir_all(&base).unwrap();
    }
}
