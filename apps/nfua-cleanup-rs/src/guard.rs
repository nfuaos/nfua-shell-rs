//! The single safety guard (`Fence`) every category deletes through.
//!
//! Direct 1:1 port of `nfua_cleanup/guard.py`:
//! - Roots must be absolute, normalised, existing real folders (no symlink in path,
//!   never `/`, never `$HOME` or above it, under `$HOME` only in hidden folders
//!   like `.cache/...` or `.local/...`, never a system top-level folder, never
//!   protected, never holding `.git`).
//! - Paths must be absolute, normalised, and strictly inside one root.
//! - Every removal walks down from the root with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`
//!   at every step, verifying `st_dev` matches the root on every directory and file.
//! - Symlinks are removed ONLY when their resolved target stays strictly inside the same root.
//! - Directories are removed ONLY when empty, never the root itself.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const SYSTEM_TOPS: &[&str] = &[
    "/", "/bin", "/boot", "/dev", "/etc", "/home", "/lib", "/lib32", "/lib64", "/media", "/mnt",
    "/opt", "/proc", "/root", "/run", "/sbin", "/srv", "/sys", "/usr", "/var", "/snap",
];

#[derive(Debug, Clone)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

#[derive(Debug)]
pub enum GuardError {
    Refused(Refused),
    Io(io::Error),
}

impl fmt::Display for GuardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(r) => f.write_str(&r.0),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<Refused> for GuardError {
    fn from(r: Refused) -> Self {
        Self::Refused(r)
    }
}

impl From<io::Error> for GuardError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// POSIX `os.path.normpath` equivalent (preserves leading single `/`, collapses `//`, `.`, `..`).
pub fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let initial_slashes = if path.starts_with('/') {
        if path.starts_with("//") && !path.starts_with("///") {
            2
        } else {
            1
        }
    } else {
        0
    };
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".." {
            if let Some(&last) = parts.last() {
                if last != ".." {
                    parts.pop();
                    continue;
                }
            }
            if initial_slashes == 0 {
                parts.push("..");
            }
        } else {
            parts.push(comp);
        }
    }
    let prefix = if initial_slashes == 2 {
        "//"
    } else if initial_slashes == 1 {
        "/"
    } else {
        ""
    };
    if parts.is_empty() {
        if initial_slashes > 0 {
            prefix.to_string()
        } else {
            ".".to_string()
        }
    } else {
        format!("{prefix}{}", parts.join("/"))
    }
}

/// True for an absolute path written in canonical normalized form (no `.`, `..`, `//`, trailing `/`, NUL).
pub fn normal(path: &str) -> bool {
    path.starts_with('/')
        && !path.contains('\0')
        && !path.starts_with("//")
        && normpath(path) == path
}

/// True when `path` equals `folder` or lies strictly below it (both normalized).
pub fn inside(path: &str, folder: &str) -> bool {
    if path == folder {
        return true;
    }
    let trimmed = folder.trim_end_matches('/');
    if trimmed.is_empty() {
        return path.starts_with('/');
    }
    path.len() > trimmed.len()
        && path.starts_with(trimmed)
        && path.as_bytes()[trimmed.len()] == b'/'
}

/// True when any existing prefix component of an absolute path is a symbolic link.
pub fn has_link(path: &str) -> bool {
    let mut cur = PathBuf::from("/");
    for part in path.split('/').filter(|p| !p.is_empty()) {
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(md) => {
                if md.file_type().is_symlink() {
                    return true;
                }
            }
            Err(_) => return false,
        }
    }
    false
}

/// Disk bytes allocated by a file (`st_blocks * 512`), matching `guard.allocated`.
pub fn allocated(md: &fs::Metadata) -> u64 {
    md.blocks().saturating_mul(512)
}

/// Disk bytes allocated from raw `libc::stat`.
pub fn allocated_stat(st: &libc::stat) -> u64 {
    if st.st_blocks >= 0 {
        (st.st_blocks as u64).saturating_mul(512)
    } else {
        st.st_size.max(0) as u64
    }
}

fn cstr_from_str(s: &str) -> Result<CString, Refused> {
    CString::new(s).map_err(|_| Refused(format!("invalid path with NUL: {s:?}")))
}

fn cstr_from_os(s: &OsStr) -> Result<CString, Refused> {
    CString::new(s.as_bytes()).map_err(|_| Refused("invalid name with NUL".to_string()))
}

