//! `nfua-dm --session-worker`: one short-lived root process per PAM transaction.
//!
//! The daemon never holds a `pam_handle_t`. Each authentication (interactive login, autologin,
//! or the greeter's own logind session) runs in a fresh `/proc/self/exe --session-worker` child
//! connected over a `SOCK_SEQPACKET` socketpair:
//!
//! ```text
//!  daemon                         worker (root, own process)
//!  Begin{service,user,..}  ──▶   pam_start → pam_authenticate → pam_acct_mgmt (→ pam_chauthtok)
//!                          ◀──   Prompt / Message …  (conversation relay)
//!  'S' secret datagram     ──▶
//!                          ◀──   AuthResult{ok,user}
//!  OpenSession{spec}       ──▶   initgroups → pam_setcred(ESTABLISH) → pam_open_session
//!                                 → fork, drop privs (PAM-adjusted groups kept), exec
//!                          ◀──   SessionStarted{pid}
//!         … session runs, both sides block in poll(-1) …
//!  Terminate (or EOF)      ──▶   SIGTERM session group → reap
//!                          ◀──   SessionEnded{code}   pam_close_session → setcred(DELETE) → pam_end
//! ```
//!
//! `pam_systemd` registers the *worker* as the logind session leader, so the daemon stays in
//! `nfua-dm.service` and every login gets a fresh `session-N.scope`. The worker has
//! `PR_SET_PDEATHSIG=SIGTERM`: if the daemon dies the session is still torn down and PAM closed.
//!
//! Datagram framing: first byte `b'J'` = JSON message, `b'S'` = raw secret response bytes
//! (never JSON-encoded, wiped on both sides after use).
//!
//! Flow control: the worker sends at most one `Prompt` at a time and the daemon forwards at
//! most one reply per outstanding prompt; every daemon-side send is non-blocking, so a worker
//! that stops reading can never stall the daemon. Once authentication is over the greeter is
//! gone, so any later conversation prompt (from `pam_setcred` / `pam_open_session`) is refused
//! at once instead of waiting forever.

use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::accounting::{self, LoginRecord};
use crate::pam::{
    AuthSessionHandle, AuthTransaction, Authenticator, ConvEvent, ConvReply, Conversation,
    PamFailure, PamPhase, PamSession, SecretString, WakeFn, PAM_AUTH_ERR, PAM_CONV_ERR,
    PAM_SYSTEM_ERR,
};
use crate::session::{self, cloexec_all_from_3, SpawnIdentity, SpawnOpts};
use crate::supervise::{
    self, parent_pid, pfd, poll_fds, process_group_members, ready, timeout_ms, wait_group_empty,
    PidFd, SignalFd, Signals, Supervised,
};
use crate::users::DmUser;
use crate::xauth::zeroize_vec_cap;

/// Maximum datagram size on the worker socket.
const MAX_DGRAM: usize = 64 * 1024;
/// How long a worker gets to tear its session down and close PAM after `Terminate`.
pub const WORKER_SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
/// Grace between `SIGTERM` and `SIGKILL` for a user session's process group.
const SESSION_TERM_GRACE: Duration = Duration::from_secs(5);
/// Grace for whatever is left of a session's process group once its leader is gone.
pub const SESSION_DRAIN_GRACE: Duration = Duration::from_secs(3);
/// Environment variable carrying the worker's socket fd number.
const WORKER_FD_ENV: &str = "NFUA_DM_WORKER_FD";
/// Sandbox (non-root test harness) switches; refused by a root worker.
const SANDBOX_ENV: &str = "NFUA_DM_SANDBOX";
const SANDBOX_PASSWORD_ENV: &str = "NFUA_DM_SANDBOX_PASSWORD";
/// Sandbox only: make the stand-in `pam_open_session` ask a conversation question (tests the
/// post-authentication prompt refusal end to end).
const SANDBOX_SESSION_PROMPT_ENV: &str = "NFUA_DM_SANDBOX_SESSION_PROMPT";

/// Begin a PAM transaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BeginAuth {
    pub service: String,
    pub user: Option<String>,
    pub interactive: bool,
    /// `PAM_TTY` (the X display string for graphical sessions, LightDM parity).
    pub tty: String,
    pub xdisplay: String,
}

/// What the worker is starting once authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    User,
    Greeter,
}

/// Everything the worker needs to open the PAM session and exec the session process.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSpec {
    pub kind: SessionKind,
    pub user: DmUser,
    pub program: String,
    pub args: Vec<String>,
    /// Put into the PAM environment before `pam_open_session` (`pam_systemd` reads `XDG_*`).
    pub pam_env: Vec<(String, String)>,
    /// Final variables applied over the PAM environment for the session process.
    pub env: Vec<(String, String)>,
    pub xdisplay: String,
    /// Display number, for merging the session cookie into `~/.Xauthority`.
    pub display_num: u32,
    /// Session Xauthority under `/run/nfua-dm` to merge into the user's `~/.Xauthority`.
    pub merge_xauthority: Option<String>,
    /// File descriptor (already inherited by the worker) passed through to the session.
    pub keep_fd: Option<i32>,
    /// When set, only these PAM environment variables reach the session (greeter).
    #[serde(default)]
    pub pam_env_allow: Option<Vec<String>>,
}

/// Daemon → worker messages (JSON datagrams).
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToWorker {
    Begin(BeginAuth),
    Cancel,
    OpenSession(Box<SessionSpec>),
    Terminate,
}

/// Worker → daemon messages (JSON datagrams).
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromWorker {
    Prompt {
        text: String,
        secret: bool,
    },
    Message {
        text: String,
        is_error: bool,
    },
    AuthResult {
        ok: bool,
        user: String,
        /// User-facing reason (account expired, password change failed, …). `None` for a
        /// plain wrong-password failure so the greeter shows its own localized text.
        error: Option<String>,
        /// Numeric Linux-PAM result of the failed step (`None` on success).
        #[serde(default)]
        code: Option<i32>,
        /// The PAM step that failed.
        #[serde(default)]
        phase: Option<PamPhase>,
    },
    SessionStarted {
        pid: i32,
    },
    SessionEnded {
        code: i32,
        signal: i32,
    },
    Fatal {
        message: String,
    },
}

enum Dgram {
    Json(Vec<u8>),
    Secret(SecretString),
}

