//! Directory-handle file operations for restore.
//!
//! Every path below an anchored root is reached one component at a time with
//! `openat(O_NOFOLLOW | O_DIRECTORY)`, so a symlink swapped into the tree at any point can
//! never redirect a read or a write outside the root. Files are created with
//! `O_CREAT | O_EXCL | O_NOFOLLOW` and moved into place with `renameat` inside the same
//! parent handle.

use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;

/// Snapshot of `fstatat(AT_SYMLINK_NOFOLLOW)`.
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub mode: u32,
    pub size: u64,
    pub dev: u64,
    pub ino: u64,
    pub atime: i64,
    pub atime_nsec: i64,
    pub mtime: i64,
    pub mtime_nsec: i64,
}

impl Stat {
    fn from_raw(st: &libc::stat) -> Self {
        Self {
            mode: st.st_mode,
            size: st.st_size as u64,
            dev: st.st_dev,
            ino: st.st_ino,
            atime: st.st_atime,
            atime_nsec: st.st_atime_nsec,
            mtime: st.st_mtime,
            mtime_nsec: st.st_mtime_nsec,
        }
    }

    fn fmt(&self) -> u32 {
        self.mode & libc::S_IFMT
    }

    pub fn is_dir(&self) -> bool {
        self.fmt() == libc::S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        self.fmt() == libc::S_IFREG
    }

    pub fn is_symlink(&self) -> bool {
        self.fmt() == libc::S_IFLNK
    }

    /// Permission bits only: setuid, setgid and sticky are never carried over.
    pub fn perm(&self) -> u32 {
        self.mode & 0o777
    }
}

fn name_c(name: &OsStr) -> io::Result<CString> {
    let b = name.as_bytes();
    if b.is_empty() || b == b"." || b == b".." || b.contains(&b'/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a plain name: {:?}", name),
        ));
    }
    CString::new(b).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in name"))
}

fn cvt(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

/// True when the error means "a component on the way is a symlink or not a folder".
pub fn is_link_or_notdir(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR))
}

/// An open directory handle (`O_RDONLY | O_DIRECTORY | O_CLOEXEC`).
pub struct Dir {
    fd: OwnedFd,
}

