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

pub type Stat = libc::stat;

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
        let fd = unsafe { libc::openat(self.fd(), n.as_ptr(), libc::O_RDONLY | DIR_FLAGS) };
        // A fresh descriptor that nothing else owns.
        if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(Dir(unsafe { File::from_raw_fd(fd) })) }
    }

    pub fn stat(&self) -> io::Result<Stat> {
        let mut st: Stat = unsafe { std::mem::zeroed() };
        check(unsafe { libc::fstat(self.fd(), &mut st) })?;
        Ok(st)
    }

    /// Never follows a link.
    pub fn stat_at(&self, name: &OsStr) -> io::Result<Stat> {
        let n = cname(name)?;
        let mut st: Stat = unsafe { std::mem::zeroed() };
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
        check(unsafe { libc::mkdirat(self.fd(), n.as_ptr(), mode) })
    }

    pub fn unlink(&self, name: &OsStr) -> io::Result<()> {
        let n = cname(name)?;
        check(unsafe { libc::unlinkat(self.fd(), n.as_ptr(), 0) })
    }

    pub fn rmdir(&self, name: &OsStr) -> io::Result<()> {
        let n = cname(name)?;
        check(unsafe { libc::unlinkat(self.fd(), n.as_ptr(), libc::AT_REMOVEDIR) })
    }

    /// Fails when the new name exists.
    pub fn rename_new(&self, name: &OsStr, to: &Dir, new: &OsStr) -> io::Result<()> {
        let (a, b) = (cname(name)?, cname(new)?);
        check(unsafe {
            libc::renameat2(self.fd(), a.as_ptr(), to.fd(), b.as_ptr(), libc::RENAME_NOREPLACE)
        })
    }

    /// Never follows a link.
    pub fn chown(&self, name: &OsStr, uid: u32, gid: u32) -> io::Result<()> {
        let n = cname(name)?;
        check(unsafe { libc::fchownat(self.fd(), n.as_ptr(), uid, gid, libc::AT_SYMLINK_NOFOLLOW) })
    }

    /// Follows links: only for entries that were just seen not to be one, in a folder no one else
    /// can write to.
    pub fn chmod(&self, name: &OsStr, mode: libc::mode_t) -> io::Result<()> {
        let n = cname(name)?;
        check(unsafe { libc::fchmodat(self.fd(), n.as_ptr(), mode, 0) })
    }

    /// Target of the link `name`.
    pub fn readlink(&self, name: &OsStr) -> io::Result<PathBuf> {
        cname(name)?;
        std::fs::read_link(self.proc_path().join(name))
    }

    /// Visit every entry below this folder: a folder first, then what is in it. Links are visited,
    /// never followed; other file systems are visited at their top only.
    pub fn walk(&self, visit: &mut dyn FnMut(&Dir, &OsStr, &Path, &Stat) -> io::Result<()>) -> io::Result<()> {
        let dev = self.stat()?.st_dev;
        self.walk_in(dev, Path::new(""), 0, visit)
    }

    fn walk_in(
        &self,
        dev: libc::dev_t,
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
            if is_dir(&st) && st.st_dev == dev {
                match self.sub(&n) {
                    Ok(d) => d.walk_in(dev, &path, depth + 1, visit)?,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(())
    }

    /// Remove `name` and everything in it, never through a link and never into another file system.
    /// Returns what could not be removed.
    pub fn remove_tree(&self, name: &OsStr) -> Vec<PathBuf> {
        let mut left = Vec::new();
        match self.stat_at(name) {
            Ok(st) => self.remove_in(name, st.st_dev, Path::new(""), 0, &mut left),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => left.push(name.into()),
        }
        left
    }

    fn remove_in(&self, name: &OsStr, dev: libc::dev_t, rel: &Path, depth: usize, left: &mut Vec<PathBuf>) {
        let path = rel.join(name);
        let before = left.len();
        let res = (|| {
            let st = self.stat_at(name)?;
            if !is_dir(&st) {
                return self.unlink(name);
            }
            if st.st_dev != dev || depth > MAX_DEPTH {
                return Err(io::Error::other("not entered"));
            }
            let d = self.sub(name)?;
            for n in d.names()? {
                d.remove_in(&n, dev, &path, depth + 1, left);
            }
            self.rmdir(name)
        })();
        match res {
            Err(e) if e.kind() != io::ErrorKind::NotFound && left.len() == before => left.push(path),
            _ => {}
        }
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
}