/// Send one datagram. `nonblock` (every daemon-side send) never waits for queue space: a full
/// worker queue is reported as `WouldBlock` instead of stalling the daemon.
fn send_dgram_flags(fd: RawFd, tag: u8, body: &[u8], nonblock: bool) -> io::Result<()> {
    let mut buf = Vec::with_capacity(body.len() + 1);
    buf.push(tag);
    buf.extend_from_slice(body);
    if buf.len() > MAX_DGRAM {
        zeroize_vec_cap(&mut buf);
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "worker datagram too large",
        ));
    }
    let flags = libc::MSG_NOSIGNAL | if nonblock { libc::MSG_DONTWAIT } else { 0 };
    let n = unsafe { libc::send(fd, buf.as_ptr().cast(), buf.len(), flags) };
    let res = if n < 0 {
        Err(io::Error::last_os_error())
    } else if n as usize != buf.len() {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "short worker datagram",
        ))
    } else {
        Ok(())
    };
    zeroize_vec_cap(&mut buf);
    res
}

fn send_json_flags<T: Serialize>(fd: RawFd, msg: &T, nonblock: bool) -> io::Result<()> {
    let body =
        serde_json::to_vec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    send_dgram_flags(fd, b'J', &body, nonblock)
}

fn send_json<T: Serialize>(fd: RawFd, msg: &T) -> io::Result<()> {
    send_json_flags(fd, msg, false)
}

/// Receive one datagram. `Ok(None)` = would block; `Err(UnexpectedEof)` = peer closed.
fn recv_dgram(fd: RawFd, nonblock: bool) -> io::Result<Option<Dgram>> {
    let mut buf = vec![0u8; MAX_DGRAM];
    loop {
        let flags = if nonblock { libc::MSG_DONTWAIT } else { 0 } | libc::MSG_TRUNC;
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), flags) };
        if n < 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => return Ok(None),
                _ => return Err(err),
            }
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "worker socket closed",
            ));
        }
        let n = n as usize;
        if n > buf.len() {
            zeroize_vec_cap(&mut buf);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized worker datagram",
            ));
        }
        buf.truncate(n);
        let tag = buf[0];
        let body = buf[1..].to_vec();
        zeroize_vec_cap(&mut buf);
        return match tag {
            b'J' => Ok(Some(Dgram::Json(body))),
            b'S' => Ok(Some(Dgram::Secret(SecretString::from_bytes(body)))),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unknown worker datagram tag",
            )),
        };
    }
}

fn seqpacket_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut sv = [-1 as libc::c_int; 2];
    let rc = unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
            0,
            sv.as_mut_ptr(),
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) })
}

// ---------------------------------------------------------------------------------------------
// Daemon side
// ---------------------------------------------------------------------------------------------

/// How the daemon launches workers.
#[derive(Debug, Clone, Default)]
pub struct WorkerLaunch {
    /// Executable to run (`/proc/self/exe` in production; the built binary in tests).
    pub exe: Option<std::path::PathBuf>,
    /// Non-root sandbox: the worker skips PAM and privilege changes and accepts this password.
    pub sandbox_password: Option<String>,
}

impl WorkerLaunch {
    fn exe(&self) -> std::path::PathBuf {
        self.exe
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from("/proc/self/exe"))
    }
}

/// Daemon-side handle to one running session worker.
pub struct WorkerHandle {
    proc: Supervised,
    sock: OwnedFd,
    user: String,
    session_pid: Option<libc::pid_t>,
    /// pidfd of the session leader, opened while it was provably the worker's child: keeps
    /// the leader's identity for group cleanup after the worker itself is gone.
    session_leader: Option<PidFd>,
    closed: bool,
}

impl std::fmt::Debug for WorkerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerHandle")
            .field("pid", &self.proc.pid())
            .field("user", &self.user)
            .field("session_pid", &self.session_pid)
            .finish()
    }
}