impl Dir {
    /// Anchor a root by path. Symlinks in the path itself are followed (the caller already
    /// resolved it); everything below is reached with [`Dir::sub`].
    pub fn open(path: &Path) -> io::Result<Dir> {
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
        let fd = cvt(unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        Ok(Dir {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    /// Open a child folder, refusing a symlink (`ELOOP`) or a non-folder (`ENOTDIR`).
    pub fn sub(&self, name: &OsStr) -> io::Result<Dir> {
        let c = name_c(name)?;
        let fd = cvt(unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        })?;
        Ok(Dir {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        })
    }

    /// Walk `comps` below this folder without following any symlink.
    pub fn walk(&self, comps: &[OsString]) -> io::Result<Dir> {
        let mut cur = self.dup()?;
        for c in comps {
            cur = cur.sub(c)?;
        }
        Ok(cur)
    }

    pub fn dup(&self) -> io::Result<Dir> {
        Ok(Dir {
            fd: self.fd.try_clone()?,
        })
    }

    /// `mkdirat`; `Ok(true)` when this call created it, `Ok(false)` when it was there.
    pub fn mkdir(&self, name: &OsStr, mode: u32) -> io::Result<bool> {
        let c = name_c(name)?;
        let rc = unsafe { libc::mkdirat(self.fd.as_raw_fd(), c.as_ptr(), mode as libc::mode_t) };
        if rc == 0 {
            return Ok(true);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EEXIST) {
            Ok(false)
        } else {
            Err(e)
        }
    }

    /// `fstatat(AT_SYMLINK_NOFOLLOW)`; `Ok(None)` when the name does not exist.
    pub fn stat(&self, name: &OsStr) -> io::Result<Option<Stat>> {
        let c = name_c(name)?;
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                c.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc == 0 {
            return Ok(Some(Stat::from_raw(&st)));
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ENOENT) {
            Ok(None)
        } else {
            Err(e)
        }
    }

    pub fn fstat(&self) -> io::Result<Stat> {
        fstat_fd(self.fd.as_raw_fd())
    }

    /// Open a regular file for reading (`O_NOFOLLOW`; FIFOs and devices are refused).
    pub fn open_read(&self, name: &OsStr) -> io::Result<File> {
        let c = name_c(name)?;
        let fd = cvt(unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        })?;
        let f = unsafe { File::from_raw_fd(fd) };
        if !fstat_fd(fd)?.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
        }
        unsafe {
            let fl = libc::fcntl(fd, libc::F_GETFL);
            if fl >= 0 {
                libc::fcntl(fd, libc::F_SETFL, fl & !libc::O_NONBLOCK);
            }
        }
        Ok(f)
    }

    /// Create a brand-new file (`O_CREAT | O_EXCL | O_NOFOLLOW`).
    pub fn create_new(&self, name: &OsStr, mode: u32) -> io::Result<File> {
        let c = name_c(name)?;
        let fd = cvt(unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                c.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                mode as libc::c_uint,
            )
        })?;
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// Open (or create, `0600`) a lock file without following symlinks.
    pub fn open_lock(&self, name: &OsStr) -> io::Result<File> {
        let c = name_c(name)?;
        let fd = cvt(unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                c.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        })?;
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    pub fn read_link(&self, name: &OsStr) -> io::Result<OsString> {
        let c = name_c(name)?;
        let mut buf = vec![0u8; 4096];
        loop {
            let n = unsafe {
                libc::readlinkat(
                    self.fd.as_raw_fd(),
                    c.as_ptr(),
                    buf.as_mut_ptr() as *mut libc::c_char,
                    buf.len(),
                )
            };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let n = n as usize;
            if n < buf.len() {
                buf.truncate(n);
                return Ok(OsString::from_vec(buf));
            }
            if buf.len() >= 1 << 20 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "link target too long"));
            }
            buf.resize(buf.len() * 2, 0);
        }
    }

    pub fn symlink(&self, target: &OsStr, name: &OsStr) -> io::Result<()> {
        let c = name_c(name)?;
        let t = CString::new(target.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in link target"))?;
        cvt(unsafe { libc::symlinkat(t.as_ptr(), self.fd.as_raw_fd(), c.as_ptr()) })?;
        Ok(())
    }

    /// `renameat`, replacing `to` if it exists.
    pub fn rename(&self, from: &OsStr, to_dir: &Dir, to: &OsStr) -> io::Result<()> {
        let a = name_c(from)?;
        let b = name_c(to)?;
        cvt(unsafe {
            libc::renameat(self.fd.as_raw_fd(), a.as_ptr(), to_dir.fd.as_raw_fd(), b.as_ptr())
        })?;
        Ok(())
    }

    /// Move `from` to `to` only if `to` does not exist yet (`EEXIST` otherwise).
    pub fn rename_noreplace(&self, from: &OsStr, to_dir: &Dir, to: &OsStr) -> io::Result<()> {
        let a = name_c(from)?;
        let b = name_c(to)?;
        let rc = unsafe {
            libc::renameat2(
                self.fd.as_raw_fd(),
                a.as_ptr(),
                to_dir.fd.as_raw_fd(),
                b.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if !matches!(e.raw_os_error(), Some(libc::EINVAL) | Some(libc::ENOSYS)) {
            return Err(e);
        }
        // Filesystem without RENAME_NOREPLACE: link() never replaces either.
        match self.link(from, to_dir, to) {
            Ok(()) => {
                let _ = self.unlink(from);
                Ok(())
            }
            Err(le) if le.raw_os_error() == Some(libc::EEXIST) => Err(le),
            Err(_) => {
                if to_dir.stat(to)?.is_some() {
                    return Err(io::Error::from_raw_os_error(libc::EEXIST));
                }
                self.rename(from, to_dir, to)
            }
        }
    }

    /// Hard link `from` (never following a symlink) as `to_dir/to`.
    pub fn link(&self, from: &OsStr, to_dir: &Dir, to: &OsStr) -> io::Result<()> {
        let a = name_c(from)?;
        let b = name_c(to)?;
        cvt(unsafe {
            libc::linkat(
                self.fd.as_raw_fd(),
                a.as_ptr(),
                to_dir.fd.as_raw_fd(),
                b.as_ptr(),
                0,
            )
        })?;
        Ok(())
    }

    pub fn unlink(&self, name: &OsStr) -> io::Result<()> {
        let c = name_c(name)?;
        cvt(unsafe { libc::unlinkat(self.fd.as_raw_fd(), c.as_ptr(), 0) })?;
        Ok(())
    }

    pub fn rmdir(&self, name: &OsStr) -> io::Result<()> {
        let c = name_c(name)?;
        cvt(unsafe { libc::unlinkat(self.fd.as_raw_fd(), c.as_ptr(), libc::AT_REMOVEDIR) })?;
        Ok(())
    }

    /// Names in this folder (without `.` / `..`). Read errors are returned, never dropped.
    pub fn entries(&self) -> io::Result<Vec<OsString>> {
        let fd = cvt(unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) })?;
        let dirp = unsafe { libc::fdopendir(fd) };
        if dirp.is_null() {
            let e = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(e);
        }
        unsafe { libc::rewinddir(dirp) };
        let mut out = Vec::new();
        let res = loop {
            unsafe { *libc::__errno_location() = 0 };
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                let errno = unsafe { *libc::__errno_location() };
                break if errno == 0 {
                    Ok(())
                } else {
                    Err(io::Error::from_raw_os_error(errno))
                };
            }
            let name = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
            let b = name.to_bytes();
            if b == b"." || b == b".." {
                continue;
            }
            out.push(OsString::from_vec(b.to_vec()));
        };
        unsafe { libc::closedir(dirp) };
        res.map(|()| out)
    }

    /// Bytes an unprivileged user may still write on this filesystem (`fstatvfs`).
    pub fn avail_bytes(&self) -> io::Result<u64> {
        let mut sv: libc::statvfs = unsafe { std::mem::zeroed() };
        cvt(unsafe { libc::fstatvfs(self.fd.as_raw_fd(), &mut sv) })?;
        Ok((sv.f_bavail as u64).saturating_mul(sv.f_frsize as u64))
    }

    pub fn sync(&self) -> io::Result<()> {
        cvt(unsafe { libc::fsync(self.fd.as_raw_fd()) })?;
        Ok(())
    }
}

