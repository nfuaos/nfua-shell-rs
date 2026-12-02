//! Real Linux `inotify` active-directory watcher with 150ms debounce.
//!
//! Watches the active Explorer tab's local directory using `inotify_init1(IN_NONBLOCK | IN_CLOEXEC)`
//! so the event loop can include its raw fd directly in `poll(2)` with zero idle CPU.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DIR_WATCH_MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_CLOSE_WRITE
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

/// Watches a single active local directory via Linux `inotify` and debounces bursts.
pub struct DirWatcher {
    fd: OwnedFd,
    wd: Option<i32>,
    watched_dir: Option<PathBuf>,
    dirty_since: Option<Instant>,
}

impl DirWatcher {
    pub fn new() -> io::Result<Self> {
        // SAFETY: `inotify_init1` with valid flags returns a new fd or -1.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a valid newly created file descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok(Self {
            fd,
            wd: None,
            watched_dir: None,
            dirty_since: None,
        })
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Update the watched directory. No-op if `dir` matches the currently watched directory.
    pub fn watch(&mut self, dir: Option<&Path>) {
        let normalized = dir.and_then(|p| {
            if !p.is_dir()
                || p.starts_with("/proc")
                || p.starts_with("/sys")
                || p.starts_with("/dev")
            {
                None
            } else {
                Some(p.to_path_buf())
            }
        });
        if self.watched_dir == normalized {
            return;
        }
        if let Some(old_wd) = self.wd.take() {
            // SAFETY: `self.fd` is open and `old_wd` was registered on it.
            unsafe {
                libc::inotify_rm_watch(self.fd.as_raw_fd(), old_wd);
            }
        }
        self.watched_dir = None;
        self.dirty_since = None;
        // Drain any stale events belonging to the previous watch descriptor.
        self.drain_raw_events();

        if let Some(target) = normalized {
            if let Ok(c_dir) = CString::new(target.as_os_str().as_bytes()) {
                // SAFETY: `self.fd` is open and `c_dir` is a valid NUL-terminated path.
                let wd = unsafe {
                    libc::inotify_add_watch(self.fd.as_raw_fd(), c_dir.as_ptr(), DIR_WATCH_MASK)
                };
                if wd >= 0 {
                    self.wd = Some(wd);
                    self.watched_dir = Some(target);
                }
            }
        }
    }

    fn drain_raw_events(&self) -> (bool, bool) {
        let mut saw_change = false;
        let mut need_rearm = false;
        let mut buf = [0u8; 8192];
        let hdr_size = std::mem::size_of::<libc::inotify_event>();

        loop {
            // SAFETY: `self.fd` is valid and `buf` is valid writable memory.
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            let total = n as usize;
            let mut offset = 0usize;
            while offset + hdr_size <= total {
                // SAFETY: Reading aligned/unaligned `inotify_event` header from kernel buffer.
                let ev: libc::inotify_event =
                    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast()) };
                let name_len = ev.len as usize;
                offset = (offset + hdr_size + name_len).min(total);
                if Some(ev.wd) == self.wd {
                    if ev.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED) != 0 {
                        need_rearm = true;
                    }
                    saw_change = true;
                }
            }
        }
        (saw_change, need_rearm)
    }

    /// Read any pending kernel events and mark the watched directory dirty for debouncing.
    pub fn poll_events(&mut self) {
        if self.wd.is_none() {
            return;
        }
        let (saw_change, need_rearm) = self.drain_raw_events();
        if saw_change {
            self.dirty_since = Some(Instant::now());
        }
        if need_rearm {
            if let Some(dir) = self.watched_dir.clone() {
                self.watched_dir = None;
                self.wd = None;
                self.watch(Some(&dir));
                self.dirty_since = Some(Instant::now());
            }
        }
    }

    /// Returns `true` if a debounced reload is waiting to fire.
    pub fn has_pending_debounce(&self) -> bool {
        self.dirty_since.is_some()
    }

    /// Returns `true` once `debounce` has elapsed since the last filesystem event.
    pub fn take_debounced(&mut self, debounce: Duration) -> bool {
        if let Some(ts) = self.dirty_since {
            if ts.elapsed() >= debounce {
                self.dirty_since = None;
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn test_dir_watcher_detects_create_and_debounces() {
        let dir = std::env::temp_dir().join(format!(
            "nfua-explorer-dirwatch-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut watcher = DirWatcher::new().unwrap();
        watcher.watch(Some(&dir));
        watcher.poll_events();
        assert!(!watcher.has_pending_debounce());

        fs::write(dir.join("hello.txt"), b"hi").unwrap();
        watcher.poll_events();
        assert!(watcher.has_pending_debounce());
        assert!(!watcher.take_debounced(Duration::from_secs(10)));
        assert!(watcher.take_debounced(Duration::from_millis(0)));
        assert!(!watcher.has_pending_debounce());

        let _ = fs::remove_dir_all(&dir);
    }
}
