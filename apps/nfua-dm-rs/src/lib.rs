//! `nfua-dm`: native X11 display manager for NFUA OS.
//!
//! Zero GTK / GLib / liblightdm dependencies: Rust + `libc` + `dlopen("libpam.so.0")`.
//!
//! Process model (LightDM/GDM-style privilege separation):
//! - the long-lived root daemon owns Xorg and the greeter IPC socket, never a PAM handle;
//! - every PAM transaction (login, autologin, the greeter's own logind session) runs in a
//!   short-lived `nfua-dm --session-worker` child that becomes the logind session leader;
//! - power actions run in a short-lived `nfua-dm --power-*` child (no D-Bus threads in the
//!   daemon);
//! - all waits block in `poll(2)` on a signalfd, pidfds and sockets: zero idle wakeups.

pub mod accounting;
pub mod config;
pub mod diskspace;
pub mod ipc_server;
pub mod pam;
pub mod power;
pub mod protocol;
pub mod session;
pub mod splash;
pub mod supervise;
pub mod users;
pub mod worker;
pub mod xauth;
pub mod xserver;

use std::env;
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::config::DmConfig;
use crate::ipc_server::{serve_greeter_ipc, serve_greeter_ipc_with, GreeterContext, GreeterExtras, GreeterOutcome};
use crate::pam::MockAuthenticator;
use crate::power::{HelperPower, MockPower, PowerBackend};
use crate::session::{cloexec_all_from_3, SessionEnd, SessionReport, SpawnIdentity, SpawnOpts};
use crate::splash::{start_after_splash, Plymouth, SplashHandoff};
use crate::supervise::{Signals, Supervised};
use crate::users::{
    discover_xsessions, enumerate_users, lookup_passwd_user, resolve_supplementary_groups,
    PasswdUser, XSession,
};
use crate::worker::{BeginAuth, SessionKind, SessionSpec, ToWorker, WorkerAuthenticator, WorkerHandle, WorkerLaunch};
use crate::xauth::MagicCookie;
use crate::xserver::{resolve_xserver_command, XEnv, XServer};

const RUN_DIR: &str = "/run/nfua-dm";
const ALLOWED_GREETER_USERS: &[&str] = &["_nfua-dm", "nfua-dm", "lightdm"];
/// Consecutive failed phases (X server start, greeter, session start or an early abnormal
/// desktop exit) before the daemon gives up with [`EXIT_GIVE_UP`].
const MAX_CONSECUTIVE_FAILURES: u32 = 6;
/// A greeter or desktop that stayed up this long counts as healthy and resets the count.
const HEALTHY_PHASE: Duration = Duration::from_secs(30);
/// Exit status meaning "do not restart me": the unit lists it in `RestartPreventExitStatus=`,
/// so systemd marks the service failed at once and `OnFailure=` brings up the text login.
pub const EXIT_GIVE_UP: u8 = 78;
/// Upper bound on any first-boot autologin / greeter PAM transaction.
const NONINTERACTIVE_AUTH_TIMEOUT: Duration = Duration::from_secs(60);
/// Upper bound on display setup/stopped hook scripts.
const HOOK_TIMEOUT: Duration = Duration::from_secs(30);
/// Lowest display number the sandbox harness may use (`:0`..`:99` belong to real sessions).
const SANDBOX_MIN_DISPLAY: u32 = 100;

static STOP: AtomicBool = AtomicBool::new(false);

/// Consecutive-failure accounting for the display loop. Only a healthy phase (a greeter or
/// desktop that stayed up, or a clean logout) resets it; starting an X server or
/// authenticating does not.
#[derive(Debug)]
struct FailureTracker {
    count: u32,
    backoff_secs: u64,
}

impl FailureTracker {
    fn new() -> Self {
        Self {
            count: 0,
            backoff_secs: 1,
        }
    }

    /// Record a failure. `true` = give up.
    fn failed(&mut self) -> bool {
        self.count += 1;
        self.count >= MAX_CONSECUTIVE_FAILURES
    }

    fn healthy(&mut self) {
        self.count = 0;
        self.backoff_secs = 1;
    }

    /// Next retry delay: 1, 2, 4, 5, 5 … seconds.
    fn next_backoff(&mut self) -> Duration {
        let d = Duration::from_secs(self.backoff_secs);
        self.backoff_secs = (self.backoff_secs * 2).min(5);
        d
    }
}

/// How a finished user session counts for [`FailureTracker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PhaseVerdict {
    Healthy,
    Failed,
    Neutral,
}

fn session_verdict(r: &SessionReport) -> PhaseVerdict {
    match r.end {
        SessionEnd::Stopped => PhaseVerdict::Neutral,
        _ if r.ran_for.is_some_and(|d| d >= HEALTHY_PHASE) => PhaseVerdict::Healthy,
        // A clean logout is healthy however quick it was.
        SessionEnd::Exited { code: 0, signal: 0 } if r.ran_for.is_some() => PhaseVerdict::Healthy,
        // Early crash / non-zero exit, X died under a young session, worker lost, never started.
        _ => PhaseVerdict::Failed,
    }
}

pub(crate) fn log_msg(msg: &str) {
    eprintln!("nfua-dm: {msg}");
}

/// Split a command line into words with POSIX-shell-like quoting: whitespace separates words,
/// `'…'` is literal, `"…"` allows `\"` / `\\` escapes, and a bare `\` escapes the next char.
/// No expansion of any kind is performed.
pub fn shell_words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    cur.push(q);
                }
            }
            '"' => {
                in_word = true;
                while let Some(q) = chars.next() {
                    match q {
                        '"' => break,
                        '\\' => match chars.next() {
                            Some(e @ ('"' | '\\' | '$' | '`')) => cur.push(e),
                            Some(e) => {
                                cur.push('\\');
                                cur.push(e);
                            }
                            None => cur.push('\\'),
                        },
                        _ => cur.push(q),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(e) = chars.next() {
                    cur.push(e);
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

/// Close-on-exec stream socketpair for one greeter connection: `(daemon end, greeter end)`.
fn greeter_socketpair() -> Result<(OwnedFd, OwnedFd), String> {
    let mut sv = [-1 as libc::c_int; 2];
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
            sv.as_mut_ptr(),
        )
    } != 0
    {
        return Err(format!("socketpair failed: {}", std::io::Error::last_os_error()));
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(sv[0]), OwnedFd::from_raw_fd(sv[1])) })
}

fn is_valid_greeter_account(u: &PasswdUser) -> bool {
    u.uid != 0
        && u.gid != 0
        && u.name != "nobody"
        && u.name != "root"
        && ALLOWED_GREETER_USERS.contains(&u.name.as_str())
}

fn greeter_home_dir(u: &PasswdUser) -> &str {
    if u.home.trim().is_empty() {
        "/nonexistent"
    } else {
        u.home.as_str()
    }
}

