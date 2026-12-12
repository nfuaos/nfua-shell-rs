//! Polkit helper backend: `/run/polkit/agent-helper.socket` + `/usr/lib/polkit-1/polkit-agent-helper-1`.
//!
//! Zero custom setuid code, zero secret logging, strict wire-character validation,
//! volatile secret wiping, explicit timeout, and guaranteed child process reaping.

use std::env;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nfua_common_rs::i18n;

use crate::local_tr;
use crate::secret::{
    has_bad_wire_chars, is_test_mode, secrets_allowed, wipe_slice, SecretBuf, HARDENING_FAILED_LOG,
};

pub const DEFAULT_HELPER_PATHS: &[&str] = &[
    "/usr/lib/polkit-1/polkit-agent-helper-1",
    "/usr/libexec/polkit-agent-helper-1",
    "/usr/lib/policykit-1/polkit-agent-helper-1",
];
pub const DEFAULT_HELPER_SOCKET: &str = "/run/polkit/agent-helper.socket";
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Longest wait for the helper socket to accept us, or for the first line (user / cookie) to be
/// written, before falling back or giving up. Cancel ends either wait at once.
pub const STARTUP_IO_BUDGET: Duration = Duration::from_secs(2);
/// Slice of a startup wait between checks of the cancel flag.
const CANCEL_CHECK: Duration = Duration::from_millis(50);
/// `close_range` flag: mark the range close-on-exec instead of closing it now.
const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelperEvent {
    PromptRequested { echo_on: bool, prompt: String },
    InfoMessage(String),
    ErrorMessage(String),
    Completed { ok: bool, error: String },
}

enum HelperCmd {
    SubmitResponse(SecretBuf),
    Cancel,
}

/// Everything the worker waits for arrives on ONE channel (UI commands and helper output
/// lines), so it can block until the next event instead of polling two sources.
enum WorkerMsg {
    Cmd(HelperCmd),
    /// One helper output line; `None` = EOF / read error.
    Line(Option<String>),
}

fn is_executable_file(p: &Path) -> bool {
    let Ok(md) = std::fs::metadata(p) else {
        return false;
    };
    if !md.is_file() {
        return false;
    }
    let Ok(cpath) = std::ffi::CString::new(p.to_string_lossy().as_bytes()) else {
        return false;
    };
    // SAFETY: `access` with a NUL-terminated path and `X_OK`.
    unsafe { libc::access(cpath.as_ptr(), libc::X_OK) == 0 }
}

