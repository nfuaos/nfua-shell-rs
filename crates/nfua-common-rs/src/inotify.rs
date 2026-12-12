//! Lightweight pure-`libc` Linux `inotify` directory watcher for `poll(2)` loops.
//!
//! Watches one or more directories for specific file names (handling atomic
//! temp+rename writes via `IN_MOVED_TO | IN_CLOSE_WRITE | IN_CREATE | IN_DELETE`),
//! with zero threads and zero idle wakeups.

use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;

const WATCH_MASK: u32 = libc::IN_CLOSE_WRITE
    | libc::IN_MOVED_TO
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

/// Watches a set of target file paths via their parent directories using Linux `inotify`.
pub struct FileWatcher {
    fd: OwnedFd,
    /// Watch descriptor -> (directory path, watched file names in that dir).
    watches: HashMap<i32, (PathBuf, Vec<String>)>,
    /// Original target paths for re-arming if a directory is recreated/moved.
    targets: Vec<PathBuf>,
}

impl FileWatcher {
    /// Create a new non-blocking `inotify` watcher for the given target file paths.
    pub fn new(paths: &[PathBuf]) -> io::Result<Self> {
        // SAFETY: `inotify_init1` with valid flags returns a new fd or -1.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a valid newly created fd.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut watcher = Self {
            fd,
            watches: HashMap::new(),
            targets: paths.to_vec(),
        };
        watcher.arm_all();
        Ok(watcher)
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// (Re-)register watches for every target's parent directory.
    ///
    /// Directories that are still in place keep their watch descriptor, so calling this again
    /// queues no events and loses none.
    pub fn arm_all(&mut self) {
        let mut by_dir: HashMap<PathBuf, Vec<String>> = HashMap::new();
        for p in &self.targets {
            let Some(parent) = p.parent() else {
                continue;
            };
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            by_dir
                .entry(parent.to_path_buf())
                .or_default()
                .push(name.to_string());
        }

        let old = std::mem::take(&mut self.watches);
        for (dir, names) in by_dir {
            let _ = fs::create_dir_all(&dir);
            let Ok(c_dir) = CString::new(dir.as_os_str().as_bytes()) else {
                continue;
            };
            // SAFETY: `fd` is open and `c_dir` is a valid NUL-terminated path.
            let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c_dir.as_ptr(), WATCH_MASK) };
            if wd >= 0 {
                self.watches.insert(wd, (dir, names));
            }
        }

        // Only now drop the watches nothing uses any more. The kernel answers each removal with
        // `IN_IGNORED`, which `drain_changes` skips because the descriptor is unknown by then.
        for wd in old.into_keys().filter(|wd| !self.watches.contains_key(wd)) {
            // SAFETY: `fd` is open; a descriptor the kernel already dropped only yields `EINVAL`.
            unsafe {
                libc::inotify_rm_watch(self.fd.as_raw_fd(), wd);
            }
        }
    }

    /// Drain all queued `inotify` events and return the list of watched target paths
    /// that changed (or directory-level hits).
    pub fn drain_changes(&mut self) -> Vec<PathBuf> {
        let mut changed = Vec::new();
        let mut need_rearm = false;
        let mut buf = [0u8; 8192];

        loop {
            // SAFETY: `fd` is valid and `buf` is valid writable memory.
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            let total = n as usize;
            let mut offset = 0usize;
            let hdr_size = std::mem::size_of::<libc::inotify_event>();
            while offset + hdr_size <= total {
                // SAFETY: Reading aligned/unaligned `inotify_event` header from kernel buffer.
                let ev: libc::inotify_event =
                    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast()) };
                let name_len = ev.len as usize;
                let name_start = offset + hdr_size;
                let name_end = (name_start + name_len).min(total);
                offset = name_end;

                // Late events of a watch that was already replaced, above all the `IN_IGNORED` of
                // our own `inotify_rm_watch`: re-arming for those would never end.
                let Some((dir, names)) = self.watches.get(&ev.wd) else {
                    continue;
                };

                if ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED) != 0 {
                    need_rearm = true;
                    for full in names.iter().map(|nm| dir.join(nm)) {
                        if !changed.contains(&full) {
                            changed.push(full);
                        }
                    }
                } else {
                    let raw_name = &buf[name_start..name_end];
                    let trimmed = raw_name
                        .split(|&b| b == 0)
                        .next()
                        .unwrap_or(&[]);
                    let ev_name = String::from_utf8_lossy(trimmed);
                    if names.iter().any(|wanted| wanted == ev_name.as_ref()) {
                        let full = dir.join(ev_name.as_ref());
                        if !changed.contains(&full) {
                            changed.push(full);
                        }
                    }
                }
            }
        }

        if need_rearm {
            self.arm_all();
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn test_inotify_detects_atomic_rename_and_write() {
        let dir = std::env::temp_dir().join(format!(
            "nfua-rust-lab-inotify-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("theme.json");
        let ignored = dir.join("other.txt");

        let mut watcher = FileWatcher::new(std::slice::from_ref(&target)).unwrap();

        // Unrelated file should not trigger target.
        fs::write(&ignored, "hi").unwrap();
        assert!(watcher.drain_changes().is_empty());

        // Atomic write via temp + rename triggers IN_MOVED_TO on target.
        let tmp = dir.join(".theme.tmp");
        fs::write(&tmp, r#"{"shell":"light"}"#).unwrap();
        fs::rename(&tmp, &target).unwrap();

        let hits = watcher.drain_changes();
        assert_eq!(hits, vec![target]);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Scratch folder removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("nfua-inotify-swap-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn readable(w: &FileWatcher) -> bool {
        let mut p = libc::pollfd { fd: w.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&mut p, 1, 20) > 0 }
    }

    /// Drain like a `poll(2)` loop does and return everything reported until the queue is quiet.
    fn settle(w: &mut FileWatcher) -> Vec<PathBuf> {
        let mut seen = Vec::new();
        for _ in 0..20 {
            if !readable(w) {
                return seen;
            }
            seen.extend(w.drain_changes());
        }
        panic!("the watcher keeps waking itself up");
    }

    #[test]
    fn test_replaced_directory_does_not_loop() {
        let base = Scratch::new();
        let (a, b) = (base.0.join("a"), base.0.join("b"));
        let (ta, tb) = (a.join("x.json"), b.join("y.json"));
        let mut w = FileWatcher::new(&[ta.clone(), tb.clone()]).unwrap();

        for round in 0..3 {
            // Another folder takes the place of the watched one.
            let fresh = base.0.join("fresh");
            fs::create_dir(&fresh).unwrap();
            fs::rename(&a, base.0.join(format!("old{round}"))).unwrap();
            fs::rename(&fresh, &a).unwrap();
            assert_eq!(settle(&mut w), std::slice::from_ref(&ta), "round {round}");

            // The new folder is watched, the one moved away is not.
            fs::write(base.0.join(format!("old{round}/x.json")), "{}").unwrap();
            assert!(settle(&mut w).is_empty());
            fs::write(&ta, "{}").unwrap();
            assert!(settle(&mut w).contains(&ta));
        }

        // Deleted: the kernel drops the watch itself and reports it.
        fs::remove_dir_all(&a).unwrap();
        assert!(settle(&mut w).contains(&ta));
        fs::write(&ta, "{}").unwrap();
        assert!(settle(&mut w).contains(&ta));

        fs::write(&tb, "{}").unwrap();
        assert!(settle(&mut w).contains(&tb));
    }

    #[test]
    fn test_rearm_keeps_healthy_watches_and_their_queued_events() {
        let base = Scratch::new();
        let (ta, tb) = (base.0.join("a/x.json"), base.0.join("b/y.json"));
        let mut w = FileWatcher::new(&[ta, tb.clone()]).unwrap();
        fs::write(&tb, "{}").unwrap();
        w.arm_all();
        assert_eq!(settle(&mut w), [tb]);
    }
}