/// Resolve a dedicated unprivileged user account for running `nfua-greeter`.
///
/// Fails closed (`Err`) unless a dedicated non-root, non-`nobody` greeter account
/// (`_nfua-dm`, `nfua-dm`, or `lightdm`) with `uid != 0 && gid != 0` exists in `/etc/passwd`.
pub fn resolve_greeter_user(root: &Path, preferred: &str) -> Result<PasswdUser, String> {
    let pref = preferred.trim();
    if !pref.is_empty() && !ALLOWED_GREETER_USERS.contains(&pref) {
        return Err(format!(
            "refusing disallowed greeter user {pref:?} (must be one of _nfua-dm, nfua-dm, lightdm)"
        ));
    }

    let mut candidates: Vec<&str> = Vec::with_capacity(ALLOWED_GREETER_USERS.len() + 1);
    if !pref.is_empty() {
        candidates.push(pref);
    }
    for &cand in ALLOWED_GREETER_USERS {
        if !candidates.contains(&cand) {
            candidates.push(cand);
        }
    }

    for cand in candidates {
        if let Some(u) = lookup_passwd_user(root, cand) {
            if is_valid_greeter_account(&u) {
                return Ok(u);
            }
        }
    }

    Err(
        "no valid dedicated unprivileged greeter account found (_nfua-dm, nfua-dm, or lightdm with uid!=0, gid!=0)"
            .to_string(),
    )
}

/// Resolve the `XSession` matching `key`; otherwise the configured default session, then
/// `nfua-rust`, then the first available session.
fn find_session<'a>(sessions: &'a [XSession], key: &str, default_key: &str) -> Option<&'a XSession> {
    [key, default_key, "nfua-rust"]
        .iter()
        .filter(|k| !k.is_empty())
        .find_map(|k| sessions.iter().find(|s| s.key == *k))
        .or_else(|| sessions.first())
}

/// Run an optional root hook script (`display-setup-script` / `display-stopped-script`)
/// with a cleared environment, restored `SIGPIPE`, `close_range` FD sweep and a hard timeout.
fn run_hook_script(script: &str, display: &str, xauth_path: &Path) {
    let parts = shell_words(script);
    let Some((prog, args)) = parts.split_first() else {
        return;
    };
    if !Path::new(prog).is_file() {
        log_msg(&format!("hook script {prog:?} not found; skipping"));
        return;
    }
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .env_clear()
        .env("PATH", session::DEFAULT_USER_PATH)
        .env("DISPLAY", display)
        .env("XAUTHORITY", xauth_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    // SAFETY: `pre_exec` only calls async-signal-safe `setsid`, `signal` and `close_range`.
    unsafe {
        cmd.pre_exec(|| {
            crate::supervise::reset_child_signal_mask();
            libc::setsid();
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            cloexec_all_from_3();
            Ok(())
        });
    }
    match Supervised::spawn(&mut cmd) {
        Ok(mut p) => {
            if p.wait_timeout(HOOK_TIMEOUT).is_none() {
                log_msg(&format!("hook script {prog:?} exceeded {HOOK_TIMEOUT:?}; killed"));
                p.terminate(Duration::from_secs(1), true);
            }
        }
        Err(e) => log_msg(&format!("hook script {prog:?} failed to start: {e}")),
    }
}

fn resolve_greeter_binary(cfg: &DmConfig) -> PathBuf {
    if !cfg.greeter_command.is_empty() && Path::new(&cfg.greeter_command).is_file() {
        return PathBuf::from(&cfg.greeter_command);
    }
    for cand in [
        "/usr/bin/nfua-greeter",
        "/usr/local/bin/nfua-greeter",
        "/usr/lib/nfua/nfua-greeter/nfua-greeter-rs",
        "/usr/local/share/nfua-greeter/nfua-greeter-rs",
    ] {
        if Path::new(cand).is_file() {
            return PathBuf::from(cand);
        }
    }
    PathBuf::from(&cfg.greeter_command)
}

/// True if a PAM service definition named `svc` exists under `root`.
fn pam_service_exists(root: &Path, svc: &str) -> bool {
    !svc.is_empty()
        && !svc.contains('/')
        && (root.join("etc/pam.d").join(svc).is_file() || root.join("usr/lib/pam.d").join(svc).is_file())
}

/// A running greeter: either inside its own logind `class=greeter` PAM session (worker) or,
/// when no greeter PAM service exists, spawned directly.
enum GreeterProc {
    Direct(Supervised),
    Worker(WorkerHandle),
}

impl GreeterProc {
    /// pidfd that becomes readable when the greeter (or its worker) is gone.
    fn exit_fd(&self) -> std::os::unix::io::RawFd {
        match self {
            GreeterProc::Direct(p) => p.pidfd(),
            GreeterProc::Worker(w) => w.pidfd(),
        }
    }

    /// Pid of the greeter process itself (inside its worker's session when there is one).
    fn greeter_pid(&self) -> libc::pid_t {
        match self {
            GreeterProc::Direct(p) => p.pid(),
            GreeterProc::Worker(w) => w.session_pid().unwrap_or_else(|| w.pid()),
        }
    }

    /// Terminate the greeter's whole `setsid()` process group (no grandchild survives) and
    /// close its PAM session.
    fn stop(self) {
        match self {
            GreeterProc::Direct(mut p) => {
                p.terminate(Duration::from_secs(3), true);
            }
            GreeterProc::Worker(mut w) => {
                w.shutdown(Duration::from_secs(6));
            }
        }
    }
}

/// File under the runtime dir that says "the login screen is up": `pid=<greeter pid>`. The boot
/// guard (`nfua-snapshot boot-good`, `nfua-helperd --kernel-boot-ok`) counts a start that
/// reached a live greeter as good, with or without a logind greeter session.
pub const GREETER_READY_FILE: &str = "greeter-ready";

/// Record that the greeter `pid` connected (atomic replace, readable by the root boot guard).
pub fn write_greeter_ready(run_dir: &Path, pid: libc::pid_t) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = run_dir.join(format!(".{GREETER_READY_FILE}.tmp"));
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&tmp)?;
    f.write_all(format!("pid={pid}\n").as_bytes())?;
    drop(f);
    fs::rename(&tmp, run_dir.join(GREETER_READY_FILE))
}

/// The greeter is gone (a session starts, or it is being replaced).
pub fn clear_greeter_ready(run_dir: &Path) {
    let _ = fs::remove_file(run_dir.join(GREETER_READY_FILE));
}

/// Per-boot daemon environment.
struct Daemon<'a> {
    root: &'a Path,
    run_dir: PathBuf,
    xenv: XEnv,
    launch: WorkerLaunch,
    signals: &'a Signals,
    /// Real root daemon (privilege drop, PAM, logind power). False in the sandbox harness.
    privileged: bool,
}