pub fn find_helper_binary() -> Option<PathBuf> {
    if is_test_mode() {
        if let Ok(ov) = env::var("NFUA_POLKIT_HELPER_PATH") {
            let trimmed = ov.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
    }
    for cand in DEFAULT_HELPER_PATHS {
        let p = Path::new(cand);
        if is_executable_file(p) {
            return Some(p.to_path_buf());
        }
    }
    None
}

pub fn find_helper_socket() -> Option<PathBuf> {
    if is_test_mode() {
        let ov_sock = env::var("NFUA_POLKIT_HELPER_SOCKET").unwrap_or_default();
        let ov_path = env::var("NFUA_POLKIT_HELPER_PATH").unwrap_or_default();
        if !ov_sock.trim().is_empty() {
            return Some(PathBuf::from(ov_sock.trim()));
        }
        if !ov_path.trim().is_empty() {
            return None;
        }
    }
    if let Ok(md) = std::fs::metadata(DEFAULT_HELPER_SOCKET) {
        if md.file_type().is_socket() {
            return Some(PathBuf::from(DEFAULT_HELPER_SOCKET));
        }
    }
    None
}

fn timeout_duration() -> Duration {
    if is_test_mode() {
        if let Ok(raw) = env::var("NFUA_POLKIT_HELPER_TIMEOUT_MS") {
            if let Ok(ms) = raw.trim().parse::<u64>() {
                if ms > 0 {
                    return Duration::from_millis(ms);
                }
            }
        }
    }
    Duration::from_millis(DEFAULT_TIMEOUT_MS)
}

fn wake_fd(fd: i32) {
    if fd >= 0 {
        let b = [1u8];
        // SAFETY: Best-effort single-byte write to non-blocking wake pipe.
        unsafe {
            let _ = libc::write(fd, b.as_ptr().cast::<libc::c_void>(), 1);
        }
    }
}

fn reap_child(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        // SAFETY: Sending SIGTERM to our own spawned child process.
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
    }
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Wait until `fd` is ready for `events`, `deadline` passes (`Err`) or `cancelled` is set (`Err`).
fn wait_fd(fd: RawFd, events: i16, deadline: Instant, cancelled: &AtomicBool) -> Result<(), ()> {
    loop {
        if cancelled.load(Ordering::SeqCst) {
            return Err(());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(());
        }
        let ms = i32::try_from(left.min(CANCEL_CHECK).as_millis())
            .unwrap_or(50)
            .max(1);
        let mut p = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        // SAFETY: One valid `pollfd` owned by this frame.
        let rc = unsafe { libc::poll(&mut p, 1, ms) };
        if rc < 0 {
            if errno() == libc::EINTR {
                continue;
            }
            return Err(());
        }
        if rc > 0 {
            if p.revents & events != 0 {
                return Ok(());
            }
            return Err(());
        }
    }
}

/// Write all of `buf` to the non-blocking `fd` before `deadline`, giving up when `cancelled`.
fn write_all_deadline(
    fd: RawFd,
    buf: &[u8],
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<(), ()> {
    let mut off = 0usize;
    while off < buf.len() {
        if cancelled.load(Ordering::SeqCst) {
            return Err(());
        }
        let rest = &buf[off..];
        // SAFETY: Writing from a valid slice to a file descriptor we own.
        let n = unsafe { libc::write(fd, rest.as_ptr().cast::<libc::c_void>(), rest.len()) };
        if n > 0 {
            off += n as usize;
            continue;
        }
        match errno() {
            libc::EINTR => {}
            libc::EAGAIN => wait_fd(fd, libc::POLLOUT, deadline, cancelled)?,
            _ => return Err(()),
        }
    }
    Ok(())
}

/// Connect to the unix socket `path` without blocking past `deadline` or a cancel. The stream
/// comes back non-blocking and close-on-exec.
fn connect_unix_deadline(
    path: &Path,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Option<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: `sockaddr_un` is plain old data; all-zero is a valid value.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return None;
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, &b) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = b as libc::c_char;
    }
    let len = (std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1) as libc::socklen_t;
    // SAFETY: Plain `socket(2)` call.
    let fd = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            0,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` is a fresh socket owned by nobody else; the stream closes it on drop.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    loop {
        if cancelled.load(Ordering::SeqCst) || Instant::now() >= deadline {
            return None;
        }
        // SAFETY: `addr`/`len` describe a valid `sockaddr_un` for this call.
        let rc = unsafe {
            libc::connect(
                fd,
                (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                len,
            )
        };
        if rc == 0 {
            return Some(stream);
        }
        match errno() {
            libc::EINTR => {}
            libc::EINPROGRESS => {
                wait_fd(fd, libc::POLLOUT, deadline, cancelled).ok()?;
                let mut err: libc::c_int = 0;
                let mut elen = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                // SAFETY: Reading `SO_ERROR` into a valid `c_int`.
                let rc = unsafe {
                    libc::getsockopt(
                        fd,
                        libc::SOL_SOCKET,
                        libc::SO_ERROR,
                        (&mut err as *mut libc::c_int).cast::<libc::c_void>(),
                        &mut elen,
                    )
                };
                return (rc == 0 && err == 0).then_some(stream);
            }
            // The listener's backlog is full: try again shortly.
            libc::EAGAIN => {
                let left = deadline.saturating_duration_since(Instant::now());
                thread::sleep(left.min(Duration::from_millis(20)));
            }
            _ => return None,
        }
    }
}

/// Make the helper start clean: empty signal mask, default signal dispositions (an ignored signal
/// would otherwise survive `exec`), and nothing but its standard streams inherited.
fn harden_child_spawn(cmd: &mut Command) {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit` writes into our valid `rlimit`; read before fork, not in the child.
    let max_fd: libc::c_int = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } == 0 {
        lim.rlim_cur.clamp(1024, 65_536) as libc::c_int
    } else {
        65_536
    };
    // SAFETY: The closure runs between fork and exec and only calls async-signal-safe functions
    // (`sigemptyset`, `sigprocmask`, `sigaction`, `syscall(close_range)`, `fcntl`) on its stack.
    unsafe {
        cmd.pre_exec(move || {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            if libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut dfl: libc::sigaction = std::mem::zeroed();
            dfl.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut dfl.sa_mask);
            for sig in 1..=64 {
                if sig != libc::SIGKILL && sig != libc::SIGSTOP {
                    // Reserved / invalid numbers just fail with EINVAL.
                    libc::sigaction(sig, &dfl, std::ptr::null_mut());
                }
            }
            // stdin/stdout/stderr are already in place; everything else closes on exec (std's
            // own exec-error pipe is close-on-exec already, so spawn errors are still reported).
            if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, CLOSE_RANGE_CLOEXEC) != 0 {
                for fd in 3..max_fd {
                    let fl = libc::fcntl(fd, libc::F_GETFD);
                    if fl >= 0 && fl & libc::FD_CLOEXEC == 0 {
                        libc::fcntl(fd, libc::F_SETFD, fl | libc::FD_CLOEXEC);
                    }
                }
            }
            Ok(())
        });
    }
}

