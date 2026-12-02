//! Polkit helper backend: `/run/polkit/agent-helper.socket` + `/usr/lib/polkit-1/polkit-agent-helper-1`.
//!
//! Zero custom setuid code, zero secret logging, strict wire-character validation,
//! volatile secret wiping, explicit timeout, and guaranteed child process reaping.

use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::secret::{harden_memory, has_bad_wire_chars, is_test_mode, wipe_slice, SecretBuf};

pub const DEFAULT_HELPER_PATHS: &[&str] = &[
    "/usr/lib/polkit-1/polkit-agent-helper-1",
    "/usr/libexec/polkit-agent-helper-1",
    "/usr/lib/policykit-1/polkit-agent-helper-1",
];
pub const DEFAULT_HELPER_SOCKET: &str = "/run/polkit/agent-helper.socket";
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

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
            return Err("Invalid characters in authentication response.".into());
        }
        let mut payload = Vec::with_capacity(secret.len_bytes() + 1);
        payload.extend_from_slice(secret.as_bytes());
        payload.push(b'\n');
        let res = match self {
            Transport::Socket { writer } => writer
                .write_all(&payload)
                .and_then(|_| writer.flush())
                .map_err(|_| "Authentication helper connection closed unexpectedly.".to_string()),
            Transport::Process { stdin, .. } => {
                if let Some(ref mut s) = stdin {
                    s.write_all(&payload)
                        .and_then(|_| s.flush())
                        .map_err(|_| "Authentication helper connection closed unexpectedly.".to_string())
                } else {
                    Err("Authentication helper connection closed unexpectedly.".to_string())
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
    cmd_tx: Option<mpsc::Sender<HelperCmd>>,
    ev_rx: Option<mpsc::Receiver<HelperEvent>>,
    cancelled: Arc<AtomicBool>,
    child_ref: Arc<Mutex<Option<Child>>>,
    sock_ref: Arc<Mutex<Option<UnixStream>>>,
    worker: Option<JoinHandle<()>>,
    wake_pipe_w: i32,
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
        }
    }

    pub fn start(&mut self, username: &str, cookie: &str, mut initial_secret: Option<SecretBuf>) {
        let _ = harden_memory(false);
        self.cancel();

        let (ev_tx, ev_rx) = mpsc::channel::<HelperEvent>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<HelperCmd>();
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
                    error: "Invalid authentication token or user.".into(),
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
                        error: "Invalid characters in authentication response.".into(),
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
                    error: "Missing user identity or authorization token.".into(),
                },
                self.wake_pipe_w,
            );
            return;
        }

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
                cancelled,
                child_ref,
                sock_ref,
                wake,
            );
        }));
    }

    pub fn submit_response(&mut self, mut response: SecretBuf) {
        if let Some(ref tx) = self.cmd_tx {
            if tx.send(HelperCmd::SubmitResponse(response)).is_err() {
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
            let _ = tx.send(HelperCmd::Cancel);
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
    cmd_rx: mpsc::Receiver<HelperCmd>,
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
    let started: Result<(Transport, Box<dyn Read + Send>), String> = (|| {
        if let Some(sock_path) = find_helper_socket() {
            if let Ok(mut s) = UnixStream::connect(&sock_path) {
                let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
                let payload = format!("{username}\n{cookie}\n");
                if s.write_all(payload.as_bytes()).is_ok() && s.flush().is_ok() {
                    if let Ok(reader) = s.try_clone() {
                        if let Ok(stopper) = s.try_clone() {
                            if let Ok(mut g) = sock_ref.lock() {
                                *g = Some(stopper);
                            }
                        }
                        return Ok((
                            Transport::Socket { writer: s },
                            Box::new(reader) as Box<dyn Read + Send>,
                        ));
                    }
                }
            }
        }

        let Some(helper_bin) = find_helper_binary() else {
            return Err("Polkit authentication helper binary is not installed.".into());
        };
        let mut child = Command::new(&helper_bin)
            .arg(&username)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| "Failed to launch polkit authentication helper.".to_string())?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to open helper stdin.".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to open helper stdout.".to_string())?;
        let stderr = child.stderr.take();

        if stdin.write_all(format!("{cookie}\n").as_bytes()).is_err() || stdin.flush().is_err() {
            reap_child(&mut child);
            return Err("Failed to write authorization cookie to helper.".into());
        }

        // Drain stderr asynchronously so helper never blocks on pipe buffer.
        let stderr_err = Arc::new(Mutex::new(String::new()));
        if let Some(mut se) = stderr {
            let err_slot = Arc::clone(&stderr_err);
            thread::spawn(move || {
                let mut buf = String::new();
                let _ = se.read_to_string(&mut buf);
                for line in buf.lines() {
                    if line.to_ascii_lowercase().contains("setuid") {
                        if let Ok(mut g) = err_slot.lock() {
                            if g.is_empty() {
                                *g = "Authentication helper lacks elevated permissions.".into();
                            }
                        }
                        break;
                    }
                }
            });
        }

        if let Ok(mut g) = child_ref.lock() {
            *g = Some(child);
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
    let (line_tx, line_rx) = mpsc::channel::<Option<String>>();
    let reader_handle = thread::spawn(move || {
        let mut br = BufReader::new(reader);
        let mut line = String::new();
        loop {
            line.clear();
            match br.read_line(&mut line) {
                Ok(0) => {
                    let _ = line_tx.send(None);
                    break;
                }
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
                    if line_tx.send(Some(trimmed)).is_err() {
                        break;
                    }
                }
                Err(_) => {
                    let _ = line_tx.send(None);
                    break;
                }
            }
        }
    });

    let mut waiting_user = false;
    let mut deadline = Instant::now() + timeout;
    let mut last_error = String::new();
    let mut final_res: Option<(bool, String)> = None;

    while !cancelled.load(Ordering::Relaxed) {
        // Check pending commands from UI
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                HelperCmd::Cancel => {
                    cancelled.store(true, Ordering::SeqCst);
                    break;
                }
                HelperCmd::SubmitResponse(mut sec) => {
                    waiting_user = false;
                    let wres = transport.write_secret_line(&sec);
                    sec.clear();
                    if let Err(err) = wres {
                        final_res = Some((false, err));
                        break;
                    }
                    deadline = Instant::now() + timeout;
                }
            }
        }
        if cancelled.load(Ordering::Relaxed) || final_res.is_some() {
            break;
        }

        // Check timeout when helper is actively verifying (not waiting for user input)
        if !waiting_user && Instant::now() >= deadline {
            final_res = Some((false, "Authentication helper timed out.".into()));
            break;
        }

        match line_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(Some(line)) => {
                if line.is_empty() {
                    continue;
                }
                if line == "SUCCESS" {
                    final_res = Some((true, String::new()));
                    break;
                }
                if line == "FAILURE" {
                    let err = if last_error.is_empty() {
                        "Incorrect password. Please try again.".to_string()
                    } else {
                        last_error.clone()
                    };
                    final_res = Some((false, err));
                    break;
                }
                if let Some(rest) = line.strip_prefix("PAM_PROMPT_ECHO_OFF") {
                    let prompt = rest.trim();
                    let prompt = if prompt.is_empty() { "Password:" } else { prompt };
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
                            prompt: prompt.to_string(),
                        });
                    }
                    continue;
                }
                if let Some(rest) = line.strip_prefix("PAM_PROMPT_ECHO_ON") {
                    let prompt = rest.trim();
                    let prompt = if prompt.is_empty() { "Input:" } else { prompt };
                    waiting_user = true;
                    emit(HelperEvent::PromptRequested {
                        echo_on: true,
                        prompt: prompt.to_string(),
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
            Ok(None) => {
                let err = if last_error.is_empty() {
                    "Authentication failed.".to_string()
                } else {
                    last_error.clone()
                };
                final_res = Some((false, err));
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let err = if last_error.is_empty() {
                    "Authentication failed.".to_string()
                } else {
                    last_error.clone()
                };
                final_res = Some((false, err));
                break;
            }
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
        let (ok, error) = final_res.unwrap_or((false, "Authentication failed.".into()));
        emit(HelperEvent::Completed { ok, error });
    }
}
