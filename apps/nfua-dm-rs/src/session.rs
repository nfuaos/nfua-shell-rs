//! User & greeter session lifecycle.
//!
//! Daemon side: isolated `/run/nfua-dm` Xauthority, the [`run_user_session`] supervisor that
//! blocks in `poll(2)` on the session worker, Xorg's pidfd and the signalfd (zero idle wakeups).
//!
//! Worker side: environment merge/sanitisation, async-signal-safe privilege drop
//! (`getgrouplist` before fork + `setgroups`/`setresgid`/`setresuid`), `close_range` FD sweep,
//! and the unprivileged `~/.Xauthority` merge helper.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::RawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::config::DmConfig;
use crate::supervise::{self, pfd, poll_fds, timeout_ms, Signals, Supervised};
use crate::users::{DmUser, XSession};
use crate::worker::{
    FromWorker, SessionKind, SessionSpec, ToWorker, WorkerHandle, SESSION_DRAIN_GRACE,
    WORKER_SHUTDOWN_GRACE,
};
use crate::xauth::{self, MagicCookie};
use crate::xserver::XServer;

/// Default clean `PATH` for user X11 sessions.
pub const DEFAULT_USER_PATH: &str =
    "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// How long a session may take from `OpenSession` to `SessionStarted` (setcred, open_session,
/// logind registration, fork). A stalled PAM module ends in a worker kill and a fresh greeter
/// instead of a black screen.
pub const SESSION_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

/// Carries the daemon's original `RLIMIT_CORE` (`soft:hard`) to the session worker.
pub const CORE_RLIMIT_ENV: &str = "NFUA_DM_CORE_RLIMIT";

static ORIGINAL_CORE_LIMIT: OnceLock<(libc::rlim_t, libc::rlim_t)> = OnceLock::new();

fn current_core_limit() -> (libc::rlim_t, libc::rlim_t) {
    let mut rl = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    unsafe {
        libc::getrlimit(libc::RLIMIT_CORE, &mut rl);
    }
    (rl.rlim_cur, rl.rlim_max)
}

/// The core limit sessions get back: what this process (or, in the worker, the daemon) started
/// with.
pub fn original_core_limit() -> (libc::rlim_t, libc::rlim_t) {
    *ORIGINAL_CORE_LIMIT.get_or_init(current_core_limit)
}

/// Record the original core limit, then zero ONLY the soft limit. The hard limit stays, so the
/// sessions started later can be given their original limit back (e.g. `0:infinity` for
/// `systemd-coredump`); `PR_SET_DUMPABLE=0` is what keeps this process itself out of dumps.
pub fn harden_core_limit() {
    original_core_limit();
    let rl = libc::rlimit {
        rlim_cur: 0,
        rlim_max: current_core_limit().1,
    };
    unsafe {
        libc::setrlimit(libc::RLIMIT_CORE, &rl);
    }
}

/// `soft:hard` for [`CORE_RLIMIT_ENV`].
pub fn core_limit_env_value() -> String {
    let (soft, hard) = original_core_limit();
    format!("{soft}:{hard}")
}

/// Worker: adopt the daemon's original core limit from [`CORE_RLIMIT_ENV`] (if present and
/// within the hard limit we still have).
pub fn adopt_core_limit_from_env() {
    let Some((soft, hard)) = std::env::var(CORE_RLIMIT_ENV).ok().and_then(|v| {
        let (a, b) = v.split_once(':')?;
        Some((a.parse::<libc::rlim_t>().ok()?, b.parse::<libc::rlim_t>().ok()?))
    }) else {
        return;
    };
    let cur_hard = current_core_limit().1;
    let hard = hard.min(cur_hard);
    let _ = ORIGINAL_CORE_LIMIT.set((soft.min(hard), hard));
}

/// RAII cleanup guard ensuring the session's `/run/nfua-dm/user-auth-*` cookie file is
/// always unlinked on teardown or early failure.
struct XauthCleanup(PathBuf);

impl Drop for XauthCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Mark every open file descriptor `>= 3` as `FD_CLOEXEC` using ONLY async-signal-safe syscalls.
///
/// Uses Linux `close_range(3, u32::MAX, CLOSE_RANGE_CLOEXEC)` and falls back to scanning
/// `/proc/self/fd` via raw `open(2)` + `SYS_getdents64` (zero heap allocations).
pub(crate) unsafe fn cloexec_all_from_3() {
    let rc = libc::syscall(
        libc::SYS_close_range,
        3 as libc::c_uint,
        u32::MAX,
        libc::CLOSE_RANGE_CLOEXEC,
    );
    if rc == 0 {
        return;
    }

    let dir_fd = libc::open(
        c"/proc/self/fd".as_ptr(),
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
    );
    if dir_fd >= 0 {
        let mut buf = [0u8; 4096];
        loop {
            let nread = libc::syscall(libc::SYS_getdents64, dir_fd, buf.as_mut_ptr(), buf.len());
            if nread <= 0 {
                break;
            }
            let nread = nread as usize;
            let mut pos = 0usize;
            while pos + 19 < nread {
                let reclen = u16::from_ne_bytes([buf[pos + 16], buf[pos + 17]]) as usize;
                if reclen == 0 || pos + reclen > nread {
                    break;
                }
                let name_bytes = &buf[pos + 19..pos + reclen];
                let mut fd_num: i32 = 0;
                let mut valid = false;
                for &b in name_bytes {
                    if b == 0 {
                        break;
                    }
                    if b.is_ascii_digit() {
                        valid = true;
                        fd_num = fd_num.saturating_mul(10).saturating_add((b - b'0') as i32);
                    } else {
                        valid = false;
                        break;
                    }
                }
                if valid && fd_num >= 3 && fd_num != dir_fd {
                    let flags = libc::fcntl(fd_num, libc::F_GETFD);
                    if flags >= 0 {
                        let _ = libc::fcntl(fd_num, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                    }
                }
                pos += reclen;
            }
        }
        libc::close(dir_fd);
        return;
    }

    let mut rl: libc::rlimit = std::mem::zeroed();
    let max_fd = if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 {
        (rl.rlim_cur as i32).clamp(3, 65536)
    } else {
        4096
    };
    for fd in 3..max_fd {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
        }
    }
}