fn set_nonblocking(fd: RawFd, on: bool) -> bool {
    // SAFETY: `fcntl` flag get/set on a descriptor we own.
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        if fl < 0 {
            return false;
        }
        let next = if on {
            fl | libc::O_NONBLOCK
        } else {
            fl & !libc::O_NONBLOCK
        };
        libc::fcntl(fd, libc::F_SETFL, next) == 0
    }
}

enum Transport {
    Socket {
        writer: UnixStream,
    },
    Process {
        child: Arc<Mutex<Option<Child>>>,
        stdin: Option<std::process::ChildStdin>,
    },
}

impl Transport {
    fn write_secret_line(&mut self, secret: &SecretBuf) -> Result<(), String> {
        if has_bad_wire_chars(secret.as_bytes()) {
            return Err(i18n::tr("Invalid characters in authentication response.").into());
        }
        let mut payload = Vec::with_capacity(secret.len_bytes() + 1);
        payload.extend_from_slice(secret.as_bytes());
        payload.push(b'\n');
        let res = match self {
            Transport::Socket { writer } => writer
                .write_all(&payload)
                .and_then(|_| writer.flush())
                .map_err(|_| i18n::tr("Authentication helper connection closed unexpectedly.").to_string()),
            Transport::Process { stdin, .. } => {
                if let Some(ref mut s) = stdin {
                    s.write_all(&payload)
                        .and_then(|_| s.flush())
                        .map_err(|_| i18n::tr("Authentication helper connection closed unexpectedly.").to_string())
                } else {
                    Err(i18n::tr("Authentication helper connection closed unexpectedly.").to_string())
                }
            }
        };
        wipe_slice(&mut payload);
        res
    }

    fn shutdown(&mut self) {
        match self {
            Transport::Socket { writer } => {
                let _ = writer.shutdown(std::net::Shutdown::Both);
            }
            Transport::Process { child, stdin } => {
                *stdin = None;
                if let Ok(mut g) = child.lock() {
                    if let Some(mut c) = g.take() {
                        reap_child(&mut c);
                    }
                }
            }
        }
    }
}

/// Asynchronous Polkit helper session communicating over Unix socket or child process.
pub struct HelperSession {
    cmd_tx: Option<mpsc::Sender<WorkerMsg>>,
    ev_rx: Option<mpsc::Receiver<HelperEvent>>,
    cancelled: Arc<AtomicBool>,
    child_ref: Arc<Mutex<Option<Child>>>,
    sock_ref: Arc<Mutex<Option<UnixStream>>>,
    worker: Option<JoinHandle<()>>,
    wake_pipe_w: i32,
    /// Account the current conversation authenticates (`None` when no helper runs).
    user: Option<String>,
}

impl HelperSession {
    pub fn new(wake_pipe_w: i32) -> Self {
        Self {
            cmd_tx: None,
            ev_rx: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            child_ref: Arc::new(Mutex::new(None)),
            sock_ref: Arc::new(Mutex::new(None)),
            worker: None,
            wake_pipe_w,
            user: None,
        }
    }