impl WorkerHandle {
    /// Spawn a worker and send it `begin`. `keep_fd` (if any) is inherited by the worker under
    /// the same number so it can be passed on to the session process (the greeter's IPC fd).
    pub fn spawn(
        launch: &WorkerLaunch,
        begin: &BeginAuth,
        keep_fd: Option<RawFd>,
    ) -> io::Result<Self> {
        let (parent, child) = seqpacket_pair()?;
        let child_fd = child.as_raw_fd();
        let mut cmd = Command::new(launch.exe());
        cmd.arg("--session-worker")
            .env_clear()
            .env("PATH", session::DEFAULT_USER_PATH)
            .env(WORKER_FD_ENV, child_fd.to_string())
            .env(session::CORE_RLIMIT_ENV, session::core_limit_env_value())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        if let Some(pw) = &launch.sandbox_password {
            cmd.env(SANDBOX_ENV, "1").env(SANDBOX_PASSWORD_ENV, pw);
            if let Some(v) = std::env::var_os(SANDBOX_SESSION_PROMPT_ENV) {
                cmd.env(SANDBOX_SESSION_PROMPT_ENV, v);
            }
        }
        // SAFETY: only async-signal-safe setsid/fcntl/close_range calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                crate::supervise::reset_child_signal_mask();
                // The worker leads its own session and process group: whatever logind or a
                // terminal does to the login session (SIGHUP/SIGTERM to the scope, a hangup
                // of a controlling terminal a PAM module opened) can never reach the daemon,
                // and the daemon's own group signals never reach the login session.
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                cloexec_all_from_3();
                for fd in [Some(child_fd), keep_fd].into_iter().flatten() {
                    let fl = libc::fcntl(fd, libc::F_GETFD);
                    if fl < 0 || libc::fcntl(fd, libc::F_SETFD, fl & !libc::FD_CLOEXEC) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let proc = Supervised::spawn(&mut cmd)?;
        drop(child);
        let mut w = Self {
            proc,
            sock: parent,
            user: begin.user.clone().unwrap_or_default(),
            session_pid: None,
            session_leader: None,
            closed: false,
        };
        if let Err(e) = send_json(w.sock_fd(), &ToWorker::Begin(begin.clone())) {
            w.abort();
            return Err(e);
        }
        Ok(w)
    }

    pub fn pid(&self) -> libc::pid_t {
        self.proc.pid()
    }

    pub fn sock_fd(&self) -> RawFd {
        self.sock.as_raw_fd()
    }

    pub fn pidfd(&self) -> RawFd {
        self.proc.pidfd()
    }

    pub fn username(&self) -> &str {
        &self.user
    }

    pub fn session_pid(&self) -> Option<libc::pid_t> {
        self.session_pid
    }

    /// Non-blocking send (never stalls the daemon on a worker that stopped reading).
    pub fn send(&self, msg: &ToWorker) -> io::Result<()> {
        if self.closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "worker closed"));
        }
        send_json_flags(self.sock_fd(), msg, true)
    }

    /// Non-blocking send of one secret reply datagram.
    pub fn send_secret(&self, sec: &SecretString) -> io::Result<()> {
        if self.closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "worker closed"));
        }
        send_dgram_flags(self.sock_fd(), b'S', sec.as_bytes(), true)
    }

    /// Remember the session leader by pidfd, but only while it is provably our worker's child
    /// (a pid reused after an instant exit would have another parent).
    fn adopt_session_leader(&mut self, pid: libc::pid_t) {
        self.session_pid = Some(pid);
        self.session_leader = None;
        if pid <= 1 {
            return;
        }
        if let Ok(fd) = PidFd::open(pid) {
            if parent_pid(pid) == Some(self.proc.pid()) {
                self.session_leader = Some(fd);
            }
        }
    }

    /// Non-blocking receive. `Err(UnexpectedEof)` once the worker closed its end.
    pub fn try_recv(&mut self) -> io::Result<Option<FromWorker>> {
        if self.closed {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "worker closed",
            ));
        }
        match recv_dgram(self.sock_fd(), true) {
            Ok(Some(Dgram::Json(body))) => {
                let msg: FromWorker = serde_json::from_slice(&body)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                if let FromWorker::SessionStarted { pid } = msg {
                    self.adopt_session_leader(pid);
                }
                Ok(Some(msg))
            }
            Ok(Some(Dgram::Secret(_))) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "worker sent a secret datagram",
            )),
            Ok(None) => Ok(None),
            Err(e) => {
                if e.kind() == io::ErrorKind::UnexpectedEof {
                    self.closed = true;
                }
                Err(e)
            }
        }
    }

    /// Wait up to `timeout` for one message (stop signals are honoured via `signals`).
    pub fn recv_timeout(
        &mut self,
        timeout: Duration,
        signals: Option<&Signals>,
    ) -> io::Result<Option<FromWorker>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(m) = self.try_recv()? {
                return Ok(Some(m));
            }
            if signals.is_some_and(|s| s.pump()) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "stop requested"));
            }
            let rem = supervise::remaining(deadline);
            if rem.is_zero() {
                return Ok(None);
            }
            let mut p = vec![pfd(self.sock_fd(), libc::POLLIN)];
            if let Some(s) = signals {
                p.push(pfd(s.fd(), libc::POLLIN));
            }
            poll_fds(&mut p, timeout_ms(Some(rem)))?;
        }
    }

    pub fn has_exited(&mut self) -> bool {
        self.proc.has_exited()
    }

    /// Abort an authentication-phase worker (no session open yet): close the socket, give it a
    /// moment to `pam_end`, then `SIGKILL` and reap. Never blocks more than ~200 ms.
    pub fn abort(&mut self) {
        self.close_sock();
        if self.proc.wait_timeout(Duration::from_millis(200)).is_none() {
            self.proc.terminate(Duration::ZERO, false);
        }
    }

    fn close_sock(&mut self) {
        if !self.closed {
            unsafe {
                libc::shutdown(self.sock_fd(), libc::SHUT_RDWR);
            }
            self.closed = true;
        }
    }

    /// Ask the worker to end its session and close PAM, waiting up to `grace`; then `SIGKILL`
    /// the worker and drain whatever is left of the session's process group. A worker that
    /// is already gone still gets its session group drained.
    pub fn shutdown(&mut self, grace: Duration) {
        if self.proc.has_exited() {
            let _ = self.proc.try_status();
            self.close_sock();
            self.drain_session_group(SESSION_DRAIN_GRACE);
            return;
        }
        if self.send(&ToWorker::Terminate).is_err() {
            // Queue full or socket gone: SIGTERM reaches the worker's signalfd and triggers the
            // same orderly teardown.
            self.proc.signal(libc::SIGTERM, false);
        }
        if self.proc.wait_timeout(grace).is_none() {
            crate::log_msg(&format!(
                "session worker {} did not finish within {grace:?}; killing it",
                self.proc.pid()
            ));
            self.proc.terminate(Duration::ZERO, false);
            self.drain_session_group(Duration::ZERO);
        } else {
            self.drain_session_group(SESSION_DRAIN_GRACE);
        }
        self.close_sock();
    }

    /// Cleanup when the worker ended without tearing its session down: `SIGTERM` the session's
    /// process group, give it `grace`, then `SIGKILL` what is left.
    ///
    /// `-pid` is only ever signalled while it provably names the original group: while the
    /// leader (held by pidfd) is alive, its pid and group id cannot be reused; once it is gone,
    /// the group id stays reserved exactly as long as members are left, and with none left
    /// nothing is signalled.
    pub fn drain_session_group(&mut self, grace: Duration) {
        let Some(pid) = self.session_pid.filter(|&p| p > 1) else {
            return;
        };
        let leader_alive = self.session_leader.as_ref().is_some_and(|l| !l.has_exited());
        if leader_alive || !process_group_members(pid, 0).is_empty() {
            if let Some(l) = self.session_leader.as_ref().filter(|_| leader_alive) {
                l.send_signal(libc::SIGTERM);
            }
            unsafe {
                let _ = libc::kill(-pid, libc::SIGTERM);
            }
            let deadline = Instant::now() + grace;
            if !wait_group_empty(pid, 0, deadline) {
                if let Some(l) = self.session_leader.as_ref().filter(|l| !l.has_exited()) {
                    l.send_signal(libc::SIGKILL);
                }
                if !process_group_members(pid, 0).is_empty() {
                    unsafe {
                        let _ = libc::kill(-pid, libc::SIGKILL);
                    }
                }
            }
        }
        self.session_pid = None;
        self.session_leader = None;
    }

    /// Reap the worker (it must already have exited or be about to).
    pub fn reap(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        self.proc.wait_timeout(timeout)
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        if !self.proc.has_exited() {
            self.shutdown(WORKER_SHUTDOWN_GRACE);
        } else {
            let _ = self.proc.try_status();
        }
    }
}

/// An authenticated identity whose PAM transaction lives in a worker.
#[derive(Debug)]
pub struct WorkerSession {
    worker: WorkerHandle,
}

impl AuthSessionHandle for WorkerSession {
    fn username(&self) -> &str {
        self.worker.username()
    }
    fn into_worker(self: Box<Self>) -> Option<WorkerHandle> {
        Some(self.worker)
    }
}

/// Authentication-phase adapter used by [`AuthTransaction`].
pub struct WorkerAuth {
    worker: Option<WorkerHandle>,
    pending: VecDeque<ConvEvent>,
    requested_user: String,
    /// The worker is blocked in a conversation prompt and expects exactly one reply.
    prompt_outstanding: bool,
}

