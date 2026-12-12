//! Crash-safe small state files written by the root daemon.
//!
//! A write goes to `<path>.tmp`, created fresh with `O_CREAT | O_EXCL | O_NOFOLLOW` (a planted
//! file or symlink under that name makes the open fail instead of being followed), then is
//! fsynced and renamed over `<path>`. `rename` replaces the name itself, never a symlink target.
//! A leftover temp from an interrupted write is unlinked first; `unlink` also removes a symlink
//! itself, not what it points to.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const O_NOFOLLOW: i32 = 0x20000;
const O_CLOEXEC: i32 = 0x80000;

fn tmp_path(path: &Path) -> PathBuf {
    let mut s: OsString = path.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}

/// Remove `path`; a missing file is success.
pub fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Read a state file without following a symlink, at most `max_bytes` (larger is an error).
pub fn read_bounded(path: &Path, max_bytes: u64) -> io::Result<String> {
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_CLOEXEC)
        .open(path)?;
    let mut text = String::new();
    f.take(max_bytes.saturating_add(1)).read_to_string(&mut text)?;
    if text.len() as u64 > max_bytes {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    Ok(text)
}

/// Atomically replace `path` with `body` (file mode `mode`). Any error leaves the old file.
pub fn write_atomic(path: &Path, body: &[u8], mode: u32) -> io::Result<()> {
    let tmp = tmp_path(path);
    remove(&tmp)?;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(O_NOFOLLOW | O_CLOEXEC)
        .open(&tmp)?;
    let res = f
        .set_permissions(fs::Permissions::from_mode(mode))
        .and_then(|()| f.write_all(body))
        .and_then(|()| f.sync_all())
        .and_then(|()| fs::rename(&tmp, path));
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
        return res;
    }
    // Make the rename itself durable (best effort; `/run` is tmpfs on a normal boot).
    if let Some(dir) = path.parent() {
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfs::FakeRoot;
    use std::os::unix::fs::symlink;

    #[test]
    fn writes_replaces_and_never_follows_a_planted_temp_symlink() {
        let root = FakeRoot::new("safe-write");
        let path = root.path("state.tsv");
        write_atomic(&path, b"one\n", 0o600).unwrap();
        assert_eq!(root.read("state.tsv"), "one\n");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);

        // A symlink planted under the temp name is removed, its target is never written.
        root.write("victim", "keep\n");
        symlink(root.path("victim"), root.path("state.tsv.tmp")).unwrap();
        write_atomic(&path, b"two\n", 0o644).unwrap();
        assert_eq!(root.read("state.tsv"), "two\n");
        assert_eq!(root.read("victim"), "keep\n");
        assert!(!root.exists("state.tsv.tmp"));
        assert_eq!(read_bounded(&path, 64).unwrap(), "two\n");
        assert!(read_bounded(&path, 2).is_err(), "over the size bound");
        symlink(&path, root.path("link.tsv")).unwrap();
        assert!(read_bounded(&root.path("link.tsv"), 64).is_err(), "symlink is not followed");

        // Missing directory: the write fails and reports it.
        assert!(write_atomic(&root.path("nowhere/state.tsv"), b"x", 0o600).is_err());
        remove(&path).unwrap();
        remove(&path).unwrap();
        assert!(!root.exists("state.tsv"));
    }
}