    /// Account of the running conversation, if any. A reply typed for another account must
    /// never be sent into it.
    pub fn active_user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    pub fn start(&mut self, username: &str, cookie: &str, mut initial_secret: Option<SecretBuf>) {
        self.cancel();

        let (ev_tx, ev_rx) = mpsc::channel::<HelperEvent>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerMsg>();
        let line_tx = cmd_tx.clone();
        self.ev_rx = Some(ev_rx);
        self.cmd_tx = Some(cmd_tx);
        self.cancelled = Arc::new(AtomicBool::new(false));
        self.child_ref = Arc::new(Mutex::new(None));
        self.sock_ref = Arc::new(Mutex::new(None));

        let emit = |tx: &mpsc::Sender<HelperEvent>, ev: HelperEvent, wake: i32| {
            let _ = tx.send(ev);
            wake_fd(wake);
        };

        if has_bad_wire_chars(username.as_bytes()) || has_bad_wire_chars(cookie.as_bytes()) {
            if let Some(mut s) = initial_secret.take() {
                s.clear();
            }
            emit(
                &ev_tx,
                HelperEvent::Completed {
                    ok: false,
                    error: i18n::tr("Invalid authentication token or user.").into(),
                },
                self.wake_pipe_w,
            );
            return;
        }
        if let Some(ref s) = initial_secret {
            if has_bad_wire_chars(s.as_bytes()) {
                if let Some(mut sec) = initial_secret.take() {
                    sec.clear();
                }
                emit(
                    &ev_tx,
                    HelperEvent::Completed {
                        ok: false,
                        error: i18n::tr("Invalid characters in authentication response.").into(),
                    },
                    self.wake_pipe_w,
                );
                return;
            }
        }

        let user = username.trim().to_string();
        let ck = cookie.trim().to_string();
        if user.is_empty() || ck.is_empty() {
            if let Some(mut s) = initial_secret.take() {
                s.clear();
            }
            emit(
                &ev_tx,
                HelperEvent::Completed {
                    ok: false,
                    error: i18n::tr("Missing user identity or authorization token.").into(),
                },
                self.wake_pipe_w,
            );
            return;
        }

        // Fail closed: no conversation (and no password sent) without the memory hardening.
        if !secrets_allowed() {
            eprintln!("nfua-polkit-agent: {HARDENING_FAILED_LOG}");
            if let Some(mut s) = initial_secret.take() {
                s.clear();
            }
            emit(
                &ev_tx,
                HelperEvent::Completed {
                    ok: false,
                    error: local_tr::tr(local_tr::HARDENING_FAILED).into(),
                },
                self.wake_pipe_w,
            );
            return;
        }
        self.user = Some(user.clone());
        let wake = self.wake_pipe_w;
        let cancelled = Arc::clone(&self.cancelled);
        let child_ref = Arc::clone(&self.child_ref);
        let sock_ref = Arc::clone(&self.sock_ref);
        let timeout = timeout_duration();

        self.worker = Some(thread::spawn(move || {
            run_helper_worker(
                user,
                ck,
                initial_secret,
                timeout,
                ev_tx,
                cmd_rx,
                line_tx,
                cancelled,
                child_ref,
                sock_ref,
                wake,
            );
        }));
    }

    pub fn submit_response(&mut self, mut response: SecretBuf) {
        if let Some(ref tx) = self.cmd_tx {
            if tx.send(WorkerMsg::Cmd(HelperCmd::SubmitResponse(response))).is_err() {
                // Worker already exited; SecretBuf dropped & zeroized inside Err.
            }
        } else {
            response.clear();
        }
    }

    pub fn poll_events(&mut self) -> Vec<HelperEvent> {
        let mut out = Vec::new();
        if let Some(ref rx) = self.ev_rx {
            while let Ok(ev) = rx.try_recv() {
                out.push(ev);
            }
        }
        out
    }