impl WorkerAuth {
    fn failed(user: String, msg: String) -> Self {
        let mut pending = VecDeque::new();
        pending.push_back(ConvEvent::AuthComplete {
            authenticated: false,
            username: user.clone(),
            error: Some(msg),
            session: None,
        });
        Self {
            worker: None,
            pending,
            requested_user: user,
            prompt_outstanding: false,
        }
    }

    pub fn poll_fd(&self) -> Option<RawFd> {
        self.worker.as_ref().map(|w| w.sock_fd())
    }

    fn finish_failed(&mut self, error: Option<String>) -> ConvEvent {
        if let Some(mut w) = self.worker.take() {
            w.abort();
        }
        ConvEvent::AuthComplete {
            authenticated: false,
            username: self.requested_user.clone(),
            error,
            session: None,
        }
    }

    pub fn try_event(&mut self) -> Option<ConvEvent> {
        if let Some(ev) = self.pending.pop_front() {
            return Some(ev);
        }
        let w = self.worker.as_mut()?;
        match w.try_recv() {
            Ok(None) => None,
            Ok(Some(FromWorker::Prompt { text, secret })) => {
                self.prompt_outstanding = true;
                Some(ConvEvent::Prompt { text, secret })
            }
            Ok(Some(FromWorker::Message { text, is_error })) => {
                Some(ConvEvent::Message { text, is_error })
            }
            Ok(Some(FromWorker::AuthResult { ok: true, user, .. })) => {
                let mut w = self.worker.take()?;
                w.user = user.clone();
                Some(ConvEvent::AuthComplete {
                    authenticated: true,
                    username: user,
                    error: None,
                    session: Some(Box::new(WorkerSession { worker: w })),
                })
            }
            Ok(Some(FromWorker::AuthResult {
                ok: false, error, ..
            })) => Some(self.finish_failed(error)),
            Ok(Some(FromWorker::Fatal { message })) => {
                crate::log_msg(&format!("session worker: {message}"));
                Some(self.finish_failed(Some(message)))
            }
            Ok(Some(other)) => {
                crate::log_msg(&format!(
                    "session worker: unexpected message during auth: {other:?}"
                ));
                Some(self.finish_failed(None))
            }
            Err(e) => {
                crate::log_msg(&format!("session worker ended during authentication: {e}"));
                Some(self.finish_failed(Some("The sign-in service stopped unexpectedly.".into())))
            }
        }
    }

    pub fn recv_event_timeout(&mut self, timeout: Duration) -> Option<ConvEvent> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(ev) = self.try_event() {
                return Some(ev);
            }
            let fd = self.poll_fd()?;
            let rem = supervise::remaining(deadline);
            if rem.is_zero() {
                return None;
            }
            let mut p = [pfd(fd, libc::POLLIN)];
            let _ = poll_fds(&mut p, timeout_ms(Some(rem)));
        }
    }

    /// Forward one reply. A response is only sent while the worker waits on a prompt (one
    /// reply per prompt); a send that would block fails the attempt instead of stalling.
    pub fn send_reply(&mut self, reply: ConvReply) -> bool {
        let Some(w) = self.worker.as_ref() else {
            return false;
        };
        match reply {
            ConvReply::Response(mut sec) => {
                let ok = self.prompt_outstanding && w.send_secret(&sec).is_ok();
                sec.wipe();
                if ok {
                    self.prompt_outstanding = false;
                }
                ok
            }
            ConvReply::Cancel => w.send(&ToWorker::Cancel).is_ok(),
        }
    }

    pub fn cancel(&mut self) {
        if let Some(mut w) = self.worker.take() {
            w.abort();
        }
        self.pending.clear();
    }
}

/// Production authenticator: every transaction runs in its own `--session-worker` process.
pub struct WorkerAuthenticator {
    pub tty: String,
    pub xdisplay: String,
    pub launch: WorkerLaunch,
}

impl Authenticator for WorkerAuthenticator {
    fn start_auth(
        &self,
        service: &str,
        user: Option<String>,
        interactive: bool,
        _wake: WakeFn,
    ) -> AuthTransaction {
        let begin = BeginAuth {
            service: service.to_string(),
            user: user.clone(),
            interactive,
            tty: self.tty.clone(),
            xdisplay: self.xdisplay.clone(),
        };
        let requested = user.unwrap_or_default();
        match WorkerHandle::spawn(&self.launch, &begin, None) {
            Ok(w) => AuthTransaction::from_worker(WorkerAuth {
                worker: Some(w),
                pending: VecDeque::new(),
                requested_user: requested,
                prompt_outstanding: false,
            }),
            Err(e) => {
                crate::log_msg(&format!("failed to start session worker: {e}"));
                AuthTransaction::from_worker(WorkerAuth::failed(
                    requested,
                    "The sign-in service could not be started.".into(),
                ))
            }
        }
    }
}

