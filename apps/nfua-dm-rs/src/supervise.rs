//! Event-driven process supervision: `signalfd`, `pidfd`, and bounded `poll` helpers.
//!
//! Every wait in `nfua-dm` blocks in `poll(2)` on real kernel objects (a signalfd for
//! `SIGTERM`/`SIGINT`/`SIGHUP`/`SIGUSR1`, pidfds for Xorg / greeter / session workers, and the
//! IPC sockets), so an idle daemon has zero periodic wakeups.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Signals delivered through the daemon's signalfd.
pub const DAEMON_SIGNALS: &[libc::c_int] =
    &[libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGUSR1];

/// Convert an optional remaining duration into a `poll(2)` timeout (`-1` = infinite).
pub fn timeout_ms(rem: Option<Duration>) -> libc::c_int {
    match rem {
        None => -1,
        Some(d) => {
            // Round up so the deadline has passed when poll returns.
            let ms = d.as_micros().div_ceil(1000);
            ms.min(i32::MAX as u128) as libc::c_int
        }
    }
}

/// Remaining time until `deadline` (zero when already passed).
pub fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

/// `poll(2)` wrapper: returns the number of ready fds, treating `EINTR` as "nothing ready".
pub fn poll_fds(pfds: &mut [libc::pollfd], timeout: libc::c_int) -> io::Result<usize> {
    for p in pfds.iter_mut() {
        p.revents = 0;
    }
    let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            return Ok(0);
        }
        return Err(err);
    }
    Ok(rc as usize)
}

/// Build a `pollfd` for `fd` waiting on `events`.
pub fn pfd(fd: RawFd, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd,
        events,
        revents: 0,
    }
}

/// True if `revents` reports readability or a hang-up/error condition.
pub fn ready(p: &libc::pollfd) -> bool {
    p.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

/// Unblock every signal. Async-signal-safe; call from every `pre_exec` closure so children
/// never inherit the daemon's blocked `SIGTERM`/`SIGINT`/`SIGHUP`/`SIGUSR1`.
pub fn reset_child_signal_mask() {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
    }
}

/// A `signalfd(2)` for a set of signals that are blocked for normal delivery.
pub struct SignalFd {
    fd: OwnedFd,
}

impl SignalFd {
    /// Block `signals` in the calling thread (inherited by threads it spawns afterwards) and
    /// open a non-blocking, close-on-exec signalfd for them.
    ///
    /// `std::process::Command` does NOT reset the signal mask in the child, so every spawn
    /// site must call [`reset_child_signal_mask`] in its `pre_exec` (otherwise Xorg, the greeter
    /// and the user session would inherit a blocked `SIGTERM`).
    pub fn block_and_open(signals: &[libc::c_int]) -> io::Result<Self> {
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for &s in signals {
                libc::sigaddset(&mut set, s);
            }
            if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let fd = libc::signalfd(-1, &set, libc::SFD_NONBLOCK | libc::SFD_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                fd: OwnedFd::from_raw_fd(fd),
            })
        }
    }

    pub fn fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// Read every pending signal: `(signo, sender pid)`.
    pub fn drain(&self) -> Vec<(libc::c_int, libc::pid_t)> {
        let mut out = Vec::new();
        loop {
            let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
            let sz = std::mem::size_of::<libc::signalfd_siginfo>();
            let n = unsafe {
                libc::read(
                    self.fd.as_raw_fd(),
                    (&mut info as *mut libc::signalfd_siginfo).cast(),
                    sz,
                )
            };
            if n as usize != sz {
                break;
            }
            out.push((info.ssi_signo as libc::c_int, info.ssi_pid as libc::pid_t));
        }
        out
    }
}

/// Daemon-wide signal state: one signalfd plus the stop flag and the `SIGUSR1` senders seen
/// (Xorg readiness handshake). Any phase that reads the signalfd records into this object, so a
/// `SIGTERM` consumed while waiting for Xorg is never lost.
pub struct Signals {
    sfd: SignalFd,
    stop: &'static AtomicBool,
    usr1: Mutex<Vec<libc::pid_t>>,
}

impl Signals {
    pub fn install(stop: &'static AtomicBool) -> io::Result<Self> {
        Ok(Self {
            sfd: SignalFd::block_and_open(DAEMON_SIGNALS)?,
            stop,
            usr1: Mutex::new(Vec::new()),
        })
    }