    pub fn cancel(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(WorkerMsg::Cmd(HelperCmd::Cancel));
        }
        if let Ok(mut g) = self.sock_ref.lock() {
            if let Some(s) = g.take() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
        if let Ok(mut g) = self.child_ref.lock() {
            if let Some(mut c) = g.take() {
                reap_child(&mut c);
            }
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        self.ev_rx = None;
        self.user = None;
    }
}

impl Drop for HelperSession {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_helper_worker(
    username: String,
    cookie: String,
    mut initial_secret: Option<SecretBuf>,
    timeout: Duration,
    ev_tx: mpsc::Sender<HelperEvent>,
    cmd_rx: mpsc::Receiver<WorkerMsg>,
    line_tx: mpsc::Sender<WorkerMsg>,
    cancelled: Arc<AtomicBool>,
    child_ref: Arc<Mutex<Option<Child>>>,
    sock_ref: Arc<Mutex<Option<UnixStream>>>,
    wake: i32,
) {
    let emit = |ev: HelperEvent| {
        let _ = ev_tx.send(ev);
        wake_fd(wake);
    };

    // 1. Try systemd socket first, else helper binary.
    // Filled by the stderr drain thread of the helper binary with a user-facing hint.
    let stderr_hint = Arc::new(Mutex::new(String::new()));
    let started: Result<(Transport, Box<dyn Read + Send>), String> = (|| {
        let cancelled_msg = || i18n::tr("Authentication canceled by PolicyKit daemon").to_string();
        if let Some(sock_path) = find_helper_socket() {
            let deadline = Instant::now() + STARTUP_IO_BUDGET;
            if let Some(s) = connect_unix_deadline(&sock_path, deadline, &cancelled) {
                // Publish the stopper before the first write so a cancel can always end it.
                if let Ok(stopper) = s.try_clone() {
                    if let Ok(mut g) = sock_ref.lock() {
                        *g = Some(stopper);
                    }
                }
                if cancelled.load(Ordering::SeqCst) {
                    let _ = s.shutdown(std::net::Shutdown::Both);
                    return Err(cancelled_msg());
                }
                let payload = format!("{username}\n{cookie}\n");
                let sent =
                    write_all_deadline(s.as_raw_fd(), payload.as_bytes(), deadline, &cancelled);
                if sent.is_ok()
                    && s.set_nonblocking(false).is_ok()
                    && s.set_write_timeout(Some(STARTUP_IO_BUDGET)).is_ok()
                {
                    if let Ok(reader) = s.try_clone() {
                        return Ok((
                            Transport::Socket { writer: s },
                            Box::new(reader) as Box<dyn Read + Send>,
                        ));
                    }
                }
                let _ = s.shutdown(std::net::Shutdown::Both);
                if let Ok(mut g) = sock_ref.lock() {
                    *g = None;
                }
            }
            if cancelled.load(Ordering::SeqCst) {
                return Err(cancelled_msg());
            }
        }

        let Some(helper_bin) = find_helper_binary() else {
            return Err(i18n::tr("Polkit authentication helper binary is not installed.").into());
        };
        let mut cmd = Command::new(&helper_bin);
        cmd.arg(&username)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        harden_child_spawn(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|_| i18n::tr("Failed to launch polkit authentication helper.").to_string())?;

        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        // Hand the child over before the first write so a cancel can always kill it.
        if let Ok(mut g) = child_ref.lock() {
            *g = Some(child);
        }
        let drop_child = || {
            if let Ok(mut g) = child_ref.lock() {
                if let Some(mut c) = g.take() {
                    reap_child(&mut c);
                }
            }
        };
        let (Some(stdin), Some(stdout)) = (stdin, stdout) else {
            drop_child();
            return Err(i18n::tr("Failed to open helper stdin.").into());
        };
        if cancelled.load(Ordering::SeqCst) {
            drop_child();
            return Err(cancelled_msg());
        }
        let fd = stdin.as_raw_fd();
        let deadline = Instant::now() + STARTUP_IO_BUDGET;
        let sent = set_nonblocking(fd, true)
            && write_all_deadline(fd, format!("{cookie}\n").as_bytes(), deadline, &cancelled)
                .is_ok()
            && set_nonblocking(fd, false);
        if !sent {
            drop_child();
            return Err(if cancelled.load(Ordering::SeqCst) {
                cancelled_msg()
            } else {
                i18n::tr("Failed to write authorization cookie to helper.").into()
            });
        }

        // Drain stderr asynchronously so helper never blocks on pipe buffer.
        let stderr_err = Arc::clone(&stderr_hint);
        if let Some(mut se) = stderr {
            let err_slot = Arc::clone(&stderr_err);
            thread::spawn(move || {
                let mut buf = String::new();
                let _ = se.read_to_string(&mut buf);
                for line in buf.lines() {
                    if line.to_ascii_lowercase().contains("setuid") {
                        if let Ok(mut g) = err_slot.lock() {
                            if g.is_empty() {
                                *g = i18n::tr("Authentication helper lacks elevated permissions.").into();
                            }
                        }
                        break;
                    }
                }
            });
        }

        Ok((
            Transport::Process {
                child: Arc::clone(&child_ref),
                stdin: Some(stdin),
            },
            Box::new(stdout) as Box<dyn Read + Send>,
        ))
    })();

    let (mut transport, reader) = match started {
        Ok(pair) => pair,
        Err(msg) => {
            if let Some(mut s) = initial_secret.take() {
                s.clear();
            }
            if !cancelled.load(Ordering::Relaxed) {
                emit(HelperEvent::Completed { ok: false, error: msg });
            }
            return;
        }
    };

    // Spawn line reader thread so main worker can multiplex lines, commands, and timeout cleanly.
    let reader_handle = thread::spawn(move || {
        let mut br = BufReader::new(reader);
        let mut line = String::new();
        loop {
            line.clear();
            match br.read_line(&mut line) {
                Ok(0) => {
                    let _ = line_tx.send(WorkerMsg::Line(None));
                    break;
                }
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                    if line_tx.send(WorkerMsg::Line(Some(trimmed))).is_err() {
                        break;
                    }
                }
                Err(_) => {
                    let _ = line_tx.send(WorkerMsg::Line(None));
                    break;
                }
            }
        }
    });

