//! Atomic file writes (temp file + fsync + rename + directory fsync), timestamped backups and
//! all-or-nothing multi-file changes.

use crate::error::{HelperError, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static SEQ: AtomicU32 = AtomicU32::new(0);

/// Newest backups kept per kind.
const KEEP_BACKUPS: usize = 20;

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Seconds since 1970 with fractions, as the restore point index keeps them.
pub fn unix_now_f64() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// `(date, time)` in local time: `("2026-01-31", "23:59:58")`.
pub fn local_time(secs: u64) -> (String, String) {
    let t = secs as libc::time_t;
    // SAFETY: an all-zero value is valid for this plain C struct.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the whole call; a failure leaves the zeroed value.
    unsafe { libc::localtime_r(&t, &mut tm) };
    (
        format!("{:04}-{:02}-{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday),
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec),
    )
}

/// `20260131-235958`, the form restore points and backups are named with.
pub fn local_stamp(secs: u64) -> String {
    let (d, t) = local_time(secs);
    format!("{}-{}", d.replace('-', ""), t.replace(':', ""))
}

fn fsync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Create a folder readable by everyone (clients read parts of the state), never following a link.
pub fn ensure_dir(dir: &Path, mode: u32) -> io::Result<()> {
    if !dir.exists() {
        fs::DirBuilder::new().recursive(true).mode(mode).create(dir)?;
    }
    if !fs::symlink_metadata(dir)?.file_type().is_dir() {
        return Err(io::Error::other(format!("{} is not a real folder", dir.display())));
    }
    Ok(())
}

/// Ensure a real (non-symlink) directory exists with `0o700` permissions (and root ownership when
/// running as root), tightening permissions on an existing directory if needed.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if !dir.exists() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    let meta = f.metadata()?;
    // SAFETY: `geteuid` has no preconditions.
    if unsafe { libc::geteuid() } == 0 && (meta.uid() != 0 || meta.gid() != 0) {
        std::os::unix::fs::fchown(&f, Some(0), Some(0))?;
    }
    if meta.permissions().mode() & 0o7777 != 0o700 {
        f.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Take a lock file, waiting at most `wait`. The lock lives as long as the file; `None` = someone else
/// has it.
pub fn lock(path: &Path, wait: Duration) -> io::Result<Option<File>> {
    let f = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    let end = Instant::now() + wait;
    loop {
        match f.try_lock() {
            Ok(()) => return Ok(Some(f)),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

/// Captured file permissions and ownership for exact rollback/restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileMeta {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

impl FileMeta {
    pub fn from_metadata(m: &fs::Metadata) -> Self {
        Self { mode: m.permissions().mode() & 0o7777, uid: m.uid(), gid: m.gid() }
    }
}

/// Replace `path` in one step with explicit mode and ownership applied before atomic rename.
pub fn write_atomic_with_meta(path: &Path, data: &[u8], meta: FileMeta) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::other("no parent folder"))?;
    match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => {}
        Ok(_) => return Err(io::Error::other(format!("{} is not a regular file", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    };
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(
        ".{name}.nfua-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let res = (|| {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(data)?;
        let me = f.metadata()?;
        if (me.uid(), me.gid()) != (meta.uid, meta.gid) {
            std::os::unix::fs::fchown(&f, Some(meta.uid), Some(meta.gid))?;
        }
        f.set_permissions(fs::Permissions::from_mode(meta.mode & 0o7777))?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        fsync_dir(dir)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Replace `path` in one step. An existing file keeps its mode and owner; links are refused, so a
/// planted link can never redirect a root write.
pub fn write_atomic(path: &Path, data: &[u8], default_mode: u32) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::other("no parent folder"))?;
    let old = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Some(m),
        Ok(_) => return Err(io::Error::other(format!("{} is not a regular file", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(
        ".{name}.nfua-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let res = (|| {
        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(data)?;
        if let Some(m) = &old {
            let me = f.metadata()?;
            if (me.uid(), me.gid()) != (m.uid(), m.gid()) {
                std::os::unix::fs::fchown(&f, Some(m.uid()), Some(m.gid()))?;
            }
        }
        let mode = old.as_ref().map(|m| m.permissions().mode() & 0o7777).unwrap_or(default_mode);
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        fsync_dir(dir)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// New content of one file; `None` removes it.
#[derive(Debug, Clone)]
pub struct Change {
    pub path: PathBuf,
    pub content: Option<Vec<u8>>,
}

impl Change {
    pub fn write(path: PathBuf, text: impl Into<Vec<u8>>) -> Self {
        Self { path, content: Some(text.into()) }
    }
}

fn set_content(path: &Path, content: Option<&[u8]>, meta: Option<FileMeta>) -> io::Result<()> {
    match content {
        Some(d) => match meta {
            Some(m) => write_atomic_with_meta(path, d, m),
            None => write_atomic(path, d, 0o644),
        },
        None => match fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => path.parent().map(fsync_dir).unwrap_or(Ok(())),
        },
    }
}

/// One file of a change and what it held before (`None`: it did not exist).
type PriorFile = (PathBuf, Option<(Vec<u8>, FileMeta)>);

/// The files of one change, with what they held before (content + mode/uid/gid).
pub struct Applied {
    old: Vec<PriorFile>,
}

impl Applied {
    /// Put every file back with its original mode and ownership; returns the problems.
    pub fn rollback(&self) -> Vec<String> {
        self.old
            .iter()
            .rev()
            .filter_map(|(p, prev)| {
                let (content, meta) = match prev {
                    Some((bytes, m)) => (Some(bytes.as_slice()), Some(*m)),
                    None => (None, None),
                };
                set_content(p, content, meta).err().map(|e| format!("{}: {e}", p.display()))
            })
            .collect()
    }
}

/// Write all files or none, optionally applying explicit file mode/ownership before atomic rename.
pub fn apply_with_meta(changes: &[(Change, Option<FileMeta>)]) -> Result<Applied> {
    let mut done = Applied { old: Vec::new() };
    for (c, meta) in changes {
        let before = match fs::symlink_metadata(&c.path) {
            Ok(m) if m.file_type().is_file() => {
                let meta = FileMeta::from_metadata(&m);
                let b = match fs::read(&c.path) {
                    Ok(b) => b,
                    Err(e) => return Err(undo(&done, format!("{}: {e}", c.path.display()))),
                };
                Some((b, meta))
            }
            Ok(_) => return Err(undo(&done, format!("{} is not a regular file", c.path.display()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(undo(&done, format!("{}: {e}", c.path.display()))),
        };
        done.old.push((c.path.clone(), before));
        if let Err(e) = set_content(&c.path, c.content.as_deref(), *meta) {
            return Err(undo(&done, format!("{} was not written: {e}", c.path.display())));
        }
    }
    Ok(done)
}

/// Write all files or none.
pub fn apply(changes: &[Change]) -> Result<Applied> {
    let pairs: Vec<(Change, Option<FileMeta>)> = changes.iter().cloned().map(|c| (c, None)).collect();
    apply_with_meta(&pairs)
}

/// Roll back and describe the outcome honestly.
pub fn undo(done: &Applied, why: String) -> HelperError {
    let bad = done.rollback();
    if bad.is_empty() {
        HelperError::failed(format!("{why}. Nothing was changed (the old files are back)."))
    } else {
        HelperError::failed(format!("{why}. Putting the old files back also failed: {}", bad.join("; ")))
    }
}

/// Copy `files` to `<state>/backups/<kind>/<stamp>/` and return the stamp.
pub fn backup(state: &Path, kind: &str, files: &[PathBuf]) -> Result<String> {
    let fail = |e: io::Error| HelperError::failed(format!("the backup could not be made: {e}"));
    let dir = state.join("backups").join(kind);
    ensure_dir(state, 0o755).map_err(fail)?;
    ensure_dir(&dir, 0o755).map_err(fail)?;
    let base = unix_now();
    let mut n = 0u32;
    let (stamp, dest) = loop {
        let stamp = format!("{base}-{n:03}");
        let dest = dir.join(&stamp);
        match fs::DirBuilder::new().mode(0o755).create(&dest) {
            Ok(()) => break (stamp, dest),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < 999 => n += 1,
            Err(e) => return Err(fail(e)),
        }
    };
    let mut meta_map = serde_json::Map::new();
    for f in files {
        match fs::read(f) {
            Ok(data) => {
                let name = f.file_name().unwrap_or_default();
                let fm = fs::symlink_metadata(f).map(|m| FileMeta::from_metadata(&m)).ok();
                let mode = fm.map(|m| m.mode & 0o777).unwrap_or(0o600);
                write_atomic(&dest.join(name), &data, mode).map_err(fail)?;
                if let (Some(n), Some(fm)) = (name.to_str(), fm) {
                    meta_map.insert(
                        n.to_string(),
                        serde_json::json!({"mode": fm.mode, "uid": fm.uid, "gid": fm.gid}),
                    );
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(fail(e)),
        }
    }
    if !meta_map.is_empty() {
        let text = serde_json::Value::Object(meta_map).to_string();
        write_atomic(&dest.join(".meta.json"), text.as_bytes(), 0o600).map_err(fail)?;
    }
    let mut all = list_backups(state, kind);
    while all.len() > KEEP_BACKUPS {
        let _ = fs::remove_dir_all(dir.join(all.remove(0)));
    }
    Ok(stamp)
}

/// Read captured original mode/uid/gid for a file inside a backup directory, falling back to the
/// backup copy's own metadata when `.meta.json` is absent.
pub fn read_backup_meta(backup_dir: &Path, filename: &str) -> Option<FileMeta> {
    if let Ok(raw) = fs::read_to_string(backup_dir.join(".meta.json")) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(obj) = v.get(filename).and_then(serde_json::Value::as_object) {
                if let (Some(mode), Some(uid), Some(gid)) = (
                    obj.get("mode").and_then(|x| x.as_u64()).map(|x| x as u32),
                    obj.get("uid").and_then(|x| x.as_u64()).map(|x| x as u32),
                    obj.get("gid").and_then(|x| x.as_u64()).map(|x| x as u32),
                ) {
                    return Some(FileMeta { mode: mode & 0o7777, uid, gid });
                }
            }
        }
    }
    fs::symlink_metadata(backup_dir.join(filename))
        .ok()
        .filter(|m| m.file_type().is_file())
        .map(|m| FileMeta::from_metadata(&m))
}

/// Backup stamps of one kind, oldest first.
pub fn list_backups(state: &Path, kind: &str) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(state.join("backups").join(kind))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    v.sort();
    v
}

/// Write to an existing kernel attribute file. Never creates a file.
pub fn write_attr(path: &Path, value: &str) -> io::Result<()> {
    let mut f = OpenOptions::new().write(true).truncate(true).open(path)?;
    f.write_all(value.as_bytes())
}

/// Another open file holds an fcntl lock on `path` (the package manager's lock files). A file that
/// cannot be opened holds no lock.
pub fn lock_held(path: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(f) = fs::OpenOptions::new().read(true).open(path) else { return false };
    // SAFETY: an all-zero `flock` is a valid value of this plain C struct.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    fl.l_whence = libc::SEEK_SET as libc::c_short;
    // SAFETY: a valid descriptor and lock description for the call.
    let rc = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_OFD_GETLK, &mut fl) };
    rc == 0 && fl.l_type != libc::F_UNLCK as libc::c_short
}

/// The package manager's own locks, in the order apt takes them. Held = no apt, dpkg or package
/// tool can start until they are dropped (open file description locks conflict with the POSIX
/// record locks apt and dpkg use).
pub const PACKAGE_LOCKS: &[&str] =
    &["/var/lib/dpkg/lock-frontend", "/var/lib/dpkg/lock", "/var/cache/apt/archives/lock", "/var/lib/apt/lists/lock"];

/// apt's and dpkg's locks, held until dropped.
pub struct PackageLocks(#[allow(dead_code, reason = "holds the locks until they are closed")] Vec<fs::File>);

impl PackageLocks {
    /// Take every lock at once, without waiting. `Err` = a package manager is at work, or a lock
    /// could not be taken at all (fail closed: never "probably idle").
    pub fn take(cfg: &crate::Config) -> std::result::Result<Self, String> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let mut held = Vec::new();
        for l in PACKAGE_LOCKS {
            let path = cfg.path(l);
            if let Some(dir) = path.parent().filter(|d| !d.is_dir()) {
                ensure_dir(dir, 0o755).map_err(|e| format!("{}: {e}", dir.display()))?;
            }
            let f = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .mode(0o640)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            // SAFETY: an all-zero `flock` is a valid value of this plain C struct.
            let mut fl: libc::flock = unsafe { std::mem::zeroed() };
            fl.l_type = libc::F_WRLCK as libc::c_short;
            fl.l_whence = libc::SEEK_SET as libc::c_short;
            // SAFETY: a valid descriptor and lock description for the call.
            if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_OFD_SETLK, &mut fl) } != 0 {
                let e = std::io::Error::last_os_error();
                return Err(match e.raw_os_error() {
                    Some(libc::EAGAIN | libc::EACCES) => "the package manager is at work".to_string(),
                    _ => format!("{}: {e}", path.display()),
                });
            }
            held.push(f);
        }
        Ok(Self(held))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::temp_root;

    #[test]
    fn rollback_restores_deleted_file_mode() {
        let r = temp_root("store-meta");
        let p = r.path("/etc/secret.conf");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        write_atomic(&p, b"original", 0o600).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o7777, 0o600);
        let done = apply(&[Change { path: p.clone(), content: None }]).unwrap();
        assert!(!p.exists());
        assert!(done.rollback().is_empty());
        assert_eq!(fs::read(&p).unwrap(), b"original");
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o7777, 0o600);
    }

    #[test]
    fn ensure_private_dir_tightens_existing_dir() {
        let r = temp_root("store-priv");
        let d = r.path("/run/nfua-restore");
        fs::create_dir_all(&d).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&d).unwrap();
        assert_eq!(fs::metadata(&d).unwrap().permissions().mode() & 0o7777, 0o700);
    }
}
