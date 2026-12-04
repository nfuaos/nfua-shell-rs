//! Main-loop wake pipe + SIGTERM / SIGINT handling.
//!
//! Background threads (snap-in stdout readers, share / summary workers) and the signal handler
//! write one byte into a non-blocking pipe whose read end sits in the main loop's `poll(2)` set,
//! so an idle window sleeps without a timeout instead of waking every 100 ms to check channels.

use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

static WAKE_WR: AtomicI32 = AtomicI32::new(-1);
static STOP: AtomicBool = AtomicBool::new(false);

/// Read + write ends of the wake pipe. Dropping it closes both and disarms [`notify`].
pub struct WakePipe {
    rd: OwnedFd,
    _wr: OwnedFd,
}

impl WakePipe {
    /// Create the pipe (non-blocking, close-on-exec, so hosted snap-ins never inherit it).
    pub fn new() -> Option<Self> {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element array for pipe2(2).
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return None;
        }
        // SAFETY: both fds were just created by pipe2 and are owned by nobody else.
        let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        WAKE_WR.store(fds[1], Ordering::SeqCst);
        Some(Self { rd, _wr: wr })
    }

    pub fn read_fd(&self) -> RawFd {
        use std::os::fd::AsRawFd;
        self.rd.as_raw_fd()
    }

    /// Empty the pipe after `poll(2)` reported it readable.
    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: valid fd and writable buffer; the fd is non-blocking.
            let n = unsafe { libc::read(self.read_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        WAKE_WR.store(-1, Ordering::SeqCst);
    }
}

/// Wake the main loop (async-signal-safe; a full pipe already means "wake up", so EAGAIN is fine).
pub fn notify() {
    let fd = WAKE_WR.load(Ordering::SeqCst);
    if fd >= 0 {
        let b = [1u8];
        // SAFETY: write(2) is async-signal-safe; fd is a non-blocking pipe end.
        unsafe {
            let _ = libc::write(fd, b.as_ptr().cast(), 1);
        }
    }
}

extern "C" fn on_term(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    nfua_common_rs::dialogs::request_dialog_abort();
    notify();
}

/// Route SIGTERM / SIGINT to a clean shutdown (hosted snap-ins are stopped, geometry saved)
/// instead of the default instant death that would orphan the embedded child processes.
pub fn install_term_handlers() {
    // SAFETY: installing a plain async-signal-safe handler.
    unsafe {
        libc::signal(libc::SIGTERM, on_term as *const () as usize as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_term as *const () as usize as libc::sighandler_t);
    }
}

pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// `poll(2)` timeout for one idle main-loop pass: the nearest of the given deadlines (ms),
/// or `-1` (sleep until an fd is readable) when nothing time-based is pending.
pub fn poll_timeout(deadlines_ms: &[Option<u64>]) -> i32 {
    deadlines_ms
        .iter()
        .flatten()
        .min()
        .map(|&ms| ms.min(i32::MAX as u64) as i32)
        .unwrap_or(-1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_poll_timeout_picks_nearest_or_infinite() {
        assert_eq!(poll_timeout(&[]), -1);
        assert_eq!(poll_timeout(&[None, None]), -1);
        assert_eq!(poll_timeout(&[Some(1000), None, Some(40)]), 40);
        assert_eq!(poll_timeout(&[Some(0)]), 0);
        assert_eq!(poll_timeout(&[Some(u64::MAX)]), i32::MAX);
    }

    #[test]
    fn test_wake_pipe_notify_and_drain() {
        let p = WakePipe::new().expect("pipe");
        for _ in 0..10_000 {
            notify(); // never blocks, even once the pipe is full
        }
        let mut pfd = libc::pollfd { fd: p.read_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 1);
        p.drain();
        pfd.revents = 0;
        // SAFETY: one valid pollfd.
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 0);
        drop(p);
        notify(); // disarmed: no write to a closed fd
    }
}