/// Generate a fresh, isolated Xauthority path strictly inside verified root-owned `run_dir`
/// (`<run_dir>/user-auth-<uid>-<display>-<rand>`). Never touches user-owned `~/.Xauthority`
/// or `/run/user/<uid>/Xauthority` as root!
pub fn resolve_user_xauth_path(user: &DmUser, run_dir: &Path, display_num: u32) -> io::Result<PathBuf> {
    let rand_hex = xauth::random_hex(8)?;
    Ok(run_dir.join(format!("user-auth-{}-{display_num}-{rand_hex}", user.uid)))
}

fn desktop_names(session: &XSession) -> String {
    if !session.desktop_names.is_empty() {
        session.desktop_names.clone()
    } else {
        session.key.clone()
    }
}

/// X11 / XDG variables also placed in the PAM environment before `pam_open_session`, so
/// `pam_systemd` registers the right type/class/seat/VT/display.
pub fn session_pam_env(
    session: Option<&XSession>,
    display_name: &str,
    vt: u32,
    xauth_path: &Path,
    class: &str,
) -> Vec<(String, String)> {
    let mut v = vec![
        ("DISPLAY".to_string(), display_name.to_string()),
        ("XAUTHORITY".to_string(), xauth_path.to_string_lossy().into_owned()),
        ("XDG_SESSION_TYPE".to_string(), "x11".to_string()),
        ("XDG_SESSION_CLASS".to_string(), class.to_string()),
        ("XDG_SEAT".to_string(), "seat0".to_string()),
    ];
    if vt > 0 {
        v.push(("XDG_VTNR".to_string(), vt.to_string()));
    }
    if let Some(session) = session {
        v.push(("XDG_CURRENT_DESKTOP".to_string(), desktop_names(session)));
        v.push(("XDG_SESSION_DESKTOP".to_string(), session.key.clone()));
        v.push(("DESKTOP_SESSION".to_string(), session.key.clone()));
    }
    v
}

/// Variables the daemon forces over the PAM environment for a user session.
pub fn session_overrides(
    user: &DmUser,
    session: &XSession,
    display_name: &str,
    vt: u32,
    xauth_path: &Path,
) -> Vec<(String, String)> {
    let mut v = session_pam_env(Some(session), display_name, vt, xauth_path, "user");
    v.extend([
        ("HOME".to_string(), user.home.clone()),
        ("PWD".to_string(), user.home.clone()),
        ("USER".to_string(), user.name.clone()),
        ("LOGNAME".to_string(), user.name.clone()),
        (
            "SHELL".to_string(),
            if user.shell.is_empty() {
                "/bin/sh".to_string()
            } else {
                user.shell.clone()
            },
        ),
    ]);
    v
}