    pub fn fd(&self) -> RawFd {
        self.sfd.fd()
    }

    pub fn stop_flag(&self) -> &'static AtomicBool {
        self.stop
    }

    pub fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Drain the signalfd. `SIGTERM`/`SIGINT` raise the stop flag; `SIGUSR1` senders are kept
    /// for [`Signals::take_usr1_from`]; `SIGHUP` is consumed (no reload semantics).
    pub fn pump(&self) -> bool {
        for (sig, pid) in self.sfd.drain() {
            match sig {
                libc::SIGTERM | libc::SIGINT => self.stop.store(true, Ordering::SeqCst),
                libc::SIGUSR1 => {
                    if let Ok(mut v) = self.usr1.lock() {
                        if v.len() < 64 {
                            v.push(pid);
                        }
                    }
                }
                _ => {}
            }
        }
        self.stop_requested()
    }

    /// Consume a recorded `SIGUSR1` sent by `pid`.
    pub fn take_usr1_from(&self, pid: libc::pid_t) -> bool {
        let Ok(mut v) = self.usr1.lock() else {
            return false;
        };
        if let Some(i) = v.iter().position(|&p| p == pid) {
            v.swap_remove(i);
            true
        } else {
            false
        }
    }

    /// Forget all recorded `SIGUSR1` senders (before spawning a new X server).
    pub fn clear_usr1(&self) {
        if let Ok(mut v) = self.usr1.lock() {
            v.clear();
        }
    }

    /// Sleep for `dur` unless a stop signal arrives. Returns `false` if stopping.
    pub fn sleep(&self, dur: Duration) -> bool {
        let deadline = Instant::now() + dur;
        loop {
            if self.pump() {
                return false;
            }
            let rem = remaining(deadline);
            if rem.is_zero() {
                return true;
            }
            let mut p = [pfd(self.fd(), libc::POLLIN)];
            let _ = poll_fds(&mut p, timeout_ms(Some(rem)));
        }
    }
}

/// A Linux pidfd (`pidfd_open(2)`): becomes readable when the process exits.
pub struct PidFd {
    fd: OwnedFd,
}

