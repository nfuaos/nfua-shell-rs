//! Event-driven wake-ups for the dialog and portal loops (zero idle polling).
//!
//! A [`Wake`] is a cloneable eventfd: background threads (thumbnails, paste jobs, portal
//! `Close`) call [`Wake::notify`], and the loop that owns it adds [`Wake::fd`] to its `poll()`
//! set and calls [`Wake::drain`] after waking. SIGTERM / SIGINT go through one process-wide
//! eventfd ([`signal_fd`]) that is never drained: once a stop is requested every loop exits.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;

/// Poll timeout used only when an eventfd could not be created (fd exhaustion).
pub const FALLBACK_POLL_MS: i32 = 30;

fn new_eventfd() -> Option<OwnedFd> {
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        None
    } else {
        Some(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn bump(fd: RawFd) {
    let one: u64 = 1;
    unsafe {
        libc::write(fd, (&one as *const u64).cast(), 8);
    }
}

#[derive(Clone, Debug)]
pub struct Wake(Option<Arc<OwnedFd>>);

impl Default for Wake {
    fn default() -> Self {
        Self::new()
    }
}

impl Wake {
    pub fn new() -> Self {
        Self(new_eventfd().map(Arc::new))
    }

    /// `-1` when the eventfd is missing (`poll()` ignores negative fds).
    pub fn fd(&self) -> RawFd {
        self.0.as_ref().map_or(-1, |f| f.as_raw_fd())
    }

    pub fn is_live(&self) -> bool {
        self.0.is_some()
    }

    pub fn notify(&self) {
        if let Some(f) = &self.0 {
            bump(f.as_raw_fd());
        }
    }

    /// Reset the counter after a wake-up. Returns true if it had been notified.
    pub fn drain(&self) -> bool {
        let Some(f) = &self.0 else {
            return false;
        };
        let mut v: u64 = 0;
        let n = unsafe { libc::read(f.as_raw_fd(), (&mut v as *mut u64).cast(), 8) };
        n == 8 && v > 0
    }
}

// ---------------------------------------------------------------------------
// Process-wide stop request (SIGTERM / SIGINT)
// ---------------------------------------------------------------------------

static STOP: AtomicBool = AtomicBool::new(false);
static SIG_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_sig(_: libc::c_int) {
    // Async-signal-safe: an atomic store and one write(2).
    STOP.store(true, Ordering::SeqCst);
    let fd = SIG_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        bump(fd);
    }
}

/// Install SIGTERM / SIGINT handlers that request a clean stop. Idempotent.
pub fn install_signals() {
    if SIG_FD.load(Ordering::SeqCst) < 0 {
        if let Some(fd) = new_eventfd() {
            // Lives for the whole process.
            let raw = std::os::fd::IntoRawFd::into_raw_fd(fd);
            if SIG_FD
                .compare_exchange(-1, raw, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                unsafe { libc::close(raw) };
            }
        }
    }
    unsafe {
        libc::signal(libc::SIGTERM, on_sig as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_sig as *const () as usize as libc::sighandler_t);
    }
}

/// True once SIGTERM / SIGINT arrived.
pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// Readable forever after a stop request; `-1` if signals were never installed.
pub fn signal_fd() -> RawFd {
    SIG_FD.load(Ordering::SeqCst)
}

/// Poll `fds` (POLLIN) for at most `timeout_ms` (`-1` = until something happens).
pub fn poll_in(fds: &[RawFd], timeout_ms: i32) {
    let mut pfds: Vec<libc::pollfd> = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    unsafe {
        libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn wake_unblocks_poll_from_another_thread_and_drains() {
        let w = Wake::new();
        assert!(w.is_live());
        assert!(!w.drain(), "fresh wake must not be pending");
        let w2 = w.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            w2.notify();
        });
        let t0 = Instant::now();
        poll_in(&[w.fd()], 10_000);
        assert!(t0.elapsed() < Duration::from_secs(5), "poll was not woken");
        t.join().unwrap();
        assert!(w.drain());
        assert!(!w.drain(), "second drain must be empty");
        // Several notifies collapse into one wake-up.
        w.notify();
        w.notify();
        assert!(w.drain());
        assert!(!w.drain());
    }

    #[test]
    fn idle_poll_blocks_without_spurious_wakeups() {
        let w = Wake::new();
        let t0 = Instant::now();
        poll_in(&[w.fd()], 60);
        assert!(t0.elapsed() >= Duration::from_millis(50), "idle poll returned early");
        // A dead wake (fd -1) is ignored by poll and never claims a notification.
        let dead = Wake(None);
        dead.notify();
        assert_eq!(dead.fd(), -1);
        assert!(!dead.drain());
    }
}