impl Daemon<'_> {
    /// Spawn `nfua-greeter` over an inherited stream socketpair (`NFUA_DM_FD`) as the validated
    /// dedicated greeter account, inside a `class=greeter` logind session when a greeter PAM
    /// service exists. Returns the process, the daemon's socket end and the greeter cookie file.
    fn spawn_greeter(
        &self,
        cfg: &DmConfig,
        greeter_user: &PasswdUser,
        xorg: &XServer,
    ) -> Result<(GreeterProc, OwnedFd, PathBuf), String> {
        if !is_valid_greeter_account(greeter_user) {
            return Err(format!(
                "refusing to spawn greeter as invalid account {:?} (uid={}, gid={})",
                greeter_user.name, greeter_user.uid, greeter_user.gid
            ));
        }
        let (parent, child) = greeter_socketpair()?;
        let child_fd = child.as_raw_fd();

        let rand_hex = xauth::random_hex(8).map_err(|e| format!("greeter auth random suffix: {e}"))?;
        let greeter_auth = self
            .run_dir
            .join(format!("greeter-auth-{}-{rand_hex}", xorg.display_num));
        let owner = self.privileged.then_some((greeter_user.uid, greeter_user.gid));
        xauth::write_xauthority_atomic(
            &greeter_auth,
            &xauth::cookie_entries(xorg.display_num, &xorg.cookie),
            owner,
        )
        .map_err(|e| format!("write greeter Xauthority: {e}"))?;

        let greeter_bin = resolve_greeter_binary(cfg);
        let mut env: Vec<(String, String)> = vec![
            ("DISPLAY".into(), xorg.display_name.clone()),
            ("XAUTHORITY".into(), greeter_auth.to_string_lossy().into_owned()),
            ("NFUA_DM_FD".into(), child_fd.to_string()),
            ("XDG_SESSION_CLASS".into(), "greeter".into()),
            ("XDG_SESSION_TYPE".into(), "x11".into()),
            ("XDG_SEAT".into(), "seat0".into()),
            ("PATH".into(), session::DEFAULT_USER_PATH.into()),
            ("USER".into(), greeter_user.name.clone()),
            ("LOGNAME".into(), greeter_user.name.clone()),
            ("HOME".into(), greeter_home_dir(greeter_user).into()),
        ];
        if xorg.vt > 0 {
            env.push(("XDG_VTNR".into(), xorg.vt.to_string()));
        }

        let greeter_pam = if self.privileged && pam_service_exists(self.root, &cfg.pam_greeter_service) {
            Some(cfg.pam_greeter_service.clone())
        } else {
            None
        };

        let spawned = match greeter_pam {
            Some(svc) => match self.spawn_greeter_in_pam_session(
                &svc,
                greeter_user,
                xorg,
                &greeter_bin,
                env.clone(),
                &greeter_auth,
                child_fd,
            ) {
                Ok(p) => Ok((p, parent)),
                Err(e) => {
                    // A broken greeter PAM stack must never cost the user their login screen.
                    log_msg(&format!("{e}; starting the greeter without a logind session"));
                    // A greeter from the failed attempt may already have written to the old
                    // socket: the fallback greeter gets a fresh, empty connection.
                    drop(parent);
                    drop(child);
                    greeter_socketpair().and_then(|(parent2, child2)| {
                        let fd2 = child2.as_raw_fd();
                        let env2: Vec<(String, String)> = env
                            .iter()
                            .map(|(k, v)| {
                                let v = if k == "NFUA_DM_FD" { fd2.to_string() } else { v.clone() };
                                (k.clone(), v)
                            })
                            .collect();
                        self.spawn_greeter_direct(greeter_user, &greeter_bin, &env2, fd2)
                            .map(|p| (p, parent2))
                    })
                }
            },
            None => {
                if self.privileged {
                    log_msg(&format!(
                        "greeter PAM service {:?} not installed; greeter runs without a logind session",
                        cfg.pam_greeter_service
                    ));
                }
                let r = self.spawn_greeter_direct(greeter_user, &greeter_bin, &env, child_fd);
                drop(child);
                r.map(|p| (p, parent))
            }
        };
        match spawned {
            Ok((proc, parent)) => Ok((proc, parent, greeter_auth)),
            Err(e) => {
                let _ = fs::remove_file(&greeter_auth);
                Err(e)
            }
        }
    }

    fn greeter_identity(&self, greeter_user: &PasswdUser) -> Result<Option<SpawnIdentity>, String> {
        if !self.privileged {
            return Ok(None);
        }
        let groups = resolve_supplementary_groups(&greeter_user.name, greeter_user.gid)?;
        Ok(Some(SpawnIdentity {
            uid: greeter_user.uid,
            gid: greeter_user.gid,
            groups: Some(groups),
        }))
    }

    fn spawn_greeter_direct(
        &self,
        greeter_user: &PasswdUser,
        greeter_bin: &Path,
        env: &[(String, String)],
        child_fd: std::os::unix::io::RawFd,
    ) -> Result<GreeterProc, String> {
        let ident = self.greeter_identity(greeter_user)?;
        let env_map = env.iter().cloned().collect();
        session::spawn_session_process(
            &greeter_bin.to_string_lossy(),
            &[],
            &env_map,
            &SpawnOpts {
                ident: ident.as_ref(),
                home: Some(greeter_home_dir(greeter_user)),
                keep_fd: Some(child_fd),
                die_with_parent: true,
                refuse_root: true,
                stderr_to_log: true,
            },
        )
        .map(GreeterProc::Direct)
        .map_err(|e| format!("spawn greeter {}: {e}", greeter_bin.display()))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_greeter_in_pam_session(
        &self,
        svc: &str,
        greeter_user: &PasswdUser,
        xorg: &XServer,
        greeter_bin: &Path,
        env: Vec<(String, String)>,
        greeter_auth: &Path,
        child_fd: std::os::unix::io::RawFd,
    ) -> Result<GreeterProc, String> {
        let begin = BeginAuth {
            service: svc.to_string(),
            user: Some(greeter_user.name.clone()),
            interactive: false,
            tty: xorg.display_name.clone(),
            xdisplay: xorg.display_name.clone(),
        };
        let mut w = worker::authenticate_blocking(
            &self.launch,
            &begin,
            Some(child_fd),
            Some(self.signals),
            NONINTERACTIVE_AUTH_TIMEOUT,
        )
        .map_err(|e| format!("greeter PAM session ({svc}): {e}"))?;
        let spec = SessionSpec {
            kind: SessionKind::Greeter,
            user: greeter_user.clone(),
            program: greeter_bin.to_string_lossy().into_owned(),
            args: Vec::new(),
            pam_env: session::session_pam_env(None, &xorg.display_name, xorg.vt, greeter_auth, "greeter"),
            env,
            xdisplay: xorg.display_name.clone(),
            display_num: xorg.display_num,
            merge_xauthority: None,
            keep_fd: Some(child_fd),
            // logind registration plus the system locale `pam_env` reads (greeter language).
            pam_env_allow: Some(
                ["XDG_RUNTIME_DIR", "XDG_SESSION_ID", "LANG", "LANGUAGE", "LC_*"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
            ),
        };
        if let Err(e) = w.send(&ToWorker::OpenSession(Box::new(spec))) {
            w.abort();
            return Err(format!("greeter worker unreachable: {e}"));
        }
        // Wait for the greeter to be running (or the open to fail) before serving IPC.
        loop {
            match w.recv_timeout(NONINTERACTIVE_AUTH_TIMEOUT, Some(self.signals)) {
                Ok(Some(worker::FromWorker::SessionStarted { .. })) => return Ok(GreeterProc::Worker(w)),
                Ok(Some(worker::FromWorker::Fatal { message })) => {
                    w.shutdown(Duration::from_secs(3));
                    return Err(message);
                }
                Ok(Some(worker::FromWorker::SessionEnded { code, signal })) => {
                    w.shutdown(Duration::from_secs(1));
                    return Err(format!("greeter exited immediately (code {code}, signal {signal})"));
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    w.shutdown(Duration::from_secs(1));
                    return Err("greeter session did not start in time".into());
                }
                Err(e) => {
                    w.shutdown(Duration::from_secs(3));
                    return Err(format!("greeter worker: {e}"));
                }
            }
        }
    }

    /// Run one greeter on `xorg` until it starts a session, exits, or Xorg dies.
    fn run_greeter(
        &self,
        cfg: &DmConfig,
        users: &[users::DmUser],
        sessions: &[XSession],
        xorg: &mut XServer,
        allow_autologin_timer: bool,
    ) -> Result<GreeterOutcome, String> {
        let greeter_user = resolve_greeter_user(self.root, &cfg.greeter_user)
            .map_err(|e| format!("refusing to start greeter (fail-closed): {e}"))?;
        let (proc, parent, greeter_auth) = self.spawn_greeter(cfg, &greeter_user, xorg)?;

        let auth = WorkerAuthenticator {
            tty: xorg.display_name.clone(),
            xdisplay: xorg.display_name.clone(),
            launch: self.launch.clone(),
        };
        let helper_power;
        let mock_power;
        let power: &dyn PowerBackend = if self.privileged {
            helper_power = HelperPower::default();
            &helper_power
        } else {
            // The sandbox harness must never be able to power off the host.
            mock_power = MockPower {
                allow_execute: false,
                ..MockPower::default()
            };
            &mock_power
        };
        let ctx = GreeterContext {
            cfg,
            users: users.to_vec(),
            sessions: sessions.to_vec(),
            auth: &auth,
            power,
            stop_flag: self.signals.stop_flag(),
            allow_autologin_timer,
            signals: Some(self.signals),
            watch: vec![(xorg.pidfd(), "X server"), (proc.exit_fd(), "greeter")],
        };
        // A nearly full disk is said on the login screen before anyone types a password.
        let notice = if self.privileged {
            diskspace::user_space().map(|what| {
                log_msg(&format!("the disk is full ({what}); the login screen says so"));
                diskspace::greeter_notice(&what)
            })
        } else {
            None
        };
        let (run_dir, greeter_pid) = (self.run_dir.clone(), proc.greeter_pid());
        let extras = GreeterExtras {
            notice,
            on_connect: Some(Box::new(move || {
                if let Err(e) = write_greeter_ready(&run_dir, greeter_pid) {
                    log_msg(&format!("could not record that the login screen is up: {e}"));
                }
            })),
        };
        let outcome = serve_greeter_ipc_with(parent.as_raw_fd(), &ctx, &extras);
        drop(parent);
        clear_greeter_ready(&self.run_dir);
        proc.stop();
        let _ = fs::remove_file(&greeter_auth);
        outcome.map_err(|e| format!("greeter IPC error: {e}"))
    }

    fn autologin_now(&self, cfg: &DmConfig, xorg: &XServer) -> Result<WorkerHandle, String> {
        let begin = BeginAuth {
            service: cfg.pam_autologin_service.clone(),
            user: Some(cfg.autologin_user.clone()),
            interactive: false,
            tty: xorg.display_name.clone(),
            xdisplay: xorg.display_name.clone(),
        };
        worker::authenticate_blocking(&self.launch, &begin, None, Some(self.signals), NONINTERACTIVE_AUTH_TIMEOUT)
    }
}

/// Self-check report (`--check`) without touching live Xorg or PAM state.
pub fn run_check(root: &Path) -> (serde_json::Value, bool) {
    let cfg = DmConfig::load_from_root(root);
    let mut errors = Vec::new();
    let mut notes = Vec::new();

    let pam_ok = match pam::probe_libpam() {
        Ok(_) => true,
        Err(e) => {
            errors.push(e);
            false
        }
    };

    let pidfd_ok = supervise::PidFd::open(unsafe { libc::getpid() }).is_ok();
    if !pidfd_ok {
        errors.push("kernel lacks pidfd_open(2) (Linux >= 5.3 required)".to_string());
    }

    let (xorg_bin, _) = resolve_xserver_command(&cfg.xserver_command);
    let xorg_ok = xorg_bin.is_file();
    if !xorg_ok {
        errors.push(format!("X server binary not found: {}", xorg_bin.display()));
    }

    let sessions = discover_xsessions(root, false);
    if sessions.is_empty() {
        notes.push("no /usr/share/xsessions/*.desktop entries found".to_string());
    }

    let greeter_bin = resolve_greeter_binary(&cfg);
    let greeter_ok = greeter_bin.is_file();
    if !greeter_ok {
        notes.push(format!(
            "greeter binary not yet installed at {}",
            greeter_bin.display()
        ));
    }

    let pam_svc_ok = pam_service_exists(root, &cfg.pam_service);
    if !pam_svc_ok {
        notes.push(format!("PAM service {:?} not found", cfg.pam_service));
    }
    let pam_greeter_ok = pam_service_exists(root, &cfg.pam_greeter_service);
    if !pam_greeter_ok {
        notes.push(format!(
            "greeter PAM service {:?} not found (greeter will have no logind session)",
            cfg.pam_greeter_service
        ));
    }

    let ok = errors.is_empty();
    let report = json!({
        "app": "nfua-dm",
        "version": env!("CARGO_PKG_VERSION"),
        "ok": ok,
        "libpam": pam_ok,
        "pidfd": pidfd_ok,
        "xserver": xorg_bin.to_string_lossy(),
        "xserver_ok": xorg_ok,
        "greeter": greeter_bin.to_string_lossy(),
        "greeter_ok": greeter_ok,
        "pam_service": cfg.pam_service,
        "pam_service_ok": pam_svc_ok,
        "pam_autologin_service": cfg.pam_autologin_service,
        "pam_greeter_service": cfg.pam_greeter_service,
        "pam_greeter_service_ok": pam_greeter_ok,
        "user_session": cfg.user_session,
        "autologin_user": cfg.autologin_user,
        "minimum_vt": cfg.minimum_vt,
        "minimum_display_number": cfg.minimum_display_number,
        "display_exact": cfg.display_exact,
        "sessions_count": sessions.len(),
        "sources": cfg.sources,
        "errors": errors,
        "notes": notes,
    });
    (report, ok)
}

/// Run headless `--test-mode`: verifies config, Xauthority roundtrip, PAM probe, and a live
/// in-process Unix socketpair IPC handshake without requiring root, VT, or Xorg.
pub fn run_test_mode(root: &Path) -> Result<serde_json::Value, String> {
    let cfg = DmConfig::load_from_root(root);
    let pam_syms = pam::probe_libpam()?;
    let cookie = MagicCookie::generate().map_err(|e| format!("cookie: {e}"))?;
    let entries = xauth::cookie_entries(0, &cookie);
    let mut encoded = Vec::new();
    for e in &entries {
        e.encode_into(&mut encoded).map_err(|e| format!("xauth encode: {e}"))?;
    }
    let decoded = xauth::parse_xauthority(&encoded).map_err(|e| format!("xauth parse: {e}"))?;
    if decoded != entries {
        return Err("Xauthority roundtrip mismatch".into());
    }

    // Live Unix socketpair IPC smoke check with MockAuthenticator & MockPower.
    let mut sv = [-1 as libc::c_int; 2];
    if unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
            sv.as_mut_ptr(),
        )
    } != 0
    {
        return Err("socketpair failed".into());
    }
    let srv_fd = sv[0];
    let cli_fd = sv[1];

    let cfg_clone = cfg.clone();
    let users = enumerate_users(root);
    let sessions = discover_xsessions(root, false);

    let srv_handle = std::thread::spawn(move || {
        let stop = AtomicBool::new(false);
        let auth = MockAuthenticator {
            valid_password: "test-pass".into(),
            autologin_user: cfg_clone.autologin_user.clone(),
        };
        let power = MockPower::default();
        let ctx = GreeterContext {
            cfg: &cfg_clone,
            users,
            sessions,
            auth: &auth,
            power: &power,
            stop_flag: &stop,
            allow_autologin_timer: false,
            signals: None,
            watch: Vec::new(),
        };
        let res = serve_greeter_ipc(srv_fd, &ctx);
        unsafe {
            libc::close(srv_fd);
        }
        res
    });

    // Send a `connect` frame and read back `hints`, then close cleanly.
    let req = br#"{"type":"connect","resettable":false}"#;
    let hdr = (req.len() as u32).to_be_bytes();
    unsafe {
        let _ = libc::send(cli_fd, hdr.as_ptr().cast(), 4, libc::MSG_NOSIGNAL);
        let _ = libc::send(cli_fd, req.as_ptr().cast(), req.len(), libc::MSG_NOSIGNAL);
    }
    let mut resp_hdr = [0u8; 4];
    let n = unsafe { libc::recv(cli_fd, resp_hdr.as_mut_ptr().cast(), 4, libc::MSG_WAITALL) };
    if n != 4 {
        unsafe {
            libc::close(cli_fd);
        }
        return Err("test-mode IPC connect failed to receive frame header".into());
    }
    let rlen = u32::from_be_bytes(resp_hdr) as usize;
    let mut rbuf = vec![0u8; rlen];
    let n2 = unsafe { libc::recv(cli_fd, rbuf.as_mut_ptr().cast(), rlen, libc::MSG_WAITALL) };
    unsafe {
        libc::close(cli_fd);
    }
    if n2 != rlen as isize {
        return Err("test-mode IPC truncated reply".into());
    }
    let hints: serde_json::Value =
        serde_json::from_slice(&rbuf).map_err(|e| format!("invalid hints JSON: {e}"))?;
    let outcome = srv_handle
        .join()
        .map_err(|_| "IPC server thread panicked".to_string())?
        .map_err(|e| format!("IPC server error: {e}"))?;
    if !matches!(outcome, GreeterOutcome::Disconnected) {
        return Err(format!("unexpected test-mode outcome: {outcome:?}"));
    }

    Ok(json!({
        "app": "nfua-dm",
        "mode": "test-mode",
        "ok": true,
        "pam_symbols": pam_syms.len(),
        "xauth_roundtrip": true,
        "ipc_hints": hints,
    }))
}