impl PidFd {
    /// Open a pidfd for `pid`. Only call on an unreaped child (or otherwise pinned pid) so the
    /// pid cannot be recycled underneath.
    pub fn open(pid: libc::pid_t) -> io::Result<Self> {
        let rc = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            fd: unsafe { OwnedFd::from_raw_fd(rc as RawFd) },
        })
    }

    pub fn fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    /// True once the process has exited (non-blocking).
    pub fn has_exited(&self) -> bool {
        self.wait_exit(Duration::ZERO)
    }

    /// Send `sig` to exactly the process this pidfd names (never a recycled pid).
    pub fn send_signal(&self, sig: libc::c_int) -> bool {
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd(),
                sig,
                std::ptr::null::<libc::siginfo_t>(),
                0 as libc::c_uint,
            ) == 0
        }
    }

    /// Block up to `timeout` for the process to exit.
    pub fn wait_exit(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            let mut p = [pfd(self.fd(), libc::POLLIN)];
            match poll_fds(&mut p, timeout_ms(Some(remaining(deadline)))) {
                Ok(n) if n > 0 => return true,
                Ok(_) => {
                    if remaining(deadline).is_zero() {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }
    }
}

/// A spawned child process paired with its pidfd.
pub struct Supervised {
    child: Child,
    pidfd: PidFd,
    status: Option<ExitStatus>,
}

impl Supervised {
    /// Spawn `cmd` and open a pidfd for it. On pidfd failure the child is killed and reaped.
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        let mut child = cmd.spawn()?;
        match PidFd::open(child.id() as libc::pid_t) {
            Ok(pidfd) => Ok(Self {
                child,
                pidfd,
                status: None,
            }),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                Err(e)
            }
        }
    }

    pub fn pid(&self) -> libc::pid_t {
        self.child.id() as libc::pid_t
    }

    pub fn pidfd(&self) -> RawFd {
        self.pidfd.fd()
    }

    /// Reap without blocking. `Some` once the child has exited.
    pub fn try_status(&mut self) -> Option<ExitStatus> {
        if self.status.is_none() {
            if let Ok(Some(st)) = self.child.try_wait() {
                self.status = Some(st);
            }
        }
        self.status
    }

    pub fn has_exited(&mut self) -> bool {
        self.status.is_some() || self.pidfd.has_exited() && self.try_status().is_some()
    }

    /// Wait up to `timeout` for exit, reaping it. `None` if still running.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Option<ExitStatus> {
        if self.status.is_some() {
            return self.status;
        }
        if self.pidfd.wait_exit(timeout) {
            if let Ok(st) = self.child.wait() {
                self.status = Some(st);
            }
        }
        self.status
    }

    /// Send `sig` to the child (or its whole process group when `group`).
    ///
    /// Never reaps first: while the leader is unreaped (alive or a zombie) its pid, and with it
    /// the process group id, cannot be reused, so `-pid` names exactly our group. Once reaped
    /// the identity is gone and nothing is signalled.
    pub fn signal(&mut self, sig: libc::c_int, group: bool) {
        if self.status.is_some() {
            return;
        }
        let pid = self.pid();
        if pid > 1 {
            unsafe {
                if group {
                    let _ = libc::kill(-pid, sig);
                }
                let _ = libc::kill(pid, sig);
            }
        }
    }

    /// `SIGTERM`, wait up to `grace`, then `SIGKILL` and reap. When `group`, the whole process
    /// group is signalled, the remaining members get what is left of `grace` to exit (the
    /// leader stays unreaped meanwhile, pinning the group id), and the group is SIGKILLed
    /// before the leader is reaped, so no grandchild survives. Works the same when the leader
    /// already exited on its own (normal logout). Never blocks longer than `grace` + the
    /// kernel's SIGKILL latency.
    pub fn terminate(&mut self, grace: Duration, group: bool) -> Option<ExitStatus> {
        if self.status.is_none() {
            let deadline = Instant::now() + grace;
            self.signal(libc::SIGTERM, group);
            if !self.pidfd.wait_exit(grace) {
                self.signal(libc::SIGKILL, group);
            }
            if group {
                let pid = self.pid();
                wait_group_empty(pid, pid, deadline);
                unsafe {
                    let _ = libc::kill(-pid, libc::SIGKILL);
                }
            }
            if let Ok(st) = self.child.wait() {
                self.status = Some(st);
            }
        }
        self.status
    }
}

/// Parent pid of `pid` from `/proc/<pid>/stat` (`None` if it is gone).
pub fn parent_pid(pid: libc::pid_t) -> Option<libc::pid_t> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// Live (non-zombie) processes in process group `pgid`, excluding `exclude`.
pub fn process_group_members(pgid: libc::pid_t, exclude: libc::pid_t) -> Vec<libc::pid_t> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return out;
    };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<libc::pid_t>().ok()) else {
            continue;
        };
        if pid == exclude {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // Fields after the `(comm)`: state ppid pgrp …
        let mut it = stat.rsplit_once(')').map(|x| x.1).unwrap_or("").split_whitespace();
        let state = it.next().unwrap_or("Z");
        let pgrp = it.nth(1).and_then(|v| v.parse::<libc::pid_t>().ok());
        if state != "Z" && state != "X" && pgrp == Some(pgid) {
            out.push(pid);
        }
    }
    out
}

/// Wait (bounded by `deadline`) until no process other than `exclude` is left in `pgid`.
pub fn wait_group_empty(pgid: libc::pid_t, exclude: libc::pid_t, deadline: Instant) -> bool {
    loop {
        if process_group_members(pgid, exclude).is_empty() {
            return true;
        }
        let rem = remaining(deadline);
        if rem.is_zero() {
            return false;
        }
        std::thread::sleep(rem.min(Duration::from_millis(20)));
    }
}

