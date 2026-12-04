//! Main-loop wake pipe and clean SIGTERM / SIGINT / SIGHUP exit.
//!
//! The GUI loop sleeps in `poll(2)` with no timeout while idle (0 wakeups/s). Work that
//! arrives on other threads (D-Bus signals, the Computer Management stdin wire) and
//! termination signals poke this self-pipe so the loop wakes at once instead of being
//! found by a periodic timeout.

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

static READ_FD: AtomicI32 = AtomicI32::new(-1);
static WRITE_FD: AtomicI32 = AtomicI32::new(-1);
static STOP: AtomicBool = AtomicBool::new(false);

/// Create the pipe once (non-blocking, close-on-exec so spawned helpers never inherit it).
pub fn init() {
    if READ_FD.load(Ordering::SeqCst) >= 0 {
        return;
    }
    let mut fds = [-1i32; 2];
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if rc == 0 {
        READ_FD.store(fds[0], Ordering::SeqCst);
        WRITE_FD.store(fds[1], Ordering::SeqCst);
    }
}

/// Read end for `poll(2)`, or `-1` when the pipe could not be created.
pub fn read_fd() -> i32 {
    READ_FD.load(Ordering::SeqCst)
}

/// Wake the main loop (async-signal-safe: only `write(2)` on a non-blocking pipe;
/// a full pipe already means a wake is pending, so the error is ignored).
pub fn notify() {
    let fd = WRITE_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let b = [1u8];
        unsafe {
            libc::write(fd, b.as_ptr().cast(), 1);
        }
    }
}

/// Empty the pipe after a wake.
pub fn drain() {
    let fd = read_fd();
    if fd < 0 {
        return;
    }
    let mut buf = [0u8; 64];
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

/// True once SIGTERM / SIGINT / SIGHUP arrived: open dialogs cancel and the window
/// saves its geometry and exits normally.
pub fn stop_requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    notify();
}

/// Install the termination handlers (GUI only; CLI modes keep the default action).
pub fn install_signals() {
    init();
    let handler = on_signal as *const () as usize as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGHUP, handler);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_wakes_poll_and_drain_empties_the_pipe() {
        init();
        let fd = read_fd();
        assert!(fd >= 0);
        drain();
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 0, "idle pipe must not wake");
        for _ in 0..10_000 {
            notify(); // a full pipe must not block or panic
        }
        pfd.revents = 0;
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 1);
        drain();
        pfd.revents = 0;
        assert_eq!(unsafe { libc::poll(&mut pfd, 1, 0) }, 0, "drained pipe must not wake");
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(flags & libc::FD_CLOEXEC != 0, "pipe must not leak into helpers");
    }
}