fn fstat_fd(fd: libc::c_int) -> io::Result<Stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    cvt(unsafe { libc::fstat(fd, &mut st) })?;
    Ok(Stat::from_raw(&st))
}

/// Set permission bits and access/modify times through the open file handle.
pub fn set_mode_times(f: &File, mode: u32, src: Option<&Stat>) -> io::Result<()> {
    cvt(unsafe { libc::fchmod(f.as_raw_fd(), (mode & 0o777) as libc::mode_t) })?;
    if let Some(s) = src {
        let times = [
            libc::timespec {
                tv_sec: s.atime as libc::time_t,
                tv_nsec: s.atime_nsec as libc::c_long,
            },
            libc::timespec {
                tv_sec: s.mtime as libc::time_t,
                tv_nsec: s.mtime_nsec as libc::c_long,
            },
        ];
        cvt(unsafe { libc::futimens(f.as_raw_fd(), times.as_ptr()) })?;
    }
    Ok(())
}

/// Stream `src` into `dst`, then flush it to disk.
pub fn copy_data(src: &mut File, dst: &mut File) -> io::Result<u64> {
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        dst.write_all(&buf[..n])?;
        total += n as u64;
    }
    dst.sync_all()?;
    Ok(total)
}

/// Byte-for-byte equality of two open files.
pub fn same_bytes(a: &mut File, b: &mut File) -> io::Result<bool> {
    let mut ba = vec![0u8; 128 * 1024];
    let mut bb = vec![0u8; 128 * 1024];
    loop {
        let na = read_full(a, &mut ba)?;
        let nb = read_full(b, &mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

fn read_full(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match f.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(got)
}

/// `flock(LOCK_EX)`, optionally without waiting.
pub fn lock_file(f: &File, wait: bool) -> io::Result<()> {
    let op = if wait {
        libc::LOCK_EX
    } else {
        libc::LOCK_EX | libc::LOCK_NB
    };
    cvt(unsafe { libc::flock(f.as_raw_fd(), op) })?;
    Ok(())
}

/// Device id and free bytes of the nearest existing folder at or above `path`.
pub fn volume_of(path: &Path) -> io::Result<(u64, u64)> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        match Dir::open(p) {
            Ok(d) => return Ok((d.fstat()?.dev, d.avail_bytes()?)),
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT) | Some(libc::ENOTDIR)) => {
                cur = p.parent();
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "no existing folder"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs as unix_fs;

    #[test]
    fn sub_refuses_symlinked_folder_and_entries_lists_names() {
        let tmp = std::env::temp_dir().join(format!("nfua-restore-fs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("real/inner")).unwrap();
        fs::write(tmp.join("real/a.txt"), "a").unwrap();
        unix_fs::symlink(tmp.join("real"), tmp.join("link")).unwrap();
        let root = Dir::open(&tmp).unwrap();
        let e = root.sub(OsStr::new("link")).err().unwrap();
        assert!(is_link_or_notdir(&e), "{e}");
        let real = root.sub(OsStr::new("real")).unwrap();
        let mut names = real.entries().unwrap();
        names.sort();
        assert_eq!(names, vec![OsString::from("a.txt"), OsString::from("inner")]);
        assert!(real.open_read(OsStr::new("inner")).is_err());
        assert!(root.stat(OsStr::new("link")).unwrap().unwrap().is_symlink());
        assert!(root.stat(OsStr::new("nope")).unwrap().is_none());
        assert!(root.sub(OsStr::new("..")).is_err());
        assert!(root.avail_bytes().unwrap() > 0);
        let _ = fs::remove_dir_all(&tmp);
    }
}