/// Run a short-lived helper, capturing stdout (up to 64 KiB) with a hard `timeout`.
/// On timeout the helper is killed and reaped and `Err(TimedOut)` is returned.
pub fn run_helper(cmd: &mut Command, timeout: Duration) -> io::Result<(ExitStatus, Vec<u8>)> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped());
    // SAFETY: only the async-signal-safe sigprocmask call.
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            reset_child_signal_mask();
            Ok(())
        });
    }
    let mut proc = Supervised::spawn(cmd)?;
    let out = proc.child.stdout.take();
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::new();
    if let Some(out) = out {
        let ofd = out.as_raw_fd();
        unsafe {
            let fl = libc::fcntl(ofd, libc::F_GETFL);
            libc::fcntl(ofd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
        let mut tmp = [0u8; 4096];
        loop {
            let rem = remaining(deadline);
            if rem.is_zero() {
                proc.terminate(Duration::ZERO, false);
                return Err(io::Error::new(io::ErrorKind::TimedOut, "helper timed out"));
            }
            let mut p = [pfd(ofd, libc::POLLIN)];
            poll_fds(&mut p, timeout_ms(Some(rem)))?;
            if !ready(&p[0]) {
                continue;
            }
            let n = unsafe { libc::read(ofd, tmp.as_mut_ptr().cast(), tmp.len()) };
            if n > 0 {
                if buf.len() < 64 * 1024 {
                    buf.extend_from_slice(&tmp[..n as usize]);
                }
            } else if n == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::EAGAIN) {
                break;
            }
        }
    }
    match proc.wait_timeout(remaining(deadline)) {
        Some(st) => Ok((st, buf)),
        None => {
            proc.terminate(Duration::ZERO, false);
            Err(io::Error::new(io::ErrorKind::TimedOut, "helper timed out"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_children_never_inherit_blocked_signals() {
        // Block SIGUSR2 in a helper thread (thread-local mask) and spawn from there.
        let out = std::thread::spawn(|| {
            unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGUSR2);
                libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            }
            let mut c = Command::new("/bin/grep");
            c.args(["SigBlk", "/proc/self/status"]);
            run_helper(&mut c, Duration::from_secs(5)).unwrap().1
        })
        .join()
        .unwrap();
        let line = String::from_utf8_lossy(&out);
        assert_eq!(
            line.trim(),
            "SigBlk:\t0000000000000000",
            "child inherited a blocked mask"
        );
    }

    #[test]
    fn test_pidfd_reports_exit_without_polling_sleeps() {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg("exit 3");
        let mut s = Supervised::spawn(&mut c).unwrap();
        let st = s
            .wait_timeout(Duration::from_secs(5))
            .expect("child must exit");
        assert_eq!(st.code(), Some(3));
        assert!(s.has_exited());
    }

    #[test]
    fn test_terminate_kills_process_group_grandchildren() {
        let mut c = Command::new("/bin/sh");
        // Ignore SIGTERM in the shell and its child so the SIGKILL escalation is exercised.
        c.arg("-c")
            .arg("trap '' TERM; sleep 60 & echo $!; wait")
            .stdout(Stdio::piped());
        unsafe {
            use std::os::unix::process::CommandExt;
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut s = Supervised::spawn(&mut c).unwrap();
        let mut line = String::new();
        {
            use std::io::BufRead;
            let out = s.child.stdout.take().unwrap();
            std::io::BufReader::new(out).read_line(&mut line).unwrap();
        }
        let gc: libc::pid_t = line.trim().parse().unwrap();
        let t0 = Instant::now();
        let st = s.terminate(Duration::from_millis(300), true);
        assert!(st.is_some());
        assert!(t0.elapsed() < Duration::from_secs(3));
        let gone_by = Instant::now() + Duration::from_secs(2);
        let gc_pidfd = PidFd::open(gc);
        // Either already reaped by init (ESRCH) or exits promptly after the group SIGKILL.
        if let Ok(p) = gc_pidfd {
            assert!(
                p.wait_exit(remaining(gone_by)),
                "grandchild survived group kill"
            );
        }
    }

    #[test]
    fn test_run_helper_times_out_and_reaps() {
        let mut c = Command::new("/bin/sleep");
        c.arg("30");
        let t0 = Instant::now();
        let err = run_helper(&mut c, Duration::from_millis(200)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(t0.elapsed() < Duration::from_secs(2));

        let mut c2 = Command::new("/bin/echo");
        c2.arg("hello");
        let (st, out) = run_helper(&mut c2, Duration::from_secs(5)).unwrap();
        assert!(st.success());
        assert_eq!(out, b"hello\n");
    }
}