/// A valid environment variable name: `[A-Za-z_][A-Za-z0-9_]*`.
pub fn is_valid_env_name(k: &str) -> bool {
    let mut bytes = k.bytes();
    matches!(bytes.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Merge the PAM environment with the daemon's overrides. Invalid names and values containing
/// NUL are dropped; overrides always win; `PATH` falls back to [`DEFAULT_USER_PATH`].
pub fn merge_session_env(
    pam_env: &[(String, String)],
    overrides: &[(String, String)],
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for (k, v) in pam_env.iter().chain(overrides) {
        if is_valid_env_name(k) && !v.contains('\0') {
            env.insert(k.clone(), v.clone());
        }
    }
    env.entry("PATH".into())
        .or_insert_with(|| DEFAULT_USER_PATH.into());
    env
}

/// `<run_user>/<uid>` is the user's own runtime dir: a real folder (no link), owned by `uid`,
/// closed to everyone else. That is what `pam_systemd` / `user-runtime-dir@` create.
fn runtime_dir_valid(dir: &Path, uid: u32) -> bool {
    fs::symlink_metadata(dir)
        .is_ok_and(|m| m.file_type().is_dir() && m.uid() == uid && m.mode() & 0o077 == 0)
}

fn env_get<'a>(vars: &'a [(String, String)], key: &str) -> Option<&'a str> {
    vars.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn env_set(vars: &mut Vec<(String, String)>, key: &str, val: String) {
    vars.retain(|(k, _)| k != key);
    vars.push((key.to_string(), val));
}

/// Make sure a user session gets `XDG_RUNTIME_DIR=<run_user>/<uid>` and
/// `DBUS_SESSION_BUS_ADDRESS=unix:path=<run_user>/<uid>/bus`.
///
/// `pam_systemd` normally exports both. When it did not (a module order quirk, a stale value
/// left by `pam_env`, or a runtime dir of another uid) but logind did create the user's own
/// runtime dir, the right values are filled in. A runtime dir that does not exist or is not the
/// user's is never invented: [`crate::worker::check_logind_registration`] then refuses the
/// session instead of starting a desktop without a session bus. Returns log notes.
pub fn ensure_runtime_env(vars: &mut Vec<(String, String)>, uid: u32, run_user: &Path) -> Vec<String> {
    let mut notes = Vec::new();
    let want_dir = run_user.join(uid.to_string());
    let want = want_dir.to_string_lossy().into_owned();
    if !runtime_dir_valid(&want_dir, uid) {
        return notes;
    }
    match env_get(vars, "XDG_RUNTIME_DIR").map(str::trim) {
        Some(v) if v == want => {}
        other => {
            notes.push(format!(
                "XDG_RUNTIME_DIR was {}; using {want}",
                other.filter(|v| !v.is_empty()).map_or("not set".to_string(), |v| format!("{v:?}"))
            ));
            env_set(vars, "XDG_RUNTIME_DIR", want.clone());
        }
    }
    let bus = format!("unix:path={want}/bus");
    let run_user_prefix = format!("unix:path={}/", run_user.to_string_lossy());
    match env_get(vars, "DBUS_SESSION_BUS_ADDRESS").map(str::trim) {
        Some(v) if v == bus => {}
        // A bus the user configured elsewhere is theirs to keep; only a missing one or one that
        // points into another user's runtime dir is replaced.
        Some(v) if !v.is_empty() && !v.starts_with(&run_user_prefix) => {}
        other => {
            if other.is_some_and(|v| !v.is_empty()) {
                notes.push(format!("DBUS_SESSION_BUS_ADDRESS pointed at another runtime dir; using {bus}"));
            }
            env_set(vars, "DBUS_SESSION_BUS_ADDRESS", bus);
        }
    }
    notes
}

/// Program names (`/proc/<pid>/comm`, 15 bytes max) of per-login secret holders that must never
/// outlive the login: a login keyring daemon started by `pam_gnome_keyring` stays unlocked.
const SESSION_SECRET_DAEMONS: &[&str] = &["gnome-keyring-d"];

/// The cgroup v2 path of a process (`0::/user.slice/…/session-3.scope`).
pub fn read_cgroup_path(proc_root: &Path, pid: u32) -> Option<String> {
    let text = fs::read_to_string(proc_root.join(pid.to_string()).join("cgroup")).ok()?;
    text.lines().find_map(|l| l.strip_prefix("0::")).map(|p| p.trim().to_string())
}

/// A logind session scope (`…/session-<id>.scope`), never a service or the user manager.
pub fn is_session_scope(cgroup: &str) -> bool {
    cgroup.starts_with("/user.slice/")
        && cgroup
            .rsplit('/')
            .next()
            .and_then(|leaf| leaf.strip_prefix("session-"))
            .and_then(|id| id.strip_suffix(".scope"))
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// Login secret daemons of `uid` still left in the session scope `cgroup` (pids, never `skip`).
pub fn leftover_secret_daemons(proc_root: &Path, cgroup_root: &Path, cgroup: &str, uid: u32, skip: u32) -> Vec<u32> {
    if !is_session_scope(cgroup) {
        return Vec::new();
    }
    let procs = cgroup_root.join(cgroup.trim_start_matches('/')).join("cgroup.procs");
    let Ok(list) = fs::read_to_string(procs) else {
        return Vec::new();
    };
    list.lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .filter(|&pid| pid > 1 && pid != skip)
        .filter(|&pid| {
            let dir = proc_root.join(pid.to_string());
            let owner = fs::metadata(&dir).map(|m| m.uid()).ok();
            let comm = fs::read_to_string(dir.join("comm")).unwrap_or_default();
            owner == Some(uid) && SESSION_SECRET_DAEMONS.contains(&comm.trim())
                // Still in the same scope (not moved since the list was read).
                && read_cgroup_path(proc_root, pid).as_deref() == Some(cgroup)
        })
        .collect()
}

/// Worker side, after `pam_close_session`: end the login keyring daemon(s) the login started
/// and that are still running in this login's logind scope. `pam_gnome_keyring` leaves its
/// `--daemonize --login` instance behind on many stacks; with `KillUserProcesses=no` the scope
/// would then stay `closing` with an unlocked keyring, one more per sign-in. Nothing else of the
/// user's (lingering tmux, a user service) is touched.
pub fn end_leftover_secret_daemons(uid: u32) {
    let me = std::process::id();
    let proc_root = Path::new("/proc");
    let Some(cg) = read_cgroup_path(proc_root, me) else {
        return;
    };
    let pids = leftover_secret_daemons(proc_root, Path::new("/sys/fs/cgroup"), &cg, uid, me);
    for pid in &pids {
        let Ok(fd) = supervise::PidFd::open(*pid as libc::pid_t) else {
            continue;
        };
        // Re-checked through the pidfd: the pid cannot be reused while we hold it.
        if leftover_secret_daemons(proc_root, Path::new("/sys/fs/cgroup"), &cg, uid, me).contains(pid) {
            crate::log_msg(&format!("ending the login keyring daemon {pid} left by the closed session"));
            fd.send_signal(libc::SIGTERM);
            if !fd.wait_exit(Duration::from_secs(2)) {
                fd.send_signal(libc::SIGKILL);
            }
        }
    }
}

/// Build the clean environment map for the launched user session (PAM env + X11/XDG/user vars).
pub fn build_session_env(
    pam_env: &[(String, String)],
    user: &DmUser,
    session: &XSession,
    display_name: &str,
    vt: u32,
    xauth_path: &Path,
) -> BTreeMap<String, String> {
    merge_session_env(
        pam_env,
        &session_overrides(user, session, display_name, vt, xauth_path),
    )
}

/// Resolve the command `(program, args)` used to launch `session` through `session_wrapper`,
/// falling back to `/etc/X11/Xsession` if a compat wrapper (e.g. `lightdm-session`) is absent,
/// and finally `/bin/sh -c`.
pub fn resolve_session_launch_cmd(cfg: &DmConfig, session: &XSession) -> (String, Vec<String>) {
    let wrapper = Path::new(&cfg.session_wrapper);
    if !cfg.session_wrapper.is_empty() && wrapper.is_file() {
        return (cfg.session_wrapper.clone(), vec![session.exec.clone()]);
    }
    if Path::new("/etc/X11/Xsession").is_file() {
        return ("/etc/X11/Xsession".into(), vec![session.exec.clone()]);
    }
    ("/bin/sh".into(), vec!["-c".into(), session.exec.clone()])
}

/// Target credentials for a session process (resolved before `fork`).
#[derive(Debug, Clone)]
pub struct SpawnIdentity {
    pub uid: u32,
    pub gid: u32,
    /// Supplementary groups to set. `None` = keep the spawning process's list (the session
    /// worker after `initgroups` + `pam_setcred`, so `pam_group` grants survive).
    pub groups: Option<Vec<libc::gid_t>>,
}

/// How [`spawn_session_process`] runs the child.
#[derive(Debug, Clone, Default)]
pub struct SpawnOpts<'a> {
    pub ident: Option<&'a SpawnIdentity>,
    pub home: Option<&'a str>,
    /// File descriptor passed through (close-on-exec cleared).
    pub keep_fd: Option<RawFd>,
    /// `PR_SET_PDEATHSIG=SIGTERM` (armed after the uid change) plus a parent re-check.
    pub die_with_parent: bool,
    /// Greeter-class process: never as uid 0.
    pub refuse_root: bool,
    /// Keep stderr on the daemon's log stream (greeter); otherwise `/dev/null`.
    pub stderr_to_log: bool,
}

/// Spawn a session process (user session or greeter) in its own `setsid()` session.
///
/// Between fork and exec only async-signal-safe syscalls run: signal resets, `close_range`
/// CLOEXEC sweep (keeping only `keep_fd`), the original `RLIMIT_CORE` restored,
/// `setgroups`/`setresgid`/`setresuid`, optional `PR_SET_PDEATHSIG` (set after the uid change,
/// which would clear it) with a parent re-check, and `chdir`.
pub fn spawn_session_process(
    program: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    opts: &SpawnOpts<'_>,
) -> io::Result<Supervised> {
    if let Some(id) = opts.ident {
        if id.uid == 0 && opts.refuse_root {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to run a greeter-class process as root",
            ));
        }
    }
    let c_home = opts.home.and_then(|h| CString::new(h).ok());
    let ids = opts.ident.cloned();
    let keep_fd = opts.keep_fd;
    let die_with_parent = opts.die_with_parent;
    let parent = unsafe { libc::getpid() };
    let (core_soft, core_hard) = original_core_limit();

    let mut cmd = Command::new(program);
    cmd.args(args)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(if opts.stderr_to_log {
            Stdio::inherit()
        } else {
            Stdio::null()
        });

    // SAFETY: async-signal-safe syscalls only; all buffers were allocated before fork.
    unsafe {
        cmd.pre_exec(move || {
            crate::supervise::reset_child_signal_mask();
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            for sig in [
                libc::SIGTERM,
                libc::SIGINT,
                libc::SIGHUP,
                libc::SIGQUIT,
                libc::SIGUSR1,
                libc::SIGUSR2,
                libc::SIGPIPE,
                libc::SIGCHLD,
            ] {
                libc::signal(sig, libc::SIG_DFL);
            }
            cloexec_all_from_3();
            if let Some(fd) = keep_fd {
                let fl = libc::fcntl(fd, libc::F_GETFD);
                if fl < 0 || libc::fcntl(fd, libc::F_SETFD, fl & !libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            // Give the session the daemon's original core limit back (only the soft limit was
            // lowered, so this never needs privilege).
            let rl = libc::rlimit {
                rlim_cur: core_soft,
                rlim_max: core_hard,
            };
            libc::setrlimit(libc::RLIMIT_CORE, &rl);
            if let Some(ref id) = ids {
                if let Some(ref groups) = id.groups {
                    if libc::setgroups(groups.len(), groups.as_ptr()) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if libc::setresgid(id.gid, id.gid, id.gid) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::setresuid(id.uid, id.uid, id.uid) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if die_with_parent {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
            }
            let dir_ok = match c_home {
                Some(ref h) => libc::chdir(h.as_ptr()) == 0,
                None => false,
            };
            if !dir_ok {
                let _ = libc::chdir(c"/".as_ptr());
            }
            Ok(())
        });
    }
    Supervised::spawn(&mut cmd)
}

/// Worker side: merge the session cookie into the user's `~/.Xauthority` by running
/// `nfua-dm --merge-xauthority` AS THE USER (never root inside a user-owned home), bounded to
/// 3 s. Best effort: legacy tools that ignore `$XAUTHORITY` keep working, and a failed merge
/// is logged while the session keeps its own per-session authority file. Returns success.
pub fn merge_home_xauthority(user: &DmUser, ident: Option<&SpawnIdentity>, src: &str, display_num: u32) -> bool {
    if user.home.is_empty() || !Path::new(&user.home).is_dir() {
        return false;
    }
    let mut env = BTreeMap::new();
    env.insert("HOME".to_string(), user.home.clone());
    env.insert("PATH".to_string(), DEFAULT_USER_PATH.to_string());
    let args = vec![
        "--merge-xauthority".to_string(),
        src.to_string(),
        display_num.to_string(),
    ];
    let opts = SpawnOpts {
        ident,
        home: Some(&user.home),
        die_with_parent: true,
        ..SpawnOpts::default()
    };
    match spawn_session_process("/proc/self/exe", &args, &env, &opts) {
        Ok(mut p) => match p.wait_timeout(Duration::from_secs(3)) {
            Some(st) if st.success() => true,
            Some(st) => {
                crate::log_msg(&format!(
                    "~/.Xauthority merge failed ({st}); the session uses its own authority file"
                ));
                false
            }
            None => {
                crate::log_msg("~/.Xauthority merge timed out");
                p.terminate(Duration::ZERO, true);
                false
            }
        },
        Err(e) => {
            crate::log_msg(&format!("~/.Xauthority merge helper failed to start: {e}"));
            false
        }
    }
}

/// The standard Xauthority lock (`XauLockAuth`): `<file>-c` created exclusively, then hard-linked
/// to `<file>-l`. Held for the read-modify-rename so a concurrent `xauth` cannot lose an
/// update. Stale locks (older than `dead`) are broken, as libXau does.
pub struct XauthLock {
    creat: PathBuf,
    link: PathBuf,
}

impl XauthLock {
    pub fn acquire(file: &Path, retries: u32, wait: Duration, dead: Duration) -> io::Result<Self> {
        let mut c = file.as_os_str().to_owned();
        c.push("-c");
        let mut l = file.as_os_str().to_owned();
        l.push("-l");
        let (creat, link) = (PathBuf::from(c), PathBuf::from(l));
        if let Ok(md) = fs::symlink_metadata(&creat) {
            let age = md
                .modified()
                .ok()
                .and_then(|m| m.elapsed().ok())
                .unwrap_or_default();
            if age >= dead {
                let _ = fs::remove_file(&creat);
                let _ = fs::remove_file(&link);
            }
        }
        for attempt in 0..=retries {
            let created = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&creat);
            match created {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
                Err(e) => return Err(e),
            }
            match fs::hard_link(&creat, &link) {
                Ok(()) => return Ok(Self { creat, link }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            }
            if attempt < retries {
                std::thread::sleep(wait);
            }
        }
        Err(io::Error::new(io::ErrorKind::WouldBlock, "Xauthority is locked"))
    }
}

impl Drop for XauthLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.link);
        let _ = fs::remove_file(&self.creat);
    }
}

