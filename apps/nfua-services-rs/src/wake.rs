//! Event-driven wake-ups for the main loop (zero idle polling).
//!
//! A [`Wake`] is a cloneable eventfd. Background threads (scan, journal tail, bus watcher,
//! embed wire reader) call [`Wake::notify`] after they queue a message; the main loop adds
//! [`Wake::fd`] to its `poll()` set and calls [`Wake::drain`] after waking. SIGTERM / SIGINT
//! bump one process-wide eventfd ([`signal_fd`]) that is never drained, so a stop request
//! wakes the main loop and any modal dialog at once.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Instant;
#[cfg(test)]
use std::time::Duration;

/// Poll timeout used only when the eventfd could not be created (fd exhaustion).
pub const FALLBACK_POLL_MS: i32 = 25;
/// Theme / font check interval used only when inotify is unavailable.
pub const NO_WATCH_POLL_MS: i32 = 1000;
/// While an IPC client is connected, wake at least this often so its 5 s idle limit runs.
pub const IPC_CLIENT_POLL_MS: i32 = 1000;
/// Longest single deadline wait (a suspend or clock jump is noticed within this).
const MAX_DEADLINE_WAIT_MS: u128 = 5000;

#[derive(Clone, Debug)]
pub struct Wake(Option<Arc<OwnedFd>>);

impl Default for Wake {
    fn default() -> Self {
        Self::new()
    }
}

impl Wake {
    pub fn new() -> Self {
        // SAFETY: plain eventfd creation with valid flags; returns a new fd or -1.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            Self(None)
        } else {
            // SAFETY: `fd` is a freshly created descriptor we own.
            Self(Some(Arc::new(unsafe { OwnedFd::from_raw_fd(fd) })))
        }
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
        // SAFETY: `f` is an open eventfd and `v` is 8 bytes of writable memory.
        let n = unsafe { libc::read(f.as_raw_fd(), (&mut v as *mut u64).cast(), 8) };
        n == 8 && v > 0
    }
}

fn bump(fd: RawFd) {
    let one: u64 = 1;
    // SAFETY: async-signal-safe write of 8 bytes to an eventfd (a stale fd only yields EBADF).
    unsafe {
        libc::write(fd, (&one as *const u64).cast(), 8);
    }
}

/// An `mpsc::Sender` that also wakes the main loop's `poll()`.
#[derive(Debug)]
pub struct WakingSender<T> {
    tx: mpsc::Sender<T>,
    wake: Wake,
}

impl<T> Clone for WakingSender<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            wake: self.wake.clone(),
        }
    }
}

impl<T> WakingSender<T> {
    pub fn new(tx: mpsc::Sender<T>, wake: Wake) -> Self {
        Self { tx, wake }
    }

    pub fn send(&self, v: T) -> Result<(), mpsc::SendError<T>> {
        let r = self.tx.send(v);
        self.wake.notify();
        r
    }
}

// ---------------------------------------------------------------------------
// SIGTERM / SIGINT → loop wake
// ---------------------------------------------------------------------------

/// Process-wide signal eventfd. Created once and never closed or drained, so the handler can
/// never write to a reused descriptor, and once a stop is requested every loop that polls it
/// (main window and modal dialogs) wakes at once and exits.
static SIG_FD: AtomicI32 = AtomicI32::new(-1);

/// Create the signal eventfd (idempotent). Call before installing the signal handlers.
pub fn init_signal_fd() -> RawFd {
    let cur = SIG_FD.load(Ordering::SeqCst);
    if cur >= 0 {
        return cur;
    }
    // SAFETY: plain eventfd creation with valid flags; returns a new fd or -1.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 {
        return -1;
    }
    match SIG_FD.compare_exchange(-1, fd, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => fd,
        Err(existing) => {
            // SAFETY: we own `fd` and lost the race; close our copy.
            unsafe {
                libc::close(fd);
            }
            existing
        }
    }
}

/// The signal eventfd, or `-1` if it was never created (`poll()` ignores negative fds).
pub fn signal_fd() -> RawFd {
    SIG_FD.load(Ordering::SeqCst)
}

/// Called from the signal handler (async-signal-safe: one atomic load + one write).
pub fn signal_wake() {
    let fd = SIG_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        bump(fd);
    }
}

/// Block until the X connection (or the signal fd) is readable, or `timeout_ms` passes.
/// Returns `false` when the X connection hung up or failed (the caller must stop looping,
/// otherwise `poll()` would return at once forever and spin a core).
pub fn wait_x11(x_fd: RawFd, timeout_ms: i32) -> bool {
    let mut pfds = [
        libc::pollfd {
            fd: x_fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: signal_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: `pfds` is a valid array of 2 pollfd entries.
    let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, timeout_ms) };
    !(rc > 0 && pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0)
}