struct OwnedFd(libc::c_int);

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

fn dir_flags() -> libc::c_int {
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
}

fn fstat_fd(fd: libc::c_int) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut st) };
    if rc == 0 {
        Ok(st)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn fstatat_nofollow(dirfd: libc::c_int, name: &CStr) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(dirfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc == 0 {
        Ok(st)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn readlinkat_str(dirfd: libc::c_int, name: &CStr) -> io::Result<String> {
    let mut buf = vec![0u8; 4096];
    let n = unsafe { libc::readlinkat(dirfd, name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(n as usize);
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Guarded root set for one cleanup category.
#[derive(Debug, Clone)]
pub struct Fence {
    pub home: Option<String>,
    pub system_root: String,
    pub protect: Vec<String>,
    pub roots: Vec<String>,
    pub dev: HashMap<String, u64>,
    pub mountpoints: HashSet<String>,
}

/// Unescape mountinfo octal (`\040`) and hex (`\x20`) escapes.
fn unescape_mountinfo(s: &str) -> String {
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

/// Read mount points from `<proc_dir>/self/mountinfo`.
pub fn mountpoints_from_proc(proc_dir: &str, system_root: &str) -> HashSet<String> {
    let path = Path::new(proc_dir).join("self").join("mountinfo");
    let Ok(text) = fs::read_to_string(path) else {
        return HashSet::new();
    };
    let sys_root = normpath(system_root);
    let mut out = HashSet::new();
    for line in text.lines() {
        let Some((left, _right)) = line.split_once(" - ") else {
            continue;
        };
        let lf: Vec<&str> = left.split_whitespace().collect();
        if lf.len() < 5 {
            continue;
        }
        let mp = normpath(&unescape_mountinfo(lf[4]));
        if !normal(&mp) || mp == "/" || mp == sys_root {
            continue;
        }
        out.insert(mp.clone());
        if sys_root != "/" && !mp.starts_with(&sys_root) {
            let trimmed = mp.trim_start_matches('/');
            if !trimmed.is_empty() {
                out.insert(normpath(&format!("{sys_root}/{trimmed}")));
            }
        }
    }
    out
}

impl Fence {
    #[allow(dead_code)]
    pub fn new(
        roots: &[String],
        home: Option<&str>,
        protect: &[String],
        system_root: &str,
    ) -> Result<Self, Refused> {
        let proc_dir = if normpath(system_root) == "/" {
            Some("/proc")
        } else {
            None
        };
        Self::new_with_proc(roots, home, protect, system_root, proc_dir)
    }

    pub fn new_with_proc(
        roots: &[String],
        home: Option<&str>,
        protect: &[String],
        system_root: &str,
        proc_dir: Option<&str>,
    ) -> Result<Self, Refused> {
        let mountpoints = proc_dir
            .map(|p| mountpoints_from_proc(p, system_root))
            .unwrap_or_default();
        let mut fence = Self {
            home: home.filter(|s| !s.is_empty()).map(normpath),
            system_root: normpath(system_root),
            protect: protect
                .iter()
                .filter(|p| !p.is_empty())
                .map(|p| normpath(p))
                .collect(),
            roots: Vec::new(),
            dev: HashMap::new(),
            mountpoints,
        };
        for r in roots {
            fence.add_root(r)?;
        }
        Ok(fence)
    }

    fn tops(&self) -> HashSet<String> {
        if self.system_root == "/" {
            SYSTEM_TOPS.iter().map(|s| (*s).to_string()).collect()
        } else {
            let mut set = HashSet::with_capacity(SYSTEM_TOPS.len());
            set.insert(self.system_root.clone());
            for t in SYSTEM_TOPS {
                if *t != "/" {
                    set.insert(format!("{}{}", self.system_root, t));
                }
            }
            set
        }
    }

    pub fn root_problem(&self, r: &str) -> Option<String> {
        if !normal(r) {
            return Some(format!("not an absolute, normalised path: {r:?}"));
        }
        if self.tops().contains(r) {
            return Some(format!("a system folder itself: {r}"));
        }
        if let Some(ref home) = self.home {
            if r == home || inside(home, r) {
                return Some(format!("the home folder or a folder above it: {r}"));
            }
            if inside(r, home) {
                let tail = r[home.len()..].trim_start_matches('/');
                let first = tail.split('/').next().unwrap_or("");
                if !first.starts_with('.') {
                    return Some(format!("a visible folder of the home ({first}): never cleaned"));
                }
            }
        }
        for p in &self.protect {
            if inside(r, p) || inside(p, r) {
                return Some(format!("protected: {p}"));
            }
        }
        if has_link(r) {
            return Some(format!("its path goes through a link: {r}"));
        }
        let md = match fs::symlink_metadata(r) {
            Ok(m) => m,
            Err(e) => return Some(format!("cannot be read: {e}")),
        };
        if !md.is_dir() {
            return Some(format!("not a folder: {r}"));
        }
        if fs::symlink_metadata(Path::new(r).join(".git")).is_ok() {
            return Some(format!("holds a git repository: {r}"));
        }
        None
    }

    fn add_root(&mut self, r: &str) -> Result<(), Refused> {
        if let Some(why) = self.root_problem(r) {
            return Err(Refused(why));
        }
        let md = fs::symlink_metadata(r).map_err(|e| Refused(format!("cannot be read: {e}")))?;
        self.roots.push(r.to_string());
        self.dev.insert(r.to_string(), md.dev());
        Ok(())
    }

    pub fn root_of(&self, path: &str) -> Result<String, Refused> {
        if !normal(path) {
            return Err(Refused(format!("not an absolute, normalised path: {path:?}")));
        }
        for p in &self.protect {
            if inside(path, p) {
                return Err(Refused(format!("protected: {p}")));
            }
        }
        for r in &self.roots {
            if path != r && inside(path, r) {
                return Ok(r.clone());
            }
        }
        Err(Refused(format!("outside this category's folders: {path}")))
    }

    pub fn link_stays(&self, path: &str) -> bool {
        let Ok(root) = self.root_of(path) else {
            return false;
        };
        let Ok(target) = fs::read_link(path) else {
            return false;
        };
        let parent = Path::new(path).parent().unwrap_or_else(|| Path::new("/"));
        let joined = parent.join(target);
        let full = normpath(&joined.to_string_lossy());
        inside(&full, &root) && full != root
    }

    #[cfg(test)]
    pub fn allows(&self, path: &str) -> bool {
        self.root_of(path).is_ok()
    }

    fn open_parent(&self, path: &str) -> Result<(OwnedFd, CString, String), GuardError> {
        let root = self.root_of(path)?;
        if self.mountpoints.contains(path) {
            return Err(Refused(format!("a mount point: {path}")).into());
        }
        let expected_dev = *self
            .dev
            .get(&root)
            .ok_or_else(|| Refused(format!("unknown root: {root}")))?;
        let rel = path[root.len()..].trim_matches('/');
        let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            return Err(Refused(format!("the root itself: {path}")).into());
        }

        let root_c = cstr_from_str(&root)?;
        let fd_raw = unsafe { libc::open(root_c.as_ptr(), dir_flags()) };
        if fd_raw < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut fd = OwnedFd(fd_raw);
        let st = fstat_fd(fd.0)?;
        if st.st_dev != expected_dev {
            return Err(Refused(format!("the root changed under the guard: {root}")).into());
        }

        let mut cur = root.clone();
        for part in &parts[..parts.len() - 1] {
            cur = format!("{}/{part}", cur.trim_end_matches('/'));
            if self.mountpoints.contains(&cur) {
                return Err(Refused(format!("a mount point on the way: {path}")).into());
            }
            let part_c = cstr_from_str(part)?;
            let nfd_raw = unsafe { libc::openat(fd.0, part_c.as_ptr(), dir_flags()) };
            if nfd_raw < 0 {
                let err = io::Error::last_os_error();
                if matches!(err.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) {
                    return Err(Refused(format!("a link or file on the way: {path}")).into());
                }
                return Err(err.into());
            }
            fd = OwnedFd(nfd_raw);
            let st2 = fstat_fd(fd.0)?;
            if st2.st_dev != expected_dev {
                return Err(Refused(format!("another file system on the way: {path}")).into());
            }
        }
        let last_c = cstr_from_os(OsStr::new(parts[parts.len() - 1]))?;
        Ok((fd, last_c, root))
    }

    fn link_ok(&self, fd: libc::c_int, name: &CStr, path: &str, root: &str) -> io::Result<bool> {
        let target = readlinkat_str(fd, name)?;
        let parent = Path::new(path).parent().unwrap_or_else(|| Path::new("/"));
        let full = normpath(&parent.join(target).to_string_lossy());
        Ok(inside(&full, root) && full != root)
    }

    /// Remove one file or in-root symlink. `keep(st) == true` leaves it untouched.
    /// Returns allocated bytes freed (0 if already gone or kept).
    pub fn remove_file<F>(&self, path: &str, keep: Option<F>) -> Result<u64, GuardError>
    where
        F: FnOnce(&libc::stat) -> bool,
    {
        let (fd, name, root) = self.open_parent(path)?;
        let expected_dev = self.dev[&root];
        let st = match fstatat_nofollow(fd.0, &name) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        let mode = st.st_mode & libc::S_IFMT;
        if mode == libc::S_IFDIR {
            return Err(Refused(format!("a folder, not a file: {path}")).into());
        }
        if st.st_dev != expected_dev {
            return Err(Refused(format!("another file system: {path}")).into());
        }
        if mode == libc::S_IFLNK && !self.link_ok(fd.0, &name, path, &root)? {
            return Err(
                Refused(format!("a link leading out of the category's folder: {path}")).into(),
            );
        }
        if let Some(keep_fn) = keep {
            if keep_fn(&st) {
                return Ok(0);
            }
        }
        let rc = unsafe { libc::unlinkat(fd.0, name.as_ptr(), 0) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::NotFound {
                return Ok(0);
            }
            return Err(err.into());
        }
        Ok(allocated_stat(&st))
    }

    /// Remove a directory strictly inside a root only if it is empty.
    pub fn remove_empty_dir<F>(&self, path: &str, keep: Option<F>) -> Result<bool, GuardError>
    where
        F: FnOnce(&libc::stat) -> bool,
    {
        let (fd, name, _root) = self.open_parent(path)?;
        let st = match fstatat_nofollow(fd.0, &name) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let mode = st.st_mode & libc::S_IFMT;
        if mode != libc::S_IFDIR {
            return Err(Refused(format!("not a folder: {path}")).into());
        }
        if let Some(keep_fn) = keep {
            if keep_fn(&st) {
                return Ok(false);
            }
        }
        let rc = unsafe { libc::unlinkat(fd.0, name.as_ptr(), libc::AT_REMOVEDIR) };
        if rc == 0 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if matches!(
            err.raw_os_error(),
            Some(libc::ENOTEMPTY) | Some(libc::EEXIST) | Some(libc::EBUSY) | Some(libc::ENOENT)
        ) {
            return Ok(false);
        }
        Err(err.into())
    }

    /// Walk a directory strictly under this Fence, respecting `st_dev` and mountpoints.
    pub fn walk(&self, top: &str) -> Vec<(String, Vec<String>, Vec<String>)> {
        let dev = self.roots.iter().find(|r| inside(top, r)).and_then(|r| self.dev.get(r).copied());
        walk_guarded(top, dev, &self.mountpoints)
    }

    /// All subdirectories under `top` plus `top` itself, respecting `st_dev` and mountpoints.
    pub fn all_dirs(&self, top: &str) -> Vec<String> {
        let dev = self.roots.iter().find(|r| inside(top, r)).and_then(|r| self.dev.get(r).copied());
        all_dirs_guarded(top, dev, &self.mountpoints)
    }

    /// Remove a file or entire directory tree strictly through the Fence.
    /// Returns `(bytes_freed, files_removed, problems)`.
    pub fn remove_tree(&self, path: &str) -> Result<(u64, u64, Vec<String>), Refused> {
        let root = self.root_of(path)?;
        if self.mountpoints.contains(path) {
            return Err(Refused(format!("a mount point: {path}")));
        }
        let expected_dev = self.dev[&root];
        let mut freed = 0u64;
        let mut count = 0u64;
        let mut problems = Vec::new();

        let md = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((0, 0, problems)),
            Err(e) => {
                problems.push(format!("{path}: {e}"));
                return Ok((0, 0, problems));
            }
        };

        if !md.is_dir() {
            match self.remove_file::<fn(&libc::stat) -> bool>(path, None) {
                Ok(r) => {
                    freed += r;
                    if r > 0 || fs::symlink_metadata(path).is_err() {
                        count += 1;
                    }
                }
                Err(e) => problems.push(format!("{path}: {e}")),
            }
            return Ok((freed, count, problems));
        }

        for (top, _dirs, files) in walk_guarded(path, Some(expected_dev), &self.mountpoints) {
            for f in files {
                let p = format!("{top}/{f}");
                match self.remove_file::<fn(&libc::stat) -> bool>(&p, None) {
                    Ok(r) => {
                        freed += r;
                        if r > 0 || fs::symlink_metadata(&p).is_err() {
                            count += 1;
                        }
                    }
                    Err(e) => problems.push(format!("{p}: {e}")),
                }
            }
        }

        let mut dirs = all_dirs_guarded(path, Some(expected_dev), &self.mountpoints);
        dirs.sort_by_key(|d| std::cmp::Reverse(d.len()));
        for d in dirs {
            if let Err(e) = self.remove_empty_dir::<fn(&libc::stat) -> bool>(&d, None) {
                problems.push(format!("{d}: {e}"));
            }
        }
        Ok((freed, count, problems))
    }
}

fn open_dir_nofollow(path: &str) -> io::Result<OwnedFd> {
    let c = cstr_from_str(path).map_err(|r| io::Error::new(io::ErrorKind::InvalidInput, r.0))?;
    let fd = unsafe { libc::open(c.as_ptr(), dir_flags()) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(OwnedFd(fd))
    }
}

/// Bottom-up directory walk opening every directory with `O_NOFOLLOW`, never crossing
/// `dev` or `mountpoints`. Returns `(dir_path, subdirs, files)`.
///
/// Entries whose names are not valid UTF-8 are skipped: the `&str` based Fence
/// could never address them again (a lossy `U+FFFD` copy names a different
/// file), so listing them only produced phantom sizes and phantom "removed"
/// counts. They are left untouched and their folder simply stays non-empty.
pub fn walk_guarded(
    top: &str,
    dev: Option<u64>,
    mountpoints: &HashSet<String>,
) -> Vec<(String, Vec<String>, Vec<String>)> {
    let top_norm = normpath(top);
    let mut stack = vec![top_norm.clone()];
    let mut out = Vec::new();
    while let Some(d) = stack.pop() {
        if d != top_norm && mountpoints.contains(&d) {
            continue;
        }
        let Ok(ofd) = open_dir_nofollow(&d) else {
            continue;
        };
        let Ok(dir_st) = fstat_fd(ofd.0) else {
            continue;
        };
        if let Some(expected) = dev {
            if dir_st.st_dev != expected {
                continue;
            }
        }
        let raw_fd = ofd.0;
        let dirp = unsafe { libc::fdopendir(raw_fd) };
        if dirp.is_null() {
            continue;
        }
        std::mem::forget(ofd);

        let mut dirs = Vec::new();
        let mut files = Vec::new();
        let dirfd = unsafe { libc::dirfd(dirp) };
        loop {
            let ent = unsafe { libc::readdir(dirp) };
            if ent.is_null() {
                break;
            }
            let c_name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) };
            let bytes = c_name.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            let Ok(name) = std::str::from_utf8(bytes) else {
                continue;
            };
            let p = format!("{}/{name}", d.trim_end_matches('/'));
            if mountpoints.contains(&p) {
                continue;
            }
            let Ok(st) = fstatat_nofollow(dirfd, c_name) else {
                continue;
            };
            if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR {
                if let Some(expected) = dev {
                    if st.st_dev != expected {
                        continue;
                    }
                }
                dirs.push(name.to_string());
                stack.push(p);
            } else {
                files.push(name.to_string());
            }
        }
        unsafe {
            libc::closedir(dirp);
        }
        out.push((d, dirs, files));
    }
    out.reverse();
    out
}

#[allow(dead_code)]
pub fn walk(top: &str, dev: Option<u64>) -> Vec<(String, Vec<String>, Vec<String>)> {
    walk_guarded(top, dev, &HashSet::new())
}

/// All subdirectories under `top` plus `top` itself, respecting `mountpoints`.
pub fn all_dirs_guarded(
    top: &str,
    dev: Option<u64>,
    mountpoints: &HashSet<String>,
) -> Vec<String> {
    let mut res: Vec<String> = walk_guarded(top, dev, mountpoints)
        .into_iter()
        .map(|(d, _, _)| d)
        .filter(|d| d != top)
        .collect();
    res.push(top.to_string());
    res
}

/// All subdirectories under `top` plus `top` itself.
#[allow(dead_code)]
pub fn all_dirs(top: &str, dev: Option<u64>) -> Vec<String> {
    all_dirs_guarded(top, dev, &HashSet::new())
}