fn read_regular_nofollow(path: &Path, cap: u64, owner: Option<u32>) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let md = f.metadata()?;
    if !md.file_type().is_file() || md.len() > cap {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not a small regular file"));
    }
    // Ownership is checked on the opened fd, not on a separate path lookup.
    if owner.is_some_and(|o| md.uid() != o) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "owned by another user"));
    }
    let mut buf = Vec::with_capacity(md.len() as usize);
    f.take(cap).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Pure merge: drop every entry for `display_num` from `existing`, append `fresh`.
pub fn merge_xauthority_entries(
    existing: Vec<xauth::XauthEntry>,
    fresh: &[xauth::XauthEntry],
    display_num: u32,
) -> Vec<xauth::XauthEntry> {
    let num = display_num.to_string();
    let mut out: Vec<xauth::XauthEntry> = existing
        .into_iter()
        .filter(|e| e.number != num.as_bytes())
        .collect();
    out.extend_from_slice(fresh);
    out
}

/// `nfua-dm --merge-xauthority SRC DISPLAY` (runs unprivileged as the session user).
pub fn merge_xauthority_main(src: &str, display: &str) -> std::process::ExitCode {
    use std::process::ExitCode;
    let euid = unsafe { libc::geteuid() };
    let (Ok(display_num), Some(home)) = (display.parse::<u32>(), std::env::var_os("HOME")) else {
        return ExitCode::from(2);
    };
    let fresh = match read_regular_nofollow(Path::new(src), 64 * 1024, None)
        .and_then(|b| xauth::parse_xauthority(&b))
    {
        Ok(e) if !e.is_empty() => e,
        _ => return ExitCode::from(1),
    };
    let target = Path::new(&home).join(".Xauthority");
    // Same lock protocol as xauth/libXau: no concurrent writer's update is lost.
    let Ok(_lock) = XauthLock::acquire(&target, 20, Duration::from_millis(100), Duration::from_secs(10))
    else {
        return ExitCode::from(3);
    };
    let existing = match fs::symlink_metadata(&target) {
        Ok(md) if md.file_type().is_symlink() || !md.file_type().is_file() => {
            return ExitCode::from(1);
        }
        Ok(_) => match read_regular_nofollow(&target, 1024 * 1024, Some(euid))
            .and_then(|b| xauth::parse_xauthority(&b))
        {
            Ok(e) => e,
            // Unreadable/corrupt/foreign: leave it alone rather than clobber it.
            Err(_) => return ExitCode::from(1),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return ExitCode::from(1),
    };
    let merged = merge_xauthority_entries(existing, &fresh, display_num);
    match xauth::write_xauthority_atomic(&target, &merged, None) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(1),
    }
}

