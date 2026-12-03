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
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // Both pointers are valid for the whole call; a failure leaves the zeroed value.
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

/// Take a lock file, waiting at most `wait`. The lock lives as long as the file; `None` = someone else
/// has it.
pub fn lock(path: &Path, wait: Duration) -> io::Result<Option<File>> {
    let f = OpenOptions::new().append(true).create(true).mode(0o644).custom_flags(libc::O_NOFOLLOW).open(path)?;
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

fn set_content(path: &Path, content: Option<&[u8]>) -> io::Result<()> {
    match content {
        Some(d) => write_atomic(path, d, 0o644),
        None => match fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => path.parent().map(fsync_dir).unwrap_or(Ok(())),
        },
    }
}

/// The files of one change, with what they held before.
pub struct Applied {
    old: Vec<(PathBuf, Option<Vec<u8>>)>,
}

impl Applied {
    /// Put every file back; returns the problems (empty = everything is as before).
    pub fn rollback(&self) -> Vec<String> {
        self.old
            .iter()
            .rev()
            .filter_map(|(p, c)| {
                set_content(p, c.as_deref()).err().map(|e| format!("{}: {e}", p.display()))
            })
            .collect()
    }
}

/// Write all files or none.
pub fn apply(changes: &[Change]) -> Result<Applied> {
    let mut done = Applied { old: Vec::new() };
    for c in changes {
        let before = match fs::read(&c.path) {
            Ok(b) => Some(b),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(undo(&done, format!("{}: {e}", c.path.display()))),
        };
        done.old.push((c.path.clone(), before));
        if let Err(e) = set_content(&c.path, c.content.as_deref()) {
            return Err(undo(&done, format!("{} was not written: {e}", c.path.display())));
        }
    }
    Ok(done)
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
    for f in files {
        match fs::read(f) {
            Ok(data) => {
                let name = f.file_name().unwrap_or_default();
                let mode = fs::metadata(f).map(|m| m.permissions().mode() & 0o777).unwrap_or(0o600);
                write_atomic(&dest.join(name), &data, mode).map_err(fail)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(fail(e)),
        }
    }
    let mut all = list_backups(state, kind);
    while all.len() > KEEP_BACKUPS {
        let _ = fs::remove_dir_all(dir.join(all.remove(0)));
    }
    Ok(stamp)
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