/// Main display manager loop.
///
/// `sandbox_password = Some(..)` runs the non-root test harness: virtual X server on display
/// `>= :100`, runtime dir under the config root, a PAM stand-in inside the real session worker,
/// no privilege changes, and a power backend that refuses everything.
fn run_daemon(root: &Path, sandbox_password: Option<String>) -> ExitCode {
    let euid = unsafe { libc::geteuid() };
    let sandbox = sandbox_password.is_some();
    if sandbox && euid == 0 {
        log_msg("--sandbox must not run as root");
        return ExitCode::from(1);
    }
    if !sandbox && euid != 0 {
        log_msg("daemon mode requires root privileges (use --check, --show-config, or --test-mode without root)");
        return ExitCode::from(1);
    }

    // Harden daemon memory before handling any credentials: non-dumpable, and a zero SOFT core
    // limit. The hard limit is kept so sessions get the original limit back (the systemd
    // default `0:infinity`, which `systemd-coredump` relies on).
    session::harden_core_limit();
    unsafe {
        let _ = libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let signals = match Signals::install(&STOP) {
        Ok(s) => s,
        Err(e) => {
            log_msg(&format!("signalfd setup failed: {e}"));
            return ExitCode::from(1);
        }
    };

    let run_dir = if sandbox {
        root.join("run/nfua-dm")
    } else {
        PathBuf::from(RUN_DIR)
    };
    if sandbox {
        let _ = fs::create_dir_all(root.join("run"));
    }
    let daemon = Daemon {
        root,
        run_dir,
        xenv: if sandbox {
            XEnv {
                use_vt: false,
                // Non-root harness: the virtual X servers run as the daemon's own uid.
                trust: xserver::XTrust::current(),
                ..XEnv::default()
            }
        } else {
            XEnv::default()
        },
        launch: WorkerLaunch {
            exe: None,
            sandbox_password,
        },
        signals: &signals,
        privileged: !sandbox,
    };

    // The boot splash quits (keeping its last frame) before the first VT switch: while it owns
    // the console the kernel drops every switch to the login VT (see `splash`).
    let mut splash = if sandbox {
        SplashHandoff::inert(Plymouth::default())
    } else {
        SplashHandoff::new(Plymouth::default())
    };
    let mut first_boot = true;
    let mut tracker = FailureTracker::new();
    let mut disk_full_said = false;
    let give_up = |splash: &mut SplashHandoff<Plymouth>| {
        log_msg("display start failed repeatedly; exiting so the service manager falls back to a text login");
        splash.give_up();
        ExitCode::from(EXIT_GIVE_UP)
    };

    while !signals.pump() {
        if let Err(e) = xauth::ensure_secure_run_dir_owned(&daemon.run_dir, euid) {
            log_msg(&format!("runtime dir {} failed verification: {e}", daemon.run_dir.display()));
            return ExitCode::from(1);
        }

        let cfg = DmConfig::load_from_root(root);
        if sandbox && cfg.minimum_display_number < SANDBOX_MIN_DISPLAY {
            log_msg("--sandbox requires minimum-display-number >= 100");
            return ExitCode::from(1);
        }
        let users = enumerate_users(root);
        let sessions = discover_xsessions(root, !sandbox);

        let started = start_after_splash(&mut splash, || XServer::start(&cfg, &daemon.run_dir, &signals, &daemon.xenv));
        let mut xorg = match started {
            Ok(x) => {
                disk_full_said = false;
                x
            }
            Err(e) => {
                log_msg(&format!("Xorg start failed: {e}"));
                if signals.stop_requested() {
                    break;
                }
                // A full disk is the usual reason a working X server suddenly cannot start: say
                // so where a person sees it, even when the journal cannot write any more.
                let full = if daemon.privileged { diskspace::x_server_space() } else { None };
                if let Some(what) = &full {
                    log_msg(&format!("the disk is full ({what})"));
                    if !disk_full_said {
                        diskspace::console_notice(cfg.minimum_vt, &diskspace::console_text(what));
                        disk_full_said = true;
                    }
                }
                if tracker.failed() {
                    if let Some(what) = &full {
                        // Left on the VT the text login takes over (it does not clear it).
                        diskspace::console_notice(cfg.minimum_vt, &diskspace::console_text(what));
                    }
                    return give_up(&mut splash);
                }
                if !signals.sleep(tracker.next_backoff()) {
                    break;
                }
                continue;
            }
        };
        run_hook_script(&cfg.display_setup_script, &xorg.display_name, &xorg.auth_path);

        let mut chosen: Option<(WorkerHandle, String)> = None;
        let mut greeter_ran = false;
        let mut phase_failed = false;
        let mut greeter_lived = Duration::ZERO;

        // Immediate autologin on first boot (`autologin-user-timeout == 0`): no greeter runs on
        // this X server, so it stays isolated for the user session.
        if first_boot && !cfg.autologin_user.is_empty() && cfg.autologin_user_timeout == 0 {
            first_boot = false;
            match daemon.autologin_now(&cfg, &xorg) {
                Ok(w) => {
                    let canonical = w.username().to_string();
                    let key = if !cfg.autologin_session.is_empty() {
                        cfg.autologin_session.clone()
                    } else {
                        users
                            .iter()
                            .find(|u| u.name == canonical)
                            .map(|u| u.session.clone())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| cfg.user_session.clone())
                    };
                    chosen = Some((w, key));
                }
                Err(e) => log_msg(&format!("autologin failed ({e}); falling back to greeter")),
            }
        }

        if chosen.is_none() && !signals.pump() {
            greeter_ran = true;
            let allow_timer = first_boot;
            first_boot = false;
            let shown = Instant::now();
            match daemon.run_greeter(&cfg, &users, &sessions, &mut xorg, allow_timer) {
                Ok(GreeterOutcome::StartSession(auth_sess)) => {
                    match auth_sess.handle.into_worker() {
                        Some(w) => chosen = Some((w, auth_sess.session_key)),
                        None => log_msg("authenticated identity has no session worker"),
                    }
                }
                Ok(GreeterOutcome::Stopped) => {}
                Ok(GreeterOutcome::Disconnected) => {
                    log_msg("greeter ended without starting a session");
                    phase_failed = true;
                }
                Err(e) => {
                    log_msg(&e);
                    phase_failed = true;
                }
            }
            greeter_lived = shown.elapsed();
        }

        // Strict X11 isolation: whenever a greeter ran, retire that X server and its cookie and
        // start a fresh one with a brand-new cookie for the user session.
        let user_xorg: Option<XServer> = if greeter_ran {
            let (gdisp, gauth) = (xorg.display_name.clone(), xorg.auth_path.clone());
            xorg.stop();
            run_hook_script(&cfg.display_stopped_script, &gdisp, &gauth);
            if chosen.is_some() && !signals.pump() {
                match start_after_splash(&mut splash, || XServer::start(&cfg, &daemon.run_dir, &signals, &daemon.xenv)) {
                    Ok(x) => {
                        run_hook_script(&cfg.display_setup_script, &x.display_name, &x.auth_path);
                        Some(x)
                    }
                    Err(e) => {
                        log_msg(&format!("fresh user Xorg start failed: {e}"));
                        phase_failed = true;
                        None
                    }
                }
            } else {
                None
            }
        } else {
            Some(xorg)
        };

        if let (Some((worker, session_key)), Some(mut active_xorg)) = (chosen.take(), user_xorg) {
            if !signals.pump() && active_xorg.is_alive() {
                let canonical = worker.username().to_string();
                let target_user = users
                    .iter()
                    .find(|u| u.name == canonical)
                    .cloned()
                    .or_else(|| lookup_passwd_user(root, &canonical));
                let target_session = find_session(&sessions, &session_key, &cfg.user_session).cloned();
                match (target_user, target_session) {
                    (Some(user), Some(sess)) => {
                        log_msg(&format!("starting session {:?} for uid {}", sess.key, user.uid));
                        let cookie = active_xorg.cookie.clone();
                        let report = session::run_user_session(
                            &cfg,
                            worker,
                            &user,
                            &sess,
                            &mut active_xorg,
                            &cookie,
                            &daemon.run_dir,
                            &signals,
                            daemon.privileged,
                        );
                        log_msg(&format!("session for uid {} ended: {:?}", user.uid, report.end));
                        match session_verdict(&report) {
                            PhaseVerdict::Healthy => tracker.healthy(),
                            PhaseVerdict::Failed => phase_failed = true,
                            PhaseVerdict::Neutral => {}
                        }
                    }
                    (None, _) => {
                        log_msg("authenticated user not found in passwd");
                        phase_failed = true;
                    }
                    (_, None) => {
                        log_msg(&format!("no X11 session found matching {session_key:?}"));
                        phase_failed = true;
                    }
                }
            }
            let (disp, auth_p) = (active_xorg.display_name.clone(), active_xorg.auth_path.clone());
            active_xorg.stop();
            run_hook_script(&cfg.display_stopped_script, &disp, &auth_p);
        }

        if phase_failed && !signals.stop_requested() {
            // A greeter that stayed up a while was a healthy phase before it ended.
            if greeter_lived >= HEALTHY_PHASE {
                tracker.healthy();
            }
            if tracker.failed() {
                return give_up(&mut splash);
            }
            if !signals.sleep(tracker.next_backoff()) {
                break;
            }
        }
    }

    ExitCode::SUCCESS
}