/// How a user session ended (daemon view).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEnd {
    /// The session process exited (normal logout or crash).
    Exited { code: i32, signal: i32 },
    /// Xorg died underneath the session; the session was torn down.
    XServerDied,
    /// The daemon is stopping (SIGTERM/SIGINT).
    Stopped,
    /// The worker vanished without reporting; its session group was signalled.
    WorkerLost,
    /// PAM session open or session spawn failed, or startup missed its deadline.
    Failed(String),
}

/// A finished session and how long it ran after `SessionStarted` (`None` = never started).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionReport {
    pub end: SessionEnd,
    pub ran_for: Option<Duration>,
}

/// Daemon side: hand the authenticated worker a [`SessionSpec`] and supervise it until the
/// session ends, Xorg dies, or a stop signal arrives. Blocks in `poll(-1)` the whole time.
#[allow(clippy::too_many_arguments)]
pub fn run_user_session(
    cfg: &DmConfig,
    mut worker: WorkerHandle,
    user: &DmUser,
    session: &XSession,
    xorg: &mut XServer,
    cookie: &MagicCookie,
    run_dir: &Path,
    signals: &Signals,
    owner_chown: bool,
) -> SessionReport {
    let failed = |m: String| SessionReport {
        end: SessionEnd::Failed(m),
        ran_for: None,
    };
    let xauth_path = match resolve_user_xauth_path(user, run_dir, xorg.display_num) {
        Ok(p) => p,
        Err(e) => return failed(format!("allocate user Xauthority path: {e}")),
    };
    let _xauth_cleanup = XauthCleanup(xauth_path.clone());
    let entries = xauth::cookie_entries(xorg.display_num, cookie);
    let owner = owner_chown.then_some((user.uid, user.gid));
    if let Err(e) = xauth::write_xauthority_atomic(&xauth_path, &entries, owner) {
        return failed(format!("write user Xauthority {}: {e}", xauth_path.display()));
    }

    let (program, args) = resolve_session_launch_cmd(cfg, session);
    let spec = SessionSpec {
        kind: SessionKind::User,
        user: user.clone(),
        program,
        args,
        pam_env: session_pam_env(Some(session), &xorg.display_name, xorg.vt, &xauth_path, "user"),
        env: session_overrides(user, session, &xorg.display_name, xorg.vt, &xauth_path),
        xdisplay: xorg.display_name.clone(),
        display_num: xorg.display_num,
        merge_xauthority: Some(xauth_path.to_string_lossy().into_owned()),
        keep_fd: None,
        pam_env_allow: None,
    };
    if let Err(e) = worker.send(&ToWorker::OpenSession(Box::new(spec))) {
        worker.shutdown(Duration::from_secs(1));
        return failed(format!("session worker unreachable: {e}"));
    }
    supervise_worker_session(&mut worker, Some(xorg), signals, SESSION_STARTUP_TIMEOUT)
}

