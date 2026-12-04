//! Idle-friendly main loop helpers: a SIGTERM / SIGINT wake pipe, the `poll(2)` timeout policy
//! and a reaper for launched helper apps.
//!
//! The main window sleeps in `poll(2)` until X11, the IPC socket, inotify (theme / fonts) or the
//! wake pipe has something, so an idle System Properties window costs zero wakeups.

use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

static WAKE_W: AtomicI32 = AtomicI32::new(-1);
static MAIN_POLLING: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(sig: libc::c_int) {
    let fd = WAKE_W.load(Ordering::SeqCst);
    if fd >= 0 && MAIN_POLLING.load(Ordering::SeqCst) {
        STOP.store(true, Ordering::SeqCst);
        let b = 1u8;
        // SAFETY: write(2) is async-signal-safe; the pipe is non-blocking.
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    } else {
        // Inside a modal dialog's blocking loop (or before / after the main loop): keep the old
        // behaviour and terminate at once. The kernel and the X server free the window resources.
        // SAFETY: signal(2) and raise(3) are async-signal-safe.
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }
}

/// Read end of the wake pipe. Dropping it disarms the handlers' graceful path.
pub struct SignalWake {
    read: OwnedFd,
    write: OwnedFd,
}

impl SignalWake {
    /// Install SIGTERM / SIGINT handlers that wake the main `poll(2)`. `None` if no pipe could
    /// be created (the default signal behaviour then stays in place).
    pub fn install() -> Option<Self> {
        let mut fds = [-1 as RawFd; 2];
        // SAFETY: pipe2 writes two fds into the array on success.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return None;
        }
        // SAFETY: both fds were just created and are owned here.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        STOP.store(false, Ordering::SeqCst);
        WAKE_W.store(fds[1], Ordering::SeqCst);
        // SAFETY: the handler only touches atomics and async-signal-safe calls.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_signal as *const () as usize as libc::sighandler_t;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        }
        Some(Self { read, write })
    }

    pub fn fd(&self) -> RawFd {
        use std::os::fd::AsRawFd;
        self.read.as_raw_fd()
    }

    /// Mark the `poll(2)` window in which a signal may exit gracefully.
    pub fn set_polling(&self, on: bool) {
        MAIN_POLLING.store(on, Ordering::SeqCst);
    }

    /// Empty the pipe; returns whether a stop was requested.
    pub fn drain(&self) -> bool {
        let mut buf = [0u8; 64];
        // SAFETY: non-blocking read into a valid buffer.
        while unsafe { libc::read(self.fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
        stop_requested()
    }
}

impl Drop for SignalWake {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        MAIN_POLLING.store(false, Ordering::SeqCst);
        let _ = WAKE_W.compare_exchange(self.write.as_raw_fd(), -1, Ordering::SeqCst, Ordering::SeqCst);
    }
}

pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

/// `poll(2)` timeout for one main-loop pass. `0` when x11rb already holds a queued event (the
/// socket may be empty while events wait in its buffer), `-1` (sleep until something happens)
/// when inotify watches the theme files, otherwise a slow 1 s stat-poll fallback.
pub fn loop_poll_ms(queued_event: bool, have_watcher: bool) -> i32 {
    if queued_event {
        0
    } else if have_watcher {
        -1
    } else {
        1000
    }
}

/// Wait for a launched helper app on a parked thread, so it never lingers as a zombie while
/// System Properties stays open. The thread sleeps in `waitpid(2)` and costs no CPU.
pub fn reap_in_background(mut child: Child) {
    let spawned = std::thread::Builder::new()
        .name("sysprop-reap".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            let _ = child.wait();
        });
    // If no thread could be started the child is reaped by init once we exit.
    drop(spawned);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    #[test]
    fn idle_main_loop_sleeps_without_timeout() {
        assert_eq!(loop_poll_ms(false, true), -1);
        assert_eq!(loop_poll_ms(true, true), 0);
        assert_eq!(loop_poll_ms(true, false), 0);
        assert_eq!(loop_poll_ms(false, false), 1000);
    }

    #[test]
    fn launched_children_are_reaped() {
        let child = Command::new("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn true");
        let pid = child.id() as libc::pid_t;
        reap_in_background(child);
        let dl = Instant::now() + Duration::from_secs(5);
        let mut gone = false;
        while Instant::now() < dl {
            // A zombie keeps its /proc entry; a reaped child has none.
            if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(gone, "launched child stayed a zombie");
    }
}