/// CLI entry point for the `nfua-dm` binary.
pub fn cli_main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();

    // Internal subprocess modes (spawned by the daemon itself).
    match args.first().map(String::as_str) {
        Some("--session-worker") => return worker::worker_main(),
        Some("--power-caps") => return power::power_caps_main(),
        Some("--power-action") => return power::power_action_main(args.get(1).map(String::as_str)),
        Some("--merge-xauthority") => {
            return match (args.get(1), args.get(2)) {
                (Some(src), Some(d)) => session::merge_xauthority_main(src, d),
                _ => ExitCode::from(2),
            };
        }
        _ => {}
    }

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("nfua-dm {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "Usage: nfua-dm [OPTIONS]\n\
             \n\
             X11 display manager for NFUA OS.\n\
             \n\
             Options:\n\
               --show-config          Print resolved configuration and loaded config sources\n\
               --json                 Format --show-config as JSON\n\
               --check                Validate config, libpam.so.0, Xorg, and xsessions (JSON)\n\
               --test-mode            Run headless sandbox self-test (no VT/Xorg/root required)\n\
               --sandbox              Non-root harness: virtual X server on :100+, PAM stand-in\n\
               --config-root DIR      Resolve /etc and /var config trees under DIR\n\
               --version, -V          Print version\n\
               --help, -h             Show this help"
        );
        return ExitCode::SUCCESS;
    }

    let config_root = args
        .iter()
        .position(|a| a == "--config-root")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));

    if args.iter().any(|a| a == "--show-config") {
        let cfg = DmConfig::load_from_root(&config_root);
        if args.iter().any(|a| a == "--json") {
            println!("{}", serde_json::to_string_pretty(&cfg).unwrap_or_default());
        } else {
            print!("{}", cfg.format_show_config());
        }
        return ExitCode::SUCCESS;
    }

    if args.iter().any(|a| a == "--check") {
        let (rep, ok) = run_check(&config_root);
        println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default());
        return if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        };
    }

    if args.iter().any(|a| a == "--test-mode") {
        match run_test_mode(&config_root) {
            Ok(rep) => {
                println!("{}", serde_json::to_string_pretty(&rep).unwrap_or_default());
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("nfua-dm --test-mode failed: {e}");
                return ExitCode::from(1);
            }
        }
    }

    if args.iter().any(|a| a == "--sandbox") {
        if config_root == Path::new("/") {
            log_msg("--sandbox requires --config-root DIR");
            return ExitCode::from(2);
        }
        let pw = env::var("NFUA_DM_SANDBOX_PASSWORD").unwrap_or_default();
        env::remove_var("NFUA_DM_SANDBOX_PASSWORD");
        if pw.is_empty() {
            log_msg("--sandbox requires NFUA_DM_SANDBOX_PASSWORD");
            return ExitCode::from(2);
        }
        return run_daemon(&config_root, Some(pw));
    }

    run_daemon(&config_root, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_passwd_root(tag: &str, passwd: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("nfua-dm-guser-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("etc")).unwrap();
        fs::write(dir.join("etc/passwd"), passwd).unwrap();
        dir
    }

    #[test]
    fn test_shell_words_quoting() {
        assert_eq!(shell_words("  /bin/x  -a b "), vec!["/bin/x", "-a", "b"]);
        assert_eq!(
            shell_words(r#"/usr/bin/hook "arg with space" 'single $X' a\ b"#),
            vec!["/usr/bin/hook", "arg with space", "single $X", "a b"]
        );
        assert_eq!(shell_words(r#""esc \" q" ''"#), vec!["esc \" q", ""]);
        assert!(shell_words("   ").is_empty());
    }

    #[test]
    fn test_find_session_fallback_prefers_default_then_nfua() {
        let mk = |k: &str| XSession {
            key: k.into(),
            name: k.into(),
            exec: k.into(),
            try_exec: String::new(),
            desktop_names: String::new(),
        };
        let s = vec![mk("lightdm-xsession"), mk("nfua-rust"), mk("other-desktop")];
        assert_eq!(find_session(&s, "other-desktop", "nfua-rust").unwrap().key, "other-desktop");
        assert_eq!(find_session(&s, "gone", "nfua-rust").unwrap().key, "nfua-rust");
        assert_eq!(find_session(&s, "gone", "also-gone").unwrap().key, "nfua-rust");
        let s2 = vec![mk("lightdm-xsession")];
        assert_eq!(find_session(&s2, "", "").unwrap().key, "lightdm-xsession");
    }

    #[test]
    fn test_resolve_greeter_user_rejects_root_nobody_and_uid0_gid0() {
        // Only root, nobody, and a human user exist -> MUST fail closed!
        let r1 = mk_passwd_root(
            "only-bad",
            "root:x:0:0:root:/root:/bin/bash\n\
             nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n\
             alice:x:1000:1000:Alice:/home/alice:/bin/bash\n",
        );
        assert!(resolve_greeter_user(&r1, "_nfua-dm").is_err());
        assert!(resolve_greeter_user(&r1, "root").is_err());
        assert!(resolve_greeter_user(&r1, "nobody").is_err());
        assert!(resolve_greeter_user(&r1, "alice").is_err());
        assert!(resolve_greeter_user(&r1, "").is_err());
        let _ = fs::remove_dir_all(&r1);

        // Dedicated names with uid==0 or gid==0 MUST be rejected!
        let r2 = mk_passwd_root(
            "zero-ids",
            "_nfua-dm:x:0:125:Bad UID0:/var/lib/nfua-dm:/usr/sbin/nologin\n\
             nfua-dm:x:115:0:Bad GID0:/var/lib/nfua-dm:/usr/sbin/nologin\n\
             lightdm:x:0:0:Bad Both:/var/lib/lightdm:/usr/sbin/nologin\n",
        );
        assert!(resolve_greeter_user(&r2, "_nfua-dm").is_err());
        assert!(resolve_greeter_user(&r2, "nfua-dm").is_err());
        assert!(resolve_greeter_user(&r2, "lightdm").is_err());
        let _ = fs::remove_dir_all(&r2);

        // Valid dedicated account passes, while explicit "root"/"nobody" STILL fail closed!
        let r3 = mk_passwd_root(
            "good",
            "root:x:0:0:root:/root:/bin/bash\n\
             nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n\
             _nfua-dm:x:115:125:NFUA DM::/usr/sbin/nologin\n\
             lightdm:x:116:126:LightDM:/var/lib/lightdm:/usr/sbin/nologin\n",
        );
        let u = resolve_greeter_user(&r3, "_nfua-dm").unwrap();
        assert_eq!(u.name, "_nfua-dm");
        assert_eq!(u.uid, 115);
        assert_eq!(u.gid, 125);
        assert_eq!(greeter_home_dir(&u), "/nonexistent");

        let u2 = resolve_greeter_user(&r3, "lightdm").unwrap();
        assert_eq!(u2.name, "lightdm");
        assert_eq!(greeter_home_dir(&u2), "/var/lib/lightdm");

        assert!(resolve_greeter_user(&r3, "root").is_err());
        assert!(resolve_greeter_user(&r3, "nobody").is_err());
        let _ = fs::remove_dir_all(&r3);
    }

    #[test]
    fn test_pam_service_exists_rejects_paths() {
        let r = mk_passwd_root("pamsvc", "");
        fs::create_dir_all(r.join("etc/pam.d")).unwrap();
        fs::write(r.join("etc/pam.d/lightdm-greeter"), "").unwrap();
        assert!(pam_service_exists(&r, "lightdm-greeter"));
        assert!(!pam_service_exists(&r, "nfua-dm-greeter"));
        assert!(!pam_service_exists(&r, "../pam.d/lightdm-greeter"));
        assert!(!pam_service_exists(&r, ""));
        let _ = fs::remove_dir_all(&r);
    }

    #[test]
    fn test_greeter_direct_stop_kills_entire_setsid_process_group() {
        let dir = env::temp_dir().join(format!("nfua-dm-pgrp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("grandchild.pid");
        let script = format!("sleep 60 & echo $! > '{}'; wait", pid_file.display());
        let env = [("PATH".to_string(), session::DEFAULT_USER_PATH.to_string())]
            .into_iter()
            .collect();
        let p = session::spawn_session_process(
            "/bin/sh",
            &["-c".into(), script],
            &env,
            &SpawnOpts {
                die_with_parent: true,
                ..SpawnOpts::default()
            },
        )
        .unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut gc_pid: libc::pid_t = 0;
        while std::time::Instant::now() < deadline {
            if let Ok(Ok(p)) = fs::read_to_string(&pid_file).map(|t| t.trim().parse::<libc::pid_t>()) {
                gc_pid = p;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(gc_pid > 1, "grandchild should have started");
        let gc_fd = supervise::PidFd::open(gc_pid).unwrap();
        GreeterProc::Direct(p).stop();
        assert!(gc_fd.wait_exit(Duration::from_secs(2)), "grandchild in greeter pgrp must be killed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_shipped_pam_stacks_and_unit_keep_their_invariants() {
        let main = include_str!("../data/pam.d/nfua-dm");
        let auto = include_str!("../data/pam.d/nfua-dm-autologin");
        let greeter = include_str!("../data/pam.d/nfua-dm-greeter");
        let unit = include_str!("../data/systemd/nfua-dm.service");
        let pos = |hay: &str, needle: &str| hay.find(needle).unwrap_or_else(|| panic!("missing {needle:?}"));
        // Password login: distro auth/session stacks, keyring unlock, logind before keyring.
        pos(main, "@include common-auth");
        pos(main, "-auth  optional pam_gnome_keyring.so");
        assert!(pos(main, "@include common-session") < pos(main, "-session optional        pam_gnome_keyring.so auto_start"));
        pos(main, "@include common-password");
        // Autologin: no keyring modules (the user's own unlock flow owns the keyring).
        assert!(!auto.contains("pam_gnome_keyring"));
        pos(auto, "pam_succeed_if.so user != root");
        pos(auto, "password  required pam_deny.so");
        // Greeter: logind session, no real authentication.
        pos(greeter, "auth      required pam_permit.so");
        pos(greeter, "pam_systemd.so");
        // Unit: restarts go straight back (no OnFailure per restart), a crash loop trips the
        // start limit, giving up is terminal, the text login takes VT7 and is removed again by
        // a later good start; no tty1 conflict.
        for needle in [
            "Restart=always",
            "RestartMode=direct",
            "StartLimitIntervalSec=300",
            "StartLimitBurst=3",
            &format!("RestartPreventExitStatus={EXIT_GIVE_UP}"),
            "Conflicts=plymouth-quit.service getty@tty7.service",
            "OnFailure=plymouth-quit.service getty@tty7.service",
            "Alias=display-manager.service",
        ] {
            pos(unit, needle);
        }
        assert!(!unit.contains("getty@tty1"));
    }

    /// Every X server start in the display loop goes through the splash handoff: a start that
    /// switched VTs while plymouth still owned the console would hang on the boot splash.
    #[test]
    fn test_every_display_start_releases_the_boot_splash_first() {
        let src = include_str!("lib.rs");
        let body = &src[src.find("fn run_daemon(").unwrap()..src.find("/// CLI entry point").unwrap()];
        let starts = body.matches("XServer::start(").count();
        let wrapped = body
            .matches("start_after_splash(&mut splash, || XServer::start(")
            .count();
        assert!(starts >= 2, "display loop starts: {starts}");
        assert_eq!(starts, wrapped, "an X server start skips the splash handoff");
        assert!(!body.contains("\"deactivate\""), "plymouth deactivate keeps the console in graphics mode");
    }

    #[test]
    fn test_failure_tracker_resets_only_on_healthy_phases() {
        let mut t = FailureTracker::new();
        for _ in 1..MAX_CONSECUTIVE_FAILURES {
            assert!(!t.failed());
        }
        assert!(t.failed(), "the sixth consecutive failure gives up");
        t.healthy();
        assert_eq!(t.next_backoff(), Duration::from_secs(1));
        assert_eq!(t.next_backoff(), Duration::from_secs(2));
        assert_eq!(t.next_backoff(), Duration::from_secs(4));
        assert_eq!(t.next_backoff(), Duration::from_secs(5));
        assert_eq!(t.next_backoff(), Duration::from_secs(5));
        // Worst case to give up: the backoff sum stays well inside the unit's start-limit
        // interval, so the fallback trips in one daemon run.
        let total: u64 = (0..MAX_CONSECUTIVE_FAILURES)
            .scan(1u64, |b, _| {
                let d = *b;
                *b = (*b * 2).min(5);
                Some(d)
            })
            .sum();
        assert!(total < 60, "backoff sum {total}s");
    }

    #[test]
    fn test_session_verdicts_count_early_abnormal_exits() {
        let r = |end, ran: Option<u64>| SessionReport {
            end,
            ran_for: ran.map(Duration::from_secs),
        };
        let crash = SessionEnd::Exited { code: 0, signal: 11 };
        let nonzero = SessionEnd::Exited { code: 1, signal: 0 };
        let clean = SessionEnd::Exited { code: 0, signal: 0 };
        assert_eq!(session_verdict(&r(crash.clone(), Some(1))), PhaseVerdict::Failed);
        assert_eq!(session_verdict(&r(nonzero.clone(), Some(2))), PhaseVerdict::Failed);
        assert_eq!(session_verdict(&r(clean.clone(), Some(1))), PhaseVerdict::Healthy);
        assert_eq!(session_verdict(&r(crash, Some(3600))), PhaseVerdict::Healthy);
        assert_eq!(session_verdict(&r(SessionEnd::XServerDied, Some(2))), PhaseVerdict::Failed);
        assert_eq!(session_verdict(&r(SessionEnd::WorkerLost, None)), PhaseVerdict::Failed);
        assert_eq!(session_verdict(&r(SessionEnd::Failed("x".into()), None)), PhaseVerdict::Failed);
        assert_eq!(session_verdict(&r(clean, None)), PhaseVerdict::Failed);
        assert_eq!(session_verdict(&r(SessionEnd::Stopped, Some(1))), PhaseVerdict::Neutral);
    }
}