/// Supervise a worker that has been told to open a session until it finishes.
///
/// The session must report `SessionStarted` within `startup_timeout` (PAM setcred/open and
/// the fork); otherwise the worker is killed, its session group drained, and the caller gets
/// `Failed` so a fresh greeter can come up.
pub fn supervise_worker_session(
    worker: &mut WorkerHandle,
    mut xorg: Option<&mut XServer>,
    signals: &Signals,
    startup_timeout: Duration,
) -> SessionReport {
    let mut end: Option<SessionEnd> = None;
    let mut sock_open = true;
    let mut xorg_dead = false;
    let mut teardown_deadline: Option<Instant> = None;
    let mut started_at: Option<Instant> = None;
    let startup_deadline = Instant::now() + startup_timeout;

    loop {
        while sock_open {
            match worker.try_recv() {
                Ok(Some(FromWorker::SessionStarted { pid })) => {
                    started_at.get_or_insert_with(Instant::now);
                    crate::log_msg(&format!("session process {pid} started (worker {})", worker.pid()));
                }
                Ok(Some(FromWorker::SessionEnded { code, signal })) => {
                    end.get_or_insert(SessionEnd::Exited { code, signal });
                }
                Ok(Some(FromWorker::Fatal { message })) => {
                    crate::log_msg(&format!("session worker: {message}"));
                    end.get_or_insert(SessionEnd::Failed(message));
                }
                Ok(Some(FromWorker::Message { text, .. })) => {
                    crate::log_msg(&format!("PAM: {}", text.trim()));
                }
                Ok(Some(FromWorker::Prompt { .. })) => {
                    // The worker refuses these itself once the greeter is gone; never answered.
                    crate::log_msg("PAM asked a question after the greeter closed; refused");
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => sock_open = false,
            }
        }

        if worker.has_exited() {
            if end.is_none() {
                end = Some(SessionEnd::WorkerLost);
            }
            let _ = worker.reap(Duration::from_secs(1));
            // Whatever the worker left behind of the session's process group goes too.
            worker.drain_session_group(SESSION_DRAIN_GRACE);
            break;
        }

        let mut begin_teardown = None;
        if started_at.is_none() && end.is_none() && teardown_deadline.is_none()
            && Instant::now() >= startup_deadline
        {
            crate::log_msg(&format!(
                "session did not start within {startup_timeout:?}; stopping its worker"
            ));
            end = Some(SessionEnd::Failed(format!(
                "session did not start within {startup_timeout:?}"
            )));
            // The worker is blocked inside a PAM call and cannot read Terminate: kill it.
            worker.shutdown(Duration::ZERO);
            break;
        }
        if !xorg_dead {
            if let Some(x) = xorg.as_deref_mut() {
                if x.has_exited() {
                    xorg_dead = true;
                    begin_teardown = Some(SessionEnd::XServerDied);
                }
            }
        }
        if signals.pump() {
            begin_teardown.get_or_insert(SessionEnd::Stopped);
        }
        if let Some(reason) = begin_teardown {
            if teardown_deadline.is_none() {
                crate::log_msg(&format!("ending session: {reason:?}"));
                end.get_or_insert(reason);
                if worker.send(&ToWorker::Terminate).is_err() {
                    worker.shutdown(Duration::ZERO);
                    break;
                }
                teardown_deadline = Some(Instant::now() + WORKER_SHUTDOWN_GRACE);
            }
        }
        if let Some(dl) = teardown_deadline {
            if Instant::now() >= dl {
                worker.shutdown(Duration::ZERO);
                break;
            }
        }

        let mut p = vec![pfd(worker.pidfd(), libc::POLLIN), pfd(signals.fd(), libc::POLLIN)];
        if sock_open {
            p.push(pfd(worker.sock_fd(), libc::POLLIN));
        }
        if !xorg_dead {
            if let Some(x) = xorg.as_deref() {
                p.push(pfd(x.pidfd(), libc::POLLIN));
            }
        }
        let deadline = match (teardown_deadline, started_at) {
            (Some(dl), _) => Some(dl),
            (None, None) => Some(startup_deadline),
            (None, Some(_)) => None,
        };
        let tmo = timeout_ms(deadline.map(supervise::remaining));
        if poll_fds(&mut p, tmo).is_err() {
            // Should never happen; avoid a hot loop.
            let _ = signals.sleep(Duration::from_millis(100));
        }
    }
    SessionReport {
        end: end.unwrap_or(SessionEnd::WorkerLost),
        ran_for: started_at.map(|t| t.elapsed()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_session_env_merges_pam_and_xdg() {
        let user = DmUser {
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
        };
        let sess = XSession {
            key: "nfua-rust".into(),
            name: "NFUA OS (Pure Rust)".into(),
            exec: "/usr/bin/nfua-sessiond --start".into(),
            try_exec: String::new(),
            desktop_names: "NFUA".into(),
        };
        let pam_env = vec![
            ("LANG".into(), "uk_UA.UTF-8".into()),
            ("XDG_RUNTIME_DIR".into(), "/run/user/1000".into()),
        ];
        let env = build_session_env(
            &pam_env,
            &user,
            &sess,
            ":0",
            7,
            Path::new("/home/alice/.Xauthority"),
        );
        assert_eq!(env.get("LANG").map(String::as_str), Some("uk_UA.UTF-8"));
        assert_eq!(
            env.get("XDG_RUNTIME_DIR").map(String::as_str),
            Some("/run/user/1000")
        );
        assert_eq!(env.get("DISPLAY").map(String::as_str), Some(":0"));
        assert_eq!(env.get("XDG_SESSION_TYPE").map(String::as_str), Some("x11"));
        assert_eq!(
            env.get("XDG_CURRENT_DESKTOP").map(String::as_str),
            Some("NFUA")
        );
        assert_eq!(
            env.get("XDG_SESSION_DESKTOP").map(String::as_str),
            Some("nfua-rust")
        );
        assert_eq!(env.get("USER").map(String::as_str), Some("alice"));
        assert_eq!(env.get("HOME").map(String::as_str), Some("/home/alice"));
        assert_eq!(env.get("XDG_VTNR").map(String::as_str), Some("7"));

        // PAM can never inject invalid names; overrides beat PAM; PAM PATH survives.
        let env2 = build_session_env(
            &[
                ("DISPLAY".into(), ":9".into()),
                ("BAD=NAME".into(), "x".into()),
                ("1BAD".into(), "x".into()),
                ("NUL".into(), "a\0b".into()),
                ("PATH".into(), "/opt/bin:/usr/bin".into()),
            ],
            &user,
            &sess,
            ":0",
            7,
            Path::new("/run/nfua-dm/user-auth-1000-0-x"),
        );
        assert_eq!(env2.get("DISPLAY").map(String::as_str), Some(":0"));
        assert!(!env2.contains_key("BAD=NAME"));
        assert!(!env2.contains_key("1BAD"));
        assert!(!env2.contains_key("NUL"));
        assert_eq!(env2.get("PATH").map(String::as_str), Some("/opt/bin:/usr/bin"));
        assert_eq!(env.get("PATH").map(String::as_str), Some(DEFAULT_USER_PATH));

        let cfg = DmConfig {
            session_wrapper: "/nonexistent/lightdm-session".into(),
            ..Default::default()
        };
        let (prog, args) = resolve_session_launch_cmd(&cfg, &sess);
        assert!(prog == "/etc/X11/Xsession" || prog == "/bin/sh");
        assert!(args.contains(&sess.exec));
    }

    #[test]
    fn test_resolve_user_xauth_path_never_uses_user_home() {
        let user = DmUser {
            name: "alice".into(),
            display_name: "Alice".into(),
            uid: 1000,
            gid: 1000,
            home: "/tmp".into(), // even when home exists, must NOT be used!
            shell: "/bin/bash".into(),
            image: String::new(),
            session: "nfua-rust".into(),
            logged_in: false,
            login_time: 0,
        };
        let run_dir = Path::new("/run/nfua-dm");
        let p1 = resolve_user_xauth_path(&user, run_dir, 0).unwrap();
        let p2 = resolve_user_xauth_path(&user, run_dir, 0).unwrap();
        assert!(p1.starts_with(run_dir));
        assert!(p2.starts_with(run_dir));
        assert_ne!(p1, p2, "randomized Xauthority paths must be unique");
        let name = p1.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("user-auth-1000-0-"));
        assert!(!p1.starts_with("/tmp"));
    }

    #[test]
    fn test_merge_xauthority_replaces_only_same_display() {
        let c_old = MagicCookie::from_bytes([1u8; 16]);
        let c_new = MagicCookie::from_bytes([2u8; 16]);
        let mut existing = xauth::cookie_entries(0, &c_old);
        existing.extend(xauth::cookie_entries(5, &c_old));
        let fresh = xauth::cookie_entries(0, &c_new);
        let merged = merge_xauthority_entries(existing, &fresh, 0);
        assert_eq!(merged.len(), 4);
        assert!(merged.iter().filter(|e| e.number == b"0").all(|e| e.data == [2u8; 16]));
        assert!(merged.iter().filter(|e| e.number == b"5").all(|e| e.data == [1u8; 16]));
        assert!(merged.iter().any(|e| e.family == xauth::FAMILY_WILD && e.number == b"0"));
    }

    #[test]
    fn test_merge_xauthority_main_refuses_symlink_target() {
        let dir = std::env::temp_dir().join(format!("nfua-dm-xmerge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src-auth");
        let cookie = MagicCookie::from_bytes([7u8; 16]);
        xauth::write_xauthority_atomic(&src, &xauth::cookie_entries(3, &cookie), None).unwrap();
        let victim = dir.join("victim");
        fs::write(&victim, b"keep").unwrap();
        std::os::unix::fs::symlink(&victim, dir.join(".Xauthority")).unwrap();
        let ok = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "session::tests::merge_helper_probe", "--nocapture"])
            .env("NFUA_DM_TEST_MERGE", format!("{}|{}", src.display(), dir.display()))
            .status()
            .unwrap();
        assert!(ok.success());
        assert_eq!(fs::read(&victim).unwrap(), b"keep", "symlink target must never be written");
        fs::remove_file(dir.join(".Xauthority")).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    /// A worker that never reports `SessionStarted` (stuck in a PAM module) is killed at the
    /// startup deadline and reported as `Failed`, instead of a black screen forever.
    #[test]
    fn test_session_startup_deadline_kills_a_stalled_worker() {
        use std::sync::atomic::AtomicBool;
        static STOP: AtomicBool = AtomicBool::new(false);
        let dir = std::env::temp_dir().join(format!("nfua-dm-stall-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("stalled-worker");
        // Ignores its socket and SIGTERM, like a worker blocked inside pam_open_session.
        fs::write(&exe, "#!/bin/sh\ntrap '' TERM\nexec sleep 30\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        let launch = crate::worker::WorkerLaunch {
            exe: Some(exe),
            sandbox_password: None,
        };
        let begin = crate::worker::BeginAuth {
            service: "x".into(),
            user: Some("tester".into()),
            interactive: false,
            tty: ":150".into(),
            xdisplay: ":150".into(),
        };
        let mut w = WorkerHandle::spawn(&launch, &begin, None).unwrap();
        let wpid = w.pid();
        let signals = Signals::install(&STOP).unwrap();
        let t0 = Instant::now();
        let report = supervise_worker_session(&mut w, None, &signals, Duration::from_millis(300));
        assert!(matches!(report.end, SessionEnd::Failed(ref m) if m.contains("did not start")), "{report:?}");
        assert_eq!(report.ran_for, None);
        assert!(t0.elapsed() < Duration::from_secs(5), "teardown took {:?}", t0.elapsed());
        assert!(w.has_exited(), "stalled worker {wpid} must be gone");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The daemon's original core limit comes back in the session; only the soft limit was
    /// zeroed in the daemon, the hard limit was never touched.
    #[test]
    fn test_session_gets_original_core_limit_back() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "session::tests::core_limit_probe", "--nocapture", "--test-threads=1"])
            .env("NFUA_DM_TEST_CORE", "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("CORE-OK"), "{text}");
    }

    /// Re-executed by the test above in its own process (it lowers this process's limits).
    #[test]
    fn core_limit_probe() {
        if std::env::var_os("NFUA_DM_TEST_CORE").is_none() {
            return;
        }
        let (soft0, hard0) = current_core_limit();
        harden_core_limit();
        let (soft1, hard1) = current_core_limit();
        assert_eq!(soft1, 0, "daemon soft core limit must be zero");
        assert_eq!(hard1, hard0, "daemon hard core limit must be kept");
        let env = [("PATH".to_string(), DEFAULT_USER_PATH.to_string())].into_iter().collect();
        let dir = std::env::temp_dir().join(format!("nfua-dm-core-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let out = dir.join("limits");
        let mut p = spawn_session_process(
            "/bin/sh",
            &["-c".into(), format!("ulimit -Sc > '{0}'; ulimit -Hc >> '{0}'", out.display())],
            &env,
            &SpawnOpts::default(),
        )
        .unwrap();
        assert!(p.wait_timeout(Duration::from_secs(5)).is_some_and(|s| s.success()));
        let got = fs::read_to_string(&out).unwrap();
        let fmt = |v: libc::rlim_t| if v == libc::RLIM_INFINITY { "unlimited".to_string() } else { (v / 512).to_string() };
        let fmt_k = |v: libc::rlim_t| if v == libc::RLIM_INFINITY { "unlimited".to_string() } else { (v / 1024).to_string() };
        let lines: Vec<&str> = got.lines().collect();
        assert!(lines[0] == fmt(soft0) || lines[0] == fmt_k(soft0), "session soft core {got:?} vs {soft0}");
        assert!(lines[1] == fmt(hard0) || lines[1] == fmt_k(hard0), "session hard core {got:?} vs {hard0}");
        let _ = fs::remove_dir_all(&dir);
        println!("CORE-OK");
    }

    /// Helper entry re-executed by the test above (no-op in a normal test run).
    #[test]
    fn merge_helper_probe() {
        let Ok(spec) = std::env::var("NFUA_DM_TEST_MERGE") else {
            return;
        };
        let (src, home) = spec.split_once('|').unwrap();
        std::env::set_var("HOME", home);
        let code = merge_xauthority_main(src, "3");
        assert_eq!(code, std::process::ExitCode::from(1));
    }

    fn scratch(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("nfua-dm-sess-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn me() -> u32 {
        unsafe { libc::getuid() }
    }

    #[test]
    fn test_runtime_env_is_filled_for_every_login() {
        use std::os::unix::fs::PermissionsExt;
        let run_user = scratch("rt");
        let uid = me();
        let dir = run_user.join(uid.to_string());
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let want = dir.to_string_lossy().into_owned();
        let bus = format!("unix:path={want}/bus");
        let get = |v: &[(String, String)], k: &str| env_get(v, k).map(str::to_string);

        // pam_systemd gave nothing (the old "2nd login" symptom): both are filled in.
        let mut v = vec![("XDG_SESSION_ID".to_string(), "7".to_string())];
        let notes = ensure_runtime_env(&mut v, uid, &run_user);
        assert_eq!(get(&v, "XDG_RUNTIME_DIR"), Some(want.clone()));
        assert_eq!(get(&v, "DBUS_SESSION_BUS_ADDRESS"), Some(bus.clone()));
        assert_eq!(notes.len(), 1);
        assert!(crate::worker::check_logind_registration(&v).is_ok());

        // A stale runtime dir / bus of another uid is replaced.
        let mut v = vec![
            ("XDG_RUNTIME_DIR".to_string(), format!("{}/120", run_user.display())),
            ("DBUS_SESSION_BUS_ADDRESS".to_string(), format!("unix:path={}/120/bus", run_user.display())),
        ];
        ensure_runtime_env(&mut v, uid, &run_user);
        assert_eq!(get(&v, "XDG_RUNTIME_DIR"), Some(want.clone()));
        assert_eq!(get(&v, "DBUS_SESSION_BUS_ADDRESS"), Some(bus.clone()));
        assert_eq!(v.iter().filter(|(k, _)| k == "XDG_RUNTIME_DIR").count(), 1);

        // Correct values stay untouched, a user-chosen bus elsewhere is kept.
        let mut v = vec![
            ("XDG_RUNTIME_DIR".to_string(), want.clone()),
            ("DBUS_SESSION_BUS_ADDRESS".to_string(), "unix:abstract=/tmp/custom".to_string()),
        ];
        assert!(ensure_runtime_env(&mut v, uid, &run_user).is_empty());
        assert_eq!(get(&v, "DBUS_SESSION_BUS_ADDRESS").as_deref(), Some("unix:abstract=/tmp/custom"));

        // Never invented: a missing, open, linked or foreign runtime dir changes nothing.
        let mut v = Vec::new();
        assert!(ensure_runtime_env(&mut v, uid.wrapping_add(1), &run_user).is_empty());
        assert!(v.is_empty());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(ensure_runtime_env(&mut v, uid, &run_user).is_empty() && v.is_empty());
        fs::remove_dir(&dir).unwrap();
        std::os::unix::fs::symlink("/tmp", &dir).unwrap();
        assert!(ensure_runtime_env(&mut v, uid, &run_user).is_empty() && v.is_empty());
        assert!(crate::worker::check_logind_registration(&v).is_err());
        let _ = fs::remove_dir_all(&run_user);
    }

    #[test]
    fn test_session_scope_names() {
        assert!(is_session_scope("/user.slice/user-1000.slice/session-3.scope"));
        assert!(is_session_scope("/user.slice/user-1000.slice/session-c2.scope"));
        assert!(!is_session_scope("/system.slice/nfua-dm.service"));
        assert!(!is_session_scope("/user.slice/user-1000.slice/user@1000.service/app.slice"));
        assert!(!is_session_scope("/user.slice/user-1000.slice/session-.scope"));
        assert!(!is_session_scope("/user.slice/user-1000.slice/session-3/../x.scope"));
    }

    #[test]
    fn test_leftover_keyring_daemons_only_in_own_scope_and_uid() {
        let root = scratch("cg");
        let proc_root = root.join("proc");
        let cg_root = root.join("cgroup");
        let scope = "/user.slice/user-1000.slice/session-5.scope";
        let other = "/user.slice/user-1000.slice/session-6.scope";
        let put = |pid: u32, comm: &str, cg: &str| {
            let d = proc_root.join(pid.to_string());
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
            fs::write(d.join("cgroup"), format!("0::{cg}\n")).unwrap();
        };
        put(100, "nfua-dm", scope); // the worker itself
        put(101, "gnome-keyring-d", scope); // left by pam_gnome_keyring
        put(102, "tmux: server", scope); // lingering on purpose: never touched
        put(103, "gnome-keyring-d", other); // another login's keyring
        put(104, "gnome-keyring-d", scope); // listed, but moved away since
        fs::write(proc_root.join("104/cgroup"), format!("0::{other}\n")).unwrap();
        let procs = cg_root.join(scope.trim_start_matches('/'));
        fs::create_dir_all(&procs).unwrap();
        fs::write(procs.join("cgroup.procs"), "100\n101\n102\n104\n1\n").unwrap();

        let uid = me();
        assert_eq!(read_cgroup_path(&proc_root, 101).as_deref(), Some(scope));
        assert_eq!(leftover_secret_daemons(&proc_root, &cg_root, scope, uid, 100), vec![101]);
        // Another uid's process is never a match.
        assert!(leftover_secret_daemons(&proc_root, &cg_root, scope, uid.wrapping_add(1), 100).is_empty());
        // Outside a logind session scope (the daemon's own service): nothing at all.
        assert!(leftover_secret_daemons(&proc_root, &cg_root, "/system.slice/nfua-dm.service", uid, 100).is_empty());
        let _ = fs::remove_dir_all(&root);
    }
}