/// True if a `poll()` result for the X fd means the connection is gone.
pub fn x_fd_dead(revents: libc::c_short) -> bool {
    revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

// ---------------------------------------------------------------------------
// Poll timeout
// ---------------------------------------------------------------------------

/// What the loop is waiting for besides fds.
#[derive(Debug, Default, Clone, Copy)]
pub struct LoopNeeds {
    /// Earliest time-based job (copied-tag expiry, bus debounce, …).
    pub deadline: Option<Instant>,
    /// The wake eventfd is missing: background messages need polling.
    pub no_wake: bool,
    /// inotify is missing: theme / font files need polling.
    pub no_watch: bool,
    /// An IPC client is connected (its idle limit is checked in `poll_once`).
    pub ipc_clients: bool,
}

/// `poll()` timeout in ms; `-1` means sleep until an fd is ready (true idle).
pub fn loop_poll_ms(n: LoopNeeds, now: Instant) -> i32 {
    let mut t: i32 = -1;
    let mut cap = |v: i32| {
        t = if t < 0 { v } else { t.min(v) };
    };
    if n.no_wake {
        cap(FALLBACK_POLL_MS);
    }
    if n.no_watch {
        cap(NO_WATCH_POLL_MS);
    }
    if n.ipc_clients {
        cap(IPC_CLIENT_POLL_MS);
    }
    if let Some(d) = n.deadline {
        // Round up so we never wake a hair early and spin once more.
        let ms = d.saturating_duration_since(now).as_micros().div_ceil(1000);
        cap(ms.min(MAX_DEADLINE_WAIT_MS) as i32);
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_loop_sleeps_until_an_event() {
        assert_eq!(loop_poll_ms(LoopNeeds::default(), Instant::now()), -1);
    }

    #[test]
    fn poll_timeout_follows_deadlines_and_fallbacks() {
        let now = Instant::now();
        let n = LoopNeeds {
            deadline: Some(now + Duration::from_millis(250)),
            ..Default::default()
        };
        assert_eq!(loop_poll_ms(n, now), 250);
        // Past deadline: return at once (0), never negative (which would mean "forever").
        let n = LoopNeeds {
            deadline: Some(now),
            ..Default::default()
        };
        assert_eq!(loop_poll_ms(n, now + Duration::from_secs(3)), 0);
        // Far deadline is capped.
        let n = LoopNeeds {
            deadline: Some(now + Duration::from_secs(3600)),
            ..Default::default()
        };
        assert_eq!(loop_poll_ms(n, now), 5000);
        // Sub-ms deadline rounds up to 1 ms, not 0 (no spin).
        let n = LoopNeeds {
            deadline: Some(now + Duration::from_micros(300)),
            ..Default::default()
        };
        assert_eq!(loop_poll_ms(n, now), 1);
        // Fallbacks take the smallest.
        let n = LoopNeeds {
            no_wake: true,
            no_watch: true,
            ipc_clients: true,
            deadline: None,
        };
        assert_eq!(loop_poll_ms(n, now), FALLBACK_POLL_MS);
        let n = LoopNeeds {
            no_watch: true,
            ..Default::default()
        };
        assert_eq!(loop_poll_ms(n, now), NO_WATCH_POLL_MS);
    }

    #[test]
    fn wake_notify_drain_round_trip_and_sender_wakes() {
        let w = Wake::new();
        assert!(w.is_live());
        assert!(!w.drain());
        let (tx, rx) = mpsc::channel::<u8>();
        let s = WakingSender::new(tx, w.clone());
        s.clone().send(7).unwrap();
        assert!(w.drain());
        assert!(!w.drain());
        assert_eq!(rx.try_recv().ok(), Some(7));
        drop(rx);
        // A dead receiver still reports the error and does not panic.
        assert!(s.send(1).is_err());
    }

    #[test]
    fn signal_fd_is_idempotent_and_wakes_x_wait() {
        let a = init_signal_fd();
        assert!(a >= 0);
        assert_eq!(init_signal_fd(), a);
        assert_eq!(signal_fd(), a);
        // A pipe stands in for the X fd: nothing readable → times out → still alive.
        let mut p = [0; 2];
        assert_eq!(unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        assert!(wait_x11(p[0], 0));
        // Peer closed → POLLHUP → reported dead (no busy loop on a lost X server).
        unsafe { libc::close(p[1]) };
        assert!(!wait_x11(p[0], 1000));
        assert!(x_fd_dead(libc::POLLHUP));
        assert!(!x_fd_dead(libc::POLLIN));
        unsafe { libc::close(p[0]) };
    }
}