/// Blocking, non-interactive authentication through a worker (first-boot autologin and the
/// greeter's PAM session). Returns the authenticated worker or a reason.
pub fn authenticate_blocking(
    launch: &WorkerLaunch,
    begin: &BeginAuth,
    keep_fd: Option<RawFd>,
    signals: Option<&Signals>,
    timeout: Duration,
) -> Result<WorkerHandle, String> {
    let mut w =
        WorkerHandle::spawn(launch, begin, keep_fd).map_err(|e| format!("spawn worker: {e}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        let rem = supervise::remaining(deadline);
        if rem.is_zero() {
            w.abort();
            return Err("authentication timed out".into());
        }
        match w.recv_timeout(rem, signals) {
            Ok(Some(FromWorker::AuthResult { ok: true, user, .. })) => {
                w.user = user;
                return Ok(w);
            }
            Ok(Some(FromWorker::AuthResult {
                ok: false, error, ..
            })) => {
                w.abort();
                return Err(error.unwrap_or_else(|| "authentication failed".into()));
            }
            Ok(Some(FromWorker::Message { text, .. })) => {
                crate::log_msg(&format!("PAM ({}): {}", begin.service, text.trim()));
            }
            Ok(Some(FromWorker::Prompt { .. })) => {
                // Non-interactive conversations never prompt; the worker fails the request.
            }
            Ok(Some(FromWorker::Fatal { message })) => {
                w.abort();
                return Err(message);
            }
            Ok(Some(other)) => {
                w.abort();
                return Err(format!("unexpected worker message: {other:?}"));
            }
            Ok(None) => {}
            Err(e) => {
                w.abort();
                return Err(format!("worker: {e}"));
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Worker side
// ---------------------------------------------------------------------------------------------

/// What the worker's blocking receive produced.
enum Incoming {
    Msg(ToWorker),
    Secret(SecretString),
    /// Socket closed, a terminating signal, or a protocol error: tear down.
    Gone,
}

struct WorkerIo {
    sock: RawFd,
    sig: SignalFd,
    /// Conversation prompts can only be answered while the greeter is attached (during
    /// authentication). Cleared once authentication is over.
    prompts_allowed: Cell<bool>,
}

impl WorkerIo {
    fn send(&self, msg: &FromWorker) {
        if let Err(e) = send_json(self.sock, msg) {
            if e.raw_os_error() != Some(libc::EPIPE) {
                crate::log_msg(&format!("session worker: send failed: {e}"));
            }
        }
    }

    /// Wait for one message on the socket, or a terminating signal, or extra fd readiness.
    /// Returns `(incoming, extra_ready)`.
    fn wait(&self, extra: Option<RawFd>) -> (Option<Incoming>, bool) {
        loop {
            let mut p = vec![
                pfd(self.sock, libc::POLLIN),
                pfd(self.sig.fd(), libc::POLLIN),
            ];
            if let Some(fd) = extra {
                p.push(pfd(fd, libc::POLLIN));
            }
            if poll_fds(&mut p, -1).is_err() {
                return (Some(Incoming::Gone), false);
            }
            if ready(&p[1]) {
                let sigs = self.sig.drain();
                if sigs
                    .iter()
                    .any(|(s, _)| matches!(*s, libc::SIGTERM | libc::SIGINT | libc::SIGHUP))
                {
                    return (Some(Incoming::Gone), false);
                }
            }
            let extra_ready = p.get(2).is_some_and(ready);
            if ready(&p[0]) {
                let inc = match recv_dgram(self.sock, true) {
                    Ok(Some(Dgram::Json(body))) => {
                        match serde_json::from_slice::<ToWorker>(&body) {
                            Ok(m) => Incoming::Msg(m),
                            Err(_) => Incoming::Gone,
                        }
                    }
                    Ok(Some(Dgram::Secret(s))) => Incoming::Secret(s),
                    Ok(None) => {
                        if extra_ready {
                            return (None, true);
                        }
                        continue;
                    }
                    Err(_) => Incoming::Gone,
                };
                return (Some(inc), extra_ready);
            }
            if extra_ready {
                return (None, true);
            }
        }
    }
}

/// Conversation relayed to the daemon (and on to the greeter) over the worker socket.
struct SocketConv {
    io: *const WorkerIo,
    aborted: bool,
}

impl Conversation for SocketConv {
    fn prompt(&mut self, text: &str, secret: bool) -> Option<SecretString> {
        if self.aborted {
            return None;
        }
        // SAFETY: `io` outlives the PAM handle (both owned by `worker_main`'s frame).
        let io = unsafe { &*self.io };
        if !io.prompts_allowed.get() {
            // Nobody is left to answer (the greeter is gone): fail the module's conversation
            // at once rather than blocking session startup forever.
            crate::log_msg("session worker: refusing a PAM prompt after authentication");
            return None;
        }
        io.send(&FromWorker::Prompt {
            text: text.to_string(),
            secret,
        });
        loop {
            match io.wait(None).0 {
                Some(Incoming::Secret(s)) => return Some(s),
                Some(Incoming::Msg(ToWorker::Cancel))
                | Some(Incoming::Msg(ToWorker::Terminate))
                | Some(Incoming::Gone) => {
                    self.aborted = true;
                    return None;
                }
                Some(Incoming::Msg(_)) | None => continue,
            }
        }
    }

    fn message(&mut self, text: &str, is_error: bool) {
        let io = unsafe { &*self.io };
        io.send(&FromWorker::Message {
            text: text.to_string(),
            is_error,
        });
    }
}

/// The PAM operations the worker needs; real Linux-PAM or the non-root sandbox stand-in.
trait PamOps {
    fn set_tty(&mut self, tty: &str);
    fn set_xdisplay(&mut self, display: &str);
    fn authenticate(&mut self) -> Result<(), PamFailure>;
    fn username(&self) -> &str;
    fn put_env(&mut self, key: &str, val: &str) -> Result<(), String>;
    fn open_session(&mut self) -> Result<(), PamFailure>;
    fn env_list(&self) -> Vec<(String, String)>;
    fn close_session(&mut self);
}

impl PamOps for PamSession {
    fn set_tty(&mut self, tty: &str) {
        PamSession::set_tty(self, tty)
    }
    fn set_xdisplay(&mut self, display: &str) {
        PamSession::set_xdisplay(self, display)
    }
    fn authenticate(&mut self) -> Result<(), PamFailure> {
        PamSession::authenticate(self)
    }
    fn username(&self) -> &str {
        PamSession::username(self)
    }
    fn put_env(&mut self, key: &str, val: &str) -> Result<(), String> {
        PamSession::put_env(self, key, val)
    }
    fn open_session(&mut self) -> Result<(), PamFailure> {
        PamSession::open_session(self)
    }
    fn env_list(&self) -> Vec<(String, String)> {
        PamSession::env_list(self)
    }
    fn close_session(&mut self) {
        PamSession::close_session(self)
    }
}

/// Non-root sandbox PAM: same conversation shape (`login:` / `Password:`), fixed password,
/// no credentials or logind. Only reachable when the worker runs without root.
struct SandboxPam {
    conv: Box<dyn Conversation>,
    user: String,
    interactive: bool,
    password: String,
    env: Vec<(String, String)>,
}

impl PamOps for SandboxPam {
    fn set_tty(&mut self, _tty: &str) {}
    fn set_xdisplay(&mut self, _display: &str) {}
    fn authenticate(&mut self) -> Result<(), PamFailure> {
        let invalid = |m: String| PamFailure::new(PAM_SYSTEM_ERR, PamPhase::UserValidation, m);
        let aborted = || PamFailure::new(PAM_CONV_ERR, PamPhase::Authenticate, "conversation aborted");
        if !self.interactive {
            return crate::pam::validate_pam_username(&self.user).map(|_| ()).map_err(invalid);
        }
        if self.user.is_empty() {
            let mut u = self.conv.prompt("login:", false).ok_or_else(aborted)?;
            self.user = u.as_str().trim().to_string();
            u.wipe();
        }
        let mut pw = self.conv.prompt("Password:", true).ok_or_else(aborted)?;
        let ok = pw.as_bytes() == self.password.as_bytes();
        pw.wipe();
        if !ok {
            return Err(PamFailure::new(PAM_AUTH_ERR, PamPhase::Authenticate, "Authentication failure"));
        }
        crate::pam::validate_pam_username(&self.user).map(|_| ()).map_err(invalid)
    }
    fn username(&self) -> &str {
        &self.user
    }
    fn put_env(&mut self, key: &str, val: &str) -> Result<(), String> {
        self.env.push((key.to_string(), val.to_string()));
        Ok(())
    }
    fn open_session(&mut self) -> Result<(), PamFailure> {
        // Same conversation rules as real PAM: a session-phase module asking a question.
        if std::env::var_os(SANDBOX_SESSION_PROMPT_ENV).is_some() {
            let answer = self.conv.prompt("Session module question:", false);
            if answer.is_none() {
                return Err(PamFailure::new(
                    PAM_CONV_ERR,
                    PamPhase::OpenSession,
                    "pam_open_session: Conversation error",
                ));
            }
        }
        Ok(())
    }
    fn env_list(&self) -> Vec<(String, String)> {
        self.env.clone()
    }
    fn close_session(&mut self) {}
}

fn worker_fatal(io: &WorkerIo, msg: String) -> ExitCode {
    crate::log_msg(&format!("session worker: {msg}"));
    io.send(&FromWorker::Fatal { message: msg });
    ExitCode::from(1)
}

/// Entry point for `nfua-dm --session-worker`.
pub fn worker_main() -> ExitCode {
    unsafe {
        // Die with the daemon: SIGTERM arrives through the signalfd and tears the session down.
        // Armed before reading the parent pid, so a daemon that dies in between is noticed.
        if libc::prctl(
            libc::PR_SET_PDEATHSIG,
            libc::SIGTERM as libc::c_ulong,
            0,
            0,
            0,
        ) != 0
        {
            return ExitCode::from(1);
        }
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        // Nothing inherited (worker socket, a greeter fd to pass on) may leak into processes
        // that PAM modules fork; the session spawn clears CLOEXEC only on its own keep_fd.
        cloexec_all_from_3();
    }
    // The daemon's original core limit is restored for the session; the worker itself keeps
    // only a zero soft limit (non-dumpable anyway).
    session::adopt_core_limit_from_env();
    session::harden_core_limit();
    std::env::remove_var(session::CORE_RLIMIT_ENV);
    let parent = unsafe { libc::getppid() };
    if parent <= 1 {
        return ExitCode::from(1);
    }
    let Some(sock) = std::env::var(WORKER_FD_ENV)
        .ok()
        .and_then(|v| v.parse::<RawFd>().ok())
        .filter(|&fd| fd >= 3)
    else {
        crate::log_msg("session worker: missing or invalid worker fd");
        return ExitCode::from(2);
    };
    let sandbox = std::env::var(SANDBOX_ENV).as_deref() == Ok("1");
    let sandbox_password = std::env::var(SANDBOX_PASSWORD_ENV).unwrap_or_default();
    // Never leave sandbox secrets in the environment of anything we exec.
    std::env::remove_var(SANDBOX_PASSWORD_ENV);
    std::env::remove_var(WORKER_FD_ENV);
    unsafe {
        let fl = libc::fcntl(sock, libc::F_GETFD);
        if fl < 0 {
            return ExitCode::from(2);
        }
        libc::fcntl(sock, libc::F_SETFD, fl | libc::FD_CLOEXEC);
    }
    let sig = match SignalFd::block_and_open(&[libc::SIGTERM, libc::SIGINT, libc::SIGHUP]) {
        Ok(s) => s,
        Err(e) => {
            crate::log_msg(&format!("session worker: signalfd: {e}"));
            return ExitCode::from(2);
        }
    };
    let io = WorkerIo {
        sock,
        sig,
        prompts_allowed: Cell::new(true),
    };
    let is_root = unsafe { libc::geteuid() } == 0;
    if sandbox && is_root {
        return worker_fatal(&io, "sandbox mode refused for a root worker".into());
    }
    if !sandbox && !is_root {
        return worker_fatal(&io, "session worker requires root".into());
    }

    let begin = match io.wait(None).0 {
        Some(Incoming::Msg(ToWorker::Begin(b))) => b,
        _ => return ExitCode::from(1),
    };

    let conv = Box::new(SocketConv {
        io: &io as *const WorkerIo,
        aborted: false,
    });
    let mut pam: Box<dyn PamOps> = if sandbox {
        Box::new(SandboxPam {
            conv,
            user: begin.user.clone().unwrap_or_default(),
            interactive: begin.interactive,
            password: sandbox_password,
            env: Vec::new(),
        })
    } else {
        match PamSession::start(
            &begin.service,
            begin.user.as_deref(),
            conv,
            begin.interactive,
        ) {
            Ok(p) => Box::new(p),
            Err(e) => return worker_fatal(&io, e),
        }
    };
    pam.set_tty(&begin.tty);
    pam.set_xdisplay(&begin.xdisplay);

    let auth = pam.authenticate();
    // The greeter's part of the conversation is over either way.
    io.prompts_allowed.set(false);
    if let Err(e) = auth {
        let user = begin.user.clone().unwrap_or_default();
        let credential = e.is_credential_failure();
        // Never log the typed name: it may be a password entered in the wrong field.
        crate::log_msg(&format!(
            "authentication via {} failed: {:?}, PAM code {}",
            begin.service, e.phase, e.code
        ));
        if credential && !sandbox && begin.interactive {
            accounting::failed_login(&user, &begin.xdisplay);
        }
        io.send(&FromWorker::AuthResult {
            ok: false,
            user,
            error: if credential { None } else { Some(e.message) },
            code: Some(e.code),
            phase: Some(e.phase),
        });
        drop(pam);
        return ExitCode::from(1);
    }
    let canonical = pam.username().to_string();
    io.send(&FromWorker::AuthResult {
        ok: true,
        user: canonical.clone(),
        error: None,
        code: None,
        phase: None,
    });

    // Hold the authenticated transaction until the daemon asks for a session or drops us.
    let spec = loop {
        match io.wait(None).0 {
            Some(Incoming::Msg(ToWorker::OpenSession(spec))) => break spec,
            Some(Incoming::Secret(mut s)) => s.wipe(),
            Some(Incoming::Msg(ToWorker::Begin(_))) => {}
            _ => return ExitCode::SUCCESS,
        }
    };
    run_session(&io, pam.as_mut(), &spec, &canonical, !sandbox)
}

/// `initgroups(3)` for the session user, in the worker, BEFORE `pam_setcred`: credential
/// modules such as `pam_group` add to this list, and the session inherits the PAM-adjusted
/// set instead of a freshly computed one (LightDM order).
fn init_user_groups(user: &DmUser) -> Result<(), String> {
    let name = CString::new(user.name.as_str()).map_err(|_| "user name contains NUL".to_string())?;
    if unsafe { libc::initgroups(name.as_ptr(), user.gid) } != 0 {
        return Err(format!(
            "initgroups for uid {}: {}",
            user.uid,
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// A production user session must be a registered logind session (`pam_systemd` is only
/// `optional` in the distro stacks, so a failure there is otherwise silent).
pub fn check_logind_registration(pam_env: &[(String, String)]) -> Result<(), String> {
    let has = |k: &str| pam_env.iter().any(|(n, v)| n == k && !v.trim().is_empty());
    match (has("XDG_SESSION_ID"), has("XDG_RUNTIME_DIR")) {
        (true, true) => Ok(()),
        (sid, rt) => Err(format!(
            "logind did not register the session (XDG_SESSION_ID {}, XDG_RUNTIME_DIR {})",
            if sid { "set" } else { "missing" },
            if rt { "set" } else { "missing" }
        )),
    }
}

/// `allow` entries are exact names, or a prefix ending in `*` (`LC_*`).
pub fn env_allowed(allow: &[String], key: &str) -> bool {
    allow.iter().any(|a| match a.strip_suffix('*') {
        Some(prefix) => key.starts_with(prefix),
        None => a == key,
    })
}

fn run_session(
    io: &WorkerIo,
    pam: &mut dyn PamOps,
    spec: &SessionSpec,
    canonical: &str,
    drop_privs: bool,
) -> ExitCode {
    if spec.user.name != canonical {
        return worker_fatal(io, "session user does not match the authenticated user".into());
    }
    if drop_privs && (spec.user.uid == 0 || spec.user.gid == 0) && spec.kind == SessionKind::Greeter
    {
        return worker_fatal(io, "refusing to run the greeter with uid/gid 0".into());
    }
    // The session runs on a fresh X server: PAM_TTY/PAM_XDISPLAY follow its display.
    pam.set_tty(&spec.xdisplay);
    pam.set_xdisplay(&spec.xdisplay);
    for (k, v) in &spec.pam_env {
        let _ = pam.put_env(k, v);
    }
    if drop_privs {
        if let Err(e) = init_user_groups(&spec.user) {
            return worker_fatal(io, e);
        }
    }
    if let Err(e) = pam.open_session() {
        let ec = worker_fatal(io, e.to_string());
        // Compensating teardown: modules that succeeded before the failure are closed too.
        pam.close_session();
        return ec;
    }
    let mut pam_vars = pam.env_list();
    if drop_privs && spec.kind == SessionKind::User {
        // Every login (the 2nd and 3rd after a sign-out too) gets the user's own runtime dir
        // and session bus, even when a PAM module left them out or stale.
        for note in session::ensure_runtime_env(&mut pam_vars, spec.user.uid, Path::new("/run/user")) {
            crate::log_msg(&format!("session worker: {note}"));
        }
        if let Err(e) = check_logind_registration(&pam_vars) {
            let ec = worker_fatal(io, e);
            pam.close_session();
            return ec;
        }
    }
    if let Some(allow) = &spec.pam_env_allow {
        pam_vars.retain(|(k, _)| env_allowed(allow, k));
    }
    let env: BTreeMap<String, String> = session::merge_session_env(&pam_vars, &spec.env);

    // Groups: inherited from the worker (initgroups + whatever pam_setcred added).
    let ident = drop_privs.then_some(SpawnIdentity {
        uid: spec.user.uid,
        gid: spec.user.gid,
        groups: None,
    });

    if let Some(src) = &spec.merge_xauthority {
        session::merge_home_xauthority(&spec.user, ident.as_ref(), src, spec.display_num);
    }

    let home = if spec.user.home.is_empty() {
        None
    } else {
        Some(spec.user.home.as_str())
    };
    let greeter = spec.kind == SessionKind::Greeter;
    let mut child = match session::spawn_session_process(
        &spec.program,
        &spec.args,
        &env,
        &SpawnOpts {
            ident: ident.as_ref(),
            home,
            keep_fd: spec.keep_fd,
            // The leader dies with its worker: no desktop outlives the PAM session.
            die_with_parent: true,
            refuse_root: greeter,
            // A user session's output never reaches the root daemon's journal stream
            // (`Xsession` keeps its own `~/.xsession-errors`); the greeter is ours.
            stderr_to_log: greeter,
        },
    ) {
        Ok(c) => c,
        Err(e) => {
            let ec = worker_fatal(io, format!("failed to start {}: {e}", spec.program));
            pam.close_session();
            return ec;
        }
    };
    if let Some(fd) = spec.keep_fd {
        // The session process owns the passed-through fd now.
        unsafe {
            libc::close(fd);
        }
    }
    let record = (drop_privs && !greeter).then(|| LoginRecord {
        user: spec.user.name.clone(),
        display: spec.xdisplay.clone(),
        pid: child.pid(),
    });
    if let Some(r) = &record {
        accounting::session_started(r);
    }
    io.send(&FromWorker::SessionStarted { pid: child.pid() });

    let status = loop {
        let (inc, exited) = io.wait(Some(child.pidfd()));
        if exited {
            // The leader is gone but stays unreaped (pinning its group id) until the rest of
            // its process group has been asked to leave and, if needed, killed.
            if let Some(st) = child.terminate(SESSION_DRAIN_GRACE, true) {
                break st;
            }
        }
        match inc {
            Some(Incoming::Msg(ToWorker::Terminate)) | Some(Incoming::Gone) => {
                let grace = if greeter {
                    Duration::from_secs(3)
                } else {
                    SESSION_TERM_GRACE
                };
                match child.terminate(grace, true) {
                    Some(st) => break st,
                    None => continue,
                }
            }
            Some(Incoming::Secret(mut s)) => s.wipe(),
            _ => {}
        }
    };

    if let Some(r) = &record {
        accounting::session_ended(r);
    }
    pam.close_session();
    if drop_privs && !greeter {
        // An unlocked login keyring never outlives its login (and never piles up, one per
        // sign-in, in a scope logind keeps `closing`).
        session::end_leftover_secret_daemons(spec.user.uid);
    }
    use std::os::unix::process::ExitStatusExt;
    io.send(&FromWorker::SessionEnded {
        code: status.code().unwrap_or(-1),
        signal: status.signal().unwrap_or(0),
    });
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_datagram_roundtrip_json_and_secret() {
        let (a, b) = seqpacket_pair().unwrap();
        send_json(a.as_raw_fd(), &ToWorker::Cancel).unwrap();
        send_dgram_flags(a.as_raw_fd(), b'S', b"hunter2", false).unwrap();
        match recv_dgram(b.as_raw_fd(), true).unwrap() {
            Some(Dgram::Json(body)) => {
                assert!(matches!(
                    serde_json::from_slice::<ToWorker>(&body).unwrap(),
                    ToWorker::Cancel
                ))
            }
            _ => panic!("expected JSON datagram"),
        }
        match recv_dgram(b.as_raw_fd(), true).unwrap() {
            Some(Dgram::Secret(s)) => assert_eq!(s.as_bytes(), b"hunter2"),
            _ => panic!("expected secret datagram"),
        }
        assert!(recv_dgram(b.as_raw_fd(), true).unwrap().is_none());
        drop(a);
        let err = recv_dgram(b.as_raw_fd(), true).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    /// The worker leads its own session and group: logind's SIGHUP/SIGTERM to a login scope
    /// and any terminal hangup stay with the login, never the daemon.
    #[test]
    fn test_worker_runs_in_its_own_session() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("nfua-dm-worker-sid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("worker-standin");
        std::fs::write(&exe, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let launch = WorkerLaunch { exe: Some(exe), sandbox_password: None };
        let begin = BeginAuth {
            service: "x".into(),
            user: None,
            interactive: false,
            tty: ":180".into(),
            xdisplay: ":180".into(),
        };
        let mut w = WorkerHandle::spawn(&launch, &begin, None).unwrap();
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", w.pid())).unwrap();
        // Fields after "(comm)": state ppid pgrp session …
        let rest: Vec<&str> = stat.rsplit_once(')').unwrap().1.split_whitespace().collect();
        let (pgrp, sid): (i32, i32) = (rest[2].parse().unwrap(), rest[3].parse().unwrap());
        let me = unsafe { libc::getsid(0) };
        w.abort();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(sid, w.pid(), "worker must be a session leader");
        assert_eq!(pgrp, w.pid());
        assert_ne!(sid, me);
    }

    #[test]
    fn test_credential_failures_are_classified_by_pam_code_not_text() {
        use crate::pam::{PAM_MAXTRIES, PAM_USER_UNKNOWN};
        // Localized text, credential code: still a credential failure.
        assert!(PamFailure::new(PAM_AUTH_ERR, PamPhase::Authenticate, "Помилка автентифікації")
            .is_credential_failure());
        assert!(PamFailure::new(PAM_USER_UNKNOWN, PamPhase::Authenticate, "x").is_credential_failure());
        assert!(PamFailure::new(PAM_MAXTRIES, PamPhase::Authenticate, "x").is_credential_failure());
        // English "Authentication failure" text from another phase/code is NOT hidden.
        assert!(!PamFailure::new(13, PamPhase::AccountMgmt, "Authentication failure").is_credential_failure());
        assert!(!PamFailure::new(PAM_AUTH_ERR, PamPhase::AccountMgmt, "x").is_credential_failure());
        assert!(!PamFailure::new(20, PamPhase::ChangeExpiredAuthtok, "x").is_credential_failure());
    }

    #[test]
    fn test_env_allow_prefix_and_logind_check() {
        let allow: Vec<String> = ["XDG_RUNTIME_DIR", "LANG", "LC_*"].iter().map(|s| s.to_string()).collect();
        assert!(env_allowed(&allow, "LANG"));
        assert!(env_allowed(&allow, "LC_TIME"));
        assert!(env_allowed(&allow, "XDG_RUNTIME_DIR"));
        assert!(!env_allowed(&allow, "LANGUAGE_X"));
        assert!(!env_allowed(&allow, "PATH"));
        let ok = vec![
            ("XDG_SESSION_ID".to_string(), "4".to_string()),
            ("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string()),
        ];
        assert!(check_logind_registration(&ok).is_ok());
        assert!(check_logind_registration(&ok[..1]).is_err());
        assert!(check_logind_registration(&[("XDG_SESSION_ID".into(), " ".into())]).is_err());
    }

    /// A worker that stops reading must never block the daemon: sends fail fast once the
    /// queue is full, and a reply is only forwarded for an outstanding prompt.
    #[test]
    fn test_daemon_side_sends_never_block_and_one_reply_per_prompt() {
        let (daemon_end, _worker_end) = seqpacket_pair().unwrap();
        let mut full = false;
        let t0 = Instant::now();
        for _ in 0..100_000 {
            match send_json_flags(daemon_end.as_raw_fd(), &ToWorker::Cancel, true) {
                Ok(()) => {}
                Err(e) => {
                    assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
                    full = true;
                    break;
                }
            }
        }
        assert!(full, "queue never filled");
        assert!(t0.elapsed() < Duration::from_secs(2));

        // A WorkerAuth with no prompt outstanding refuses to forward a response at all.
        let mut wa = WorkerAuth {
            worker: None,
            pending: VecDeque::new(),
            requested_user: String::new(),
            prompt_outstanding: false,
        };
        assert!(!wa.send_reply(ConvReply::Response(SecretString::new("x".into()))));
    }

    #[test]
    fn test_session_spec_json_roundtrip() {
        let spec = SessionSpec {
            kind: SessionKind::User,
            user: DmUser {
                name: "alice".into(),
                display_name: "Alice".into(),
                uid: 1000,
                gid: 1000,
                home: "/home/alice".into(),
                shell: "/bin/bash".into(),
                image: String::new(),
                session: "nfua-rust".into(),
                logged_in: false,
                login_time: 0,
            },
            program: "/etc/X11/Xsession".into(),
            args: vec!["/usr/bin/nfua-sessiond --start".into()],
            pam_env: vec![("XDG_SESSION_CLASS".into(), "user".into())],
            env: vec![("DISPLAY".into(), ":0".into())],
            xdisplay: ":0".into(),
            display_num: 0,
            merge_xauthority: None,
            keep_fd: None,
            pam_env_allow: None,
        };
        let enc = serde_json::to_vec(&ToWorker::OpenSession(Box::new(spec))).unwrap();
        match serde_json::from_slice::<ToWorker>(&enc).unwrap() {
            ToWorker::OpenSession(s) => {
                assert_eq!(s.user.name, "alice");
                assert_eq!(s.kind, SessionKind::User);
            }
            _ => panic!(),
        }
    }
}