    let mut waiting_user = false;
    let mut deadline = Instant::now() + timeout;
    let mut last_error = String::new();
    let mut final_res: Option<(bool, String)> = None;

    let generic_error = |last_error: &str| -> String {
        if !last_error.is_empty() {
            return last_error.to_string();
        }
        let hint = stderr_hint.lock().map(|g| g.clone()).unwrap_or_default();
        if hint.is_empty() {
            i18n::tr("Authentication failed.").to_string()
        } else {
            hint
        }
    };

    while !cancelled.load(Ordering::Relaxed) {
        // Block until the next command / helper line. While the user is typing at a PAM prompt
        // there is no deadline at all; otherwise wake exactly when the verification times out.
        let msg = if waiting_user {
            cmd_rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        } else {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                final_res = Some((false, i18n::tr("Authentication helper timed out.").into()));
                break;
            }
            cmd_rx.recv_timeout(left)
        };
        let line = match msg {
            Ok(WorkerMsg::Cmd(HelperCmd::Cancel)) => {
                cancelled.store(true, Ordering::SeqCst);
                break;
            }
            Ok(WorkerMsg::Cmd(HelperCmd::SubmitResponse(mut sec))) => {
                waiting_user = false;
                let wres = transport.write_secret_line(&sec);
                sec.clear();
                if let Err(err) = wres {
                    final_res = Some((false, err));
                    break;
                }
                deadline = Instant::now() + timeout;
                continue;
            }
            Ok(WorkerMsg::Line(l)) => Ok(l),
            Err(e) => Err(e),
        };
        match line {
            Ok(Some(line)) => {
                if line.is_empty() {
                    continue;
                }
                if line == "SUCCESS" {
                    final_res = Some((true, String::new()));
                    break;
                }
                if line == "FAILURE" {
                    let hint = stderr_hint.lock().map(|g| g.clone()).unwrap_or_default();
                    let err = if !last_error.is_empty() {
                        last_error.clone()
                    } else if !hint.is_empty() {
                        hint
                    } else {
                        i18n::tr("Incorrect password. Please try again.").to_string()
                    };
                    final_res = Some((false, err));
                    break;
                }
                if let Some(rest) = line.strip_prefix("PAM_PROMPT_ECHO_OFF") {
                    let prompt = rest.trim();
                    let prompt = if prompt.is_empty() {
                        i18n::tr("Password:").to_string()
                    } else {
                        i18n::tr_dyn(prompt).into_owned()
                    };
                    if let Some(mut sec) = initial_secret.take() {
                        let wres = transport.write_secret_line(&sec);
                        sec.clear();
                        if let Err(err) = wres {
                            final_res = Some((false, err));
                            break;
                        }
                        deadline = Instant::now() + timeout;
                    } else {
                        waiting_user = true;
                        emit(HelperEvent::PromptRequested {
                            echo_on: false,
                            prompt,
                        });
                    }
                    continue;
                }
                if let Some(rest) = line.strip_prefix("PAM_PROMPT_ECHO_ON") {
                    let prompt = rest.trim();
                    let prompt = if prompt.is_empty() {
                        i18n::tr("Input:").to_string()
                    } else {
                        i18n::tr_dyn(prompt).into_owned()
                    };
                    waiting_user = true;
                    emit(HelperEvent::PromptRequested {
                        echo_on: true,
                        prompt,
                    });
                    continue;
                }
                if let Some(rest) = line.strip_prefix("PAM_ERROR_MSG") {
                    let msg = rest.trim();
                    if !msg.is_empty() {
                        last_error = msg.to_string();
                        emit(HelperEvent::ErrorMessage(msg.to_string()));
                    }
                    continue;
                }
                if let Some(rest) = line.strip_prefix("PAM_TEXT_INFO") {
                    let msg = rest.trim();
                    if !msg.is_empty() {
                        emit(HelperEvent::InfoMessage(msg.to_string()));
                    }
                    continue;
                }
            }
            Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                final_res = Some((false, generic_error(&last_error)));
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }

    if let Some(mut s) = initial_secret.take() {
        s.clear();
    }
    transport.shutdown();
    if let Ok(mut g) = sock_ref.lock() {
        if let Some(s) = g.take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
    let _ = reader_handle.join();

    if !cancelled.load(Ordering::Relaxed) {
        let (ok, error) =
            final_res.unwrap_or_else(|| (false, i18n::tr("Authentication failed.").into()));
        emit(HelperEvent::Completed { ok, error });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_dir(tag: &str) -> PathBuf {
        let d = env::temp_dir().join(format!("nfua-polkit-helper-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn test_helper_child_starts_with_clean_signals_and_no_stray_fds() {
        // A disposition the agent might carry (ignored SIGUSR1) and a stray descriptor without
        // close-on-exec on fd 200.
        // SAFETY: Test-local signal disposition and descriptor juggling on owned fds.
        let old = unsafe { libc::signal(libc::SIGUSR1, libc::SIG_IGN) };
        // SAFETY: Duplicating our own stdout onto a free high descriptor.
        let stray = unsafe { libc::dup2(1, 200) };
        assert_eq!(stray, 200);
        let probe = "grep -E '^Sig(Blk|Ign):' /proc/self/status; \
                     if [ -e /proc/self/fd/200 ]; then echo FD200; else echo NOFD; fi";

        let plain = Command::new("/bin/sh")
            .args(["-c", probe])
            .output()
            .unwrap();
        let plain = String::from_utf8_lossy(&plain.stdout).into_owned();

        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", probe]).stdout(Stdio::piped());
        harden_child_spawn(&mut cmd);
        let out = cmd.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        // SAFETY: Restoring what this test changed.
        unsafe {
            libc::close(200);
            libc::signal(libc::SIGUSR1, old);
        }
        assert!(
            plain.contains("FD200"),
            "the probe must see an inherited fd: {plain}"
        );
        assert!(text.contains("NOFD"), "{text}");
        let mask = |name: &str| -> u64 {
            let line = text.lines().find(|l| l.starts_with(name)).unwrap();
            u64::from_str_radix(line.split_whitespace().nth(1).unwrap(), 16).unwrap()
        };
        assert_eq!(mask("SigBlk:"), 0, "{text}");
        assert_eq!(mask("SigIgn:"), 0, "{text}");
    }

    #[test]
    fn test_socket_connect_is_deadline_bound_and_cancellable() {
        let dir = fresh_dir("connect");
        let path = dir.join("helper.sock");
        let never = AtomicBool::new(false);
        // Nothing listens: fails at once.
        let t0 = Instant::now();
        assert!(connect_unix_deadline(&path, t0 + Duration::from_secs(5), &never).is_none());
        assert!(t0.elapsed() < Duration::from_secs(1));

        // A listener that never accepts and has its backlog full.
        // SAFETY: Plain socket call; the fd is closed at the end of the test.
        let lfd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(lfd >= 0);
        // SAFETY: `sockaddr_un` is plain old data.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (d, &b) in addr.sun_path.iter_mut().zip(path.as_os_str().as_bytes()) {
            *d = b as libc::c_char;
        }
        let len = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        // SAFETY: Valid address struct for bind; listen on our own socket.
        unsafe {
            assert_eq!(
                libc::bind(lfd, (&addr as *const libc::sockaddr_un).cast(), len),
                0
            );
            assert_eq!(libc::listen(lfd, 0), 0);
        }
        let mut fillers = Vec::new();
        for _ in 0..8 {
            if let Some(s) =
                connect_unix_deadline(&path, Instant::now() + Duration::from_millis(30), &never)
            {
                fillers.push(s);
            }
        }
        assert!(!fillers.is_empty());
        let t0 = Instant::now();
        assert!(connect_unix_deadline(&path, t0 + Duration::from_millis(300), &never).is_none());
        let took = t0.elapsed();
        assert!(
            took >= Duration::from_millis(250) && took < Duration::from_secs(2),
            "{took:?}"
        );

        let cancelled = AtomicBool::new(true);
        let t0 = Instant::now();
        assert!(connect_unix_deadline(&path, t0 + Duration::from_secs(5), &cancelled).is_none());
        assert!(t0.elapsed() < Duration::from_millis(200));

        drop(fillers);
        // SAFETY: Closing the listener this test opened.
        unsafe {
            libc::close(lfd);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_first_write_is_deadline_bound_and_cancellable() {
        let mut fds = [-1i32; 2];
        // SAFETY: Fresh pipe for this test.
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) },
            0
        );
        let never = AtomicBool::new(false);
        // Fill the pipe: nobody reads it.
        let chunk = [0u8; 4096];
        while write_all_deadline(fds[1], &chunk, Instant::now(), &never).is_ok() {}
        let t0 = Instant::now();
        let left = write_all_deadline(fds[1], b"cookie\n", t0 + Duration::from_millis(200), &never);
        assert!(left.is_err());
        let took = t0.elapsed();
        assert!(
            took >= Duration::from_millis(150) && took < Duration::from_secs(2),
            "{took:?}"
        );
        let cancelled = AtomicBool::new(true);
        let t0 = Instant::now();
        assert!(write_all_deadline(fds[1], b"x", t0 + Duration::from_secs(5), &cancelled).is_err());
        assert!(t0.elapsed() < Duration::from_millis(100));
        // A pipe with room takes the line.
        let mut f2 = [-1i32; 2];
        // SAFETY: Second fresh pipe.
        assert_eq!(
            unsafe { libc::pipe2(f2.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) },
            0
        );
        let deadline = Instant::now() + Duration::from_secs(1);
        assert!(write_all_deadline(f2[1], b"cookie\n", deadline, &never).is_ok());
        // SAFETY: Closing this test's pipes.
        unsafe {
            for fd in fds.into_iter().chain(f2) {
                libc::close(fd);
            }
        }
    }

    #[test]
    fn test_refused_start_runs_no_helper_and_keeps_no_account() {
        let (_lk, _restore) = crate::test_locale_guard("uk");
        let mut s = HelperSession::new(-1);
        s.start("bad\nuser", "cookie", None);
        assert_eq!(s.active_user(), None);
        let ev = s.poll_events();
        assert!(matches!(
            &ev[..],
            [HelperEvent::Completed { ok: false, .. }]
        ));
        // The fallback failure text is translated (no English left in a Ukrainian dialog).
        assert_ne!(i18n::tr("Authentication failed."), "Authentication failed.");
    }
}
