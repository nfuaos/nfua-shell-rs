//! Xorg VT & X11 display server launcher: stale-lock reclaim, `SIGUSR1` readiness via the
//! daemon signalfd, pidfd supervision, bounded VT switching, and clean teardown.
//!
//! Display probing never blocks: the X socket is probed with a non-blocking `connect(2)` (a
//! full accept queue reads as "busy", never as a hang), the socket and lock directories are
//! pinned by fd and checked for ownership and the sticky bit, and only entries owned by the
//! trusted uid (root, or the daemon's own uid in the sandbox harness) can keep a display busy.
//! Anything a local user planted in `/tmp` is removed as a hostile leftover, and every unlink
//! re-checks that the entry is still the inode that was inspected.

use std::ffi::CString;
use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::DmConfig;
use crate::session::cloexec_all_from_3;
use crate::supervise::{self, pfd, poll_fds, timeout_ms, Signals, Supervised};
use crate::xauth::{self, MagicCookie};

/// How long Xorg gets to become ready.
const XORG_READY_TIMEOUT: Duration = Duration::from_secs(15);
/// Grace between `SIGTERM` and `SIGKILL` when stopping Xorg.
const XORG_STOP_GRACE: Duration = Duration::from_secs(5);
/// Upper bound on waiting for a VT switch to be reported active.
const VT_SWITCH_TIMEOUT: Duration = Duration::from_secs(3);
/// Attempts at making the server's VT the active one after Xorg reports ready.
const VT_ACTIVATE_ATTEMPTS: u32 = 3;
/// Longest a non-blocking connect may stay in progress before the socket counts as busy.
const SOCKET_PROBE_TIMEOUT: Duration = Duration::from_millis(100);

/// Who may legitimately own X lockfiles, X sockets and X server processes: root in
/// production, the daemon's own uid in the non-root sandbox harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XTrust {
    pub uid: u32,
}

impl XTrust {
    /// The daemon's own effective uid (root in production).
    pub fn current() -> Self {
        Self {
            uid: unsafe { libc::geteuid() },
        }
    }
}

fn lstat_at(dir: libc::c_int, name: &CString) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

fn file_type(st: &libc::stat) -> libc::mode_t {
    st.st_mode & libc::S_IFMT
}

/// A directory pinned by an `O_PATH` fd so that later lookups and unlinks cannot be redirected
/// by swapping a path component.
struct PinnedDir {
    fd: OwnedFd,
}

impl PinnedDir {
    /// Open and validate `path`: a real directory (no symlink), owned by root or by the daemon
    /// itself, and sticky whenever group/other may write to it. `Ok(None)` = does not exist.
    fn open(path: &Path) -> Result<Option<Self>, String> {
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| format!("{}: invalid path", path.display()))?;
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                _ => Err(format!("{}: {e} (must be a real directory)", path.display())),
            };
        }
        let dir = Self {
            fd: unsafe { OwnedFd::from_raw_fd(fd) },
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(dir.fd.as_raw_fd(), &mut st) } != 0 {
            return Err(format!("{}: {}", path.display(), io::Error::last_os_error()));
        }
        let me = unsafe { libc::geteuid() };
        if st.st_uid != 0 && st.st_uid != me {
            return Err(format!(
                "{} is owned by uid {} (expected root): refusing to trust it",
                path.display(),
                st.st_uid
            ));
        }
        if st.st_mode & 0o022 != 0 && st.st_mode & libc::S_ISVTX == 0 {
            return Err(format!(
                "{} is group/world-writable without the sticky bit: refusing to trust it",
                path.display()
            ));
        }
        Ok(Some(dir))
    }

    fn lstat(&self, name: &CString) -> Option<libc::stat> {
        lstat_at(self.fd.as_raw_fd(), name).ok()
    }

    /// Path that resolves through the pinned fd (for `connect(2)`, which has no `*at` form).
    fn via_fd(&self, name: &str) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}/{name}", self.fd.as_raw_fd()))
    }

    /// Unlink `name` only if it is still the inode that was inspected (`seen`).
    fn unlink_if_same(&self, name: &CString, seen: &libc::stat) -> bool {
        match self.lstat(name) {
            None => true,
            Some(now) if now.st_dev == seen.st_dev && now.st_ino == seen.st_ino => {
                let rc = unsafe { libc::unlinkat(self.fd.as_raw_fd(), name.as_ptr(), 0) };
                rc == 0 || self.lstat(name).is_none()
            }
            // Replaced since we looked: leave the new entry alone.
            Some(_) => false,
        }
    }

    /// Read the pid from an X lockfile (`%10d\n`) through the pinned dir, only if it is still the
    /// regular file that was inspected.
    fn read_lock_pid(&self, name: &CString, seen: &libc::stat) -> Option<libc::pid_t> {
        let fd = unsafe {
            libc::openat(
                self.fd.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY,
            )
        };
        if fd < 0 {
            return None;
        }
        let mut f = unsafe { fs::File::from_raw_fd(fd) };
        let md = f.metadata().ok()?;
        if !md.file_type().is_file() || md.dev() != seen.st_dev || md.ino() != seen.st_ino {
            return None;
        }
        let mut buf = [0u8; 32];
        let n = f.read(&mut buf).ok()?;
        std::str::from_utf8(&buf[..n])
            .ok()?
            .trim()
            .parse::<libc::pid_t>()
            .ok()
            .filter(|&p| p > 0)
    }
}

/// True if `pid` is a live X server owned by the trusted uid (`/proc/<pid>` owner and `comm`).
/// A recycled pid that now belongs to something else, or a process run by another user that
/// merely calls itself `Xorg`, does not count.
fn pid_is_live_x_server(pid: libc::pid_t, proc_root: &Path, trust: XTrust) -> bool {
    let alive = unsafe { libc::kill(pid, 0) } == 0
        || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if !alive {
        return false;
    }
    let dir = proc_root.join(pid.to_string());
    match fs::metadata(&dir) {
        Ok(md) if md.uid() != trust.uid => return false,
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return false,
        // Can't tell: stay conservative and treat it as live.
        Err(_) => return true,
    }
    match fs::read_to_string(dir.join("comm")) {
        Ok(comm) => {
            let c = comm.trim();
            c == "X" || c.starts_with("Xorg") || c.starts_with("Xvfb") || c.starts_with("Xephyr")
                || c.starts_with("Xwayland") || c.starts_with("Xvnc") || c.starts_with("Xnest")
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// Result of a non-blocking connect to a Unix stream socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketProbe {
    /// Nothing at that path.
    Absent,
    /// A socket file nobody listens on (stale).
    Refused,
    /// A listener accepted the connection.
    Accepting,
    /// A listener exists but could not take us right now (full accept queue), or the result is
    /// ambiguous. Never treated as stale.
    Busy,
}

/// Probe `path` with a non-blocking `connect(2)`. Bounded by [`SOCKET_PROBE_TIMEOUT`]; a full
/// accept queue (`EAGAIN`) returns [`SocketProbe::Busy`] at once instead of blocking.
pub fn probe_socket(path: &Path) -> SocketProbe {
    let bytes = path.as_os_str().as_bytes();
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return SocketProbe::Busy;
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (d, s) in addr.sun_path.iter_mut().zip(bytes) {
        *d = *s as libc::c_char;
    }
    let raw = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if raw < 0 {
        return SocketProbe::Busy;
    }
    let sock = unsafe { OwnedFd::from_raw_fd(raw) };
    let len = (std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1) as libc::socklen_t;
    let rc = unsafe {
        libc::connect(
            sock.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast(),
            len,
        )
    };
    if rc == 0 {
        return SocketProbe::Accepting;
    }
    let classify = |errno: Option<i32>| match errno {
        Some(libc::ECONNREFUSED) => SocketProbe::Refused,
        Some(libc::ENOENT) | Some(libc::ENOTDIR) => SocketProbe::Absent,
        _ => SocketProbe::Busy,
    };
    let errno = io::Error::last_os_error().raw_os_error();
    if errno != Some(libc::EINPROGRESS) {
        return classify(errno);
    }
    let mut p = [pfd(sock.as_raw_fd(), libc::POLLOUT)];
    if poll_fds(&mut p, timeout_ms(Some(SOCKET_PROBE_TIMEOUT))).unwrap_or(0) == 0 {
        return SocketProbe::Busy;
    }
    let mut err: libc::c_int = 0;
    let mut elen = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            (&mut err as *mut libc::c_int).cast(),
            &mut elen,
        )
    } != 0
    {
        return SocketProbe::Busy;
    }
    if err == 0 {
        SocketProbe::Accepting
    } else {
        classify(Some(err))
    }
}

/// Outcome of probing one display number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayState {
    Free,
    /// Only stale or hostile artifacts were present and removed.
    Reclaimed,
    Busy,
}

/// Probe display `d`: free, reclaimable (stale or hostile lock/socket removed), or genuinely busy.
///
/// Only artifacts owned by `trust.uid` can make a display busy: a listening (or full-queue)
/// trusted socket, or a trusted lockfile naming a live X server whose `/proc` entry is owned by
/// `trust.uid` (a server mid-startup has its lock before its socket). Everything else in the
/// lock or socket directory is stale debris or a hostile plant and is removed. `Err` = the
/// directories themselves are not trustworthy.
pub fn probe_display(
    d: u32,
    x11_dir: &Path,
    lock_dir: &Path,
    proc_root: &Path,
    trust: XTrust,
) -> Result<DisplayState, String> {
    let xdir = PinnedDir::open(x11_dir)?;
    let ldir = PinnedDir::open(lock_dir)?;
    let sock_name = format!("X{d}");
    let c_sock = CString::new(sock_name.clone()).map_err(|e| e.to_string())?;
    let c_lock = CString::new(format!(".X{d}-lock")).map_err(|e| e.to_string())?;
    let sock_st = xdir.as_ref().and_then(|x| x.lstat(&c_sock));
    let lock_st = ldir.as_ref().and_then(|l| l.lstat(&c_lock));
    if sock_st.is_none() && lock_st.is_none() {
        return Ok(DisplayState::Free);
    }

    if let (Some(x), Some(st)) = (xdir.as_ref(), sock_st.as_ref()) {
        if st.st_uid == trust.uid && file_type(st) == libc::S_IFSOCK {
            match probe_socket(&x.via_fd(&sock_name)) {
                SocketProbe::Accepting | SocketProbe::Busy => return Ok(DisplayState::Busy),
                SocketProbe::Refused | SocketProbe::Absent => {}
            }
        } else {
            crate::log_msg(&format!(
                "X socket for :{d} is not a socket owned by uid {} (owner {}): removing it",
                trust.uid, st.st_uid
            ));
        }
    }
    if let (Some(l), Some(st)) = (ldir.as_ref(), lock_st.as_ref()) {
        if st.st_uid == trust.uid && file_type(st) == libc::S_IFREG {
            if let Some(pid) = l.read_lock_pid(&c_lock, st) {
                if pid_is_live_x_server(pid, proc_root, trust) {
                    return Ok(DisplayState::Busy);
                }
            }
            // Unparseable lock: Xorg writes it atomically via link(2), so this is not a server
            // mid-startup; it is debris.
        } else {
            crate::log_msg(&format!(
                "X lock for :{d} is not a regular file owned by uid {} (owner {}): removing it",
                trust.uid, st.st_uid
            ));
        }
    }

    let mut ok = true;
    if let (Some(l), Some(st)) = (ldir.as_ref(), lock_st.as_ref()) {
        ok &= l.unlink_if_same(&c_lock, st);
    }
    if let (Some(x), Some(st)) = (xdir.as_ref(), sock_st.as_ref()) {
        ok &= x.unlink_if_same(&c_sock, st);
    }
    Ok(if ok { DisplayState::Reclaimed } else { DisplayState::Busy })
}

/// Probe for the first usable X11 display number `>= min_display`, reclaiming stale locks and
/// sockets left by a crashed/SIGKILLed server so the session never drifts off `:0`.
pub fn find_free_display_in(
    min_display: u32,
    max_display: u32,
    x11_dir: &Path,
    lock_dir: &Path,
) -> Result<u32, String> {
    find_free_display_with(
        min_display,
        max_display,
        x11_dir,
        lock_dir,
        Path::new("/proc"),
        false,
        XTrust::current(),
    )
}

/// Like [`find_free_display_in`]; with `exact`, only `min_display` is acceptable (fail loudly
/// instead of drifting to another display).
pub fn find_free_display_with(
    min_display: u32,
    max_display: u32,
    x11_dir: &Path,
    lock_dir: &Path,
    proc_root: &Path,
    exact: bool,
    trust: XTrust,
) -> Result<u32, String> {
    let upper = if exact { min_display } else { max_display };
    for d in min_display..=upper {
        match probe_display(d, x11_dir, lock_dir, proc_root, trust)? {
            DisplayState::Free => return Ok(d),
            DisplayState::Reclaimed => {
                crate::log_msg(&format!("reclaimed stale X lock/socket for :{d}"));
                return Ok(d);
            }
            DisplayState::Busy => {}
        }
    }
    if exact {
        Err(format!("display :{min_display} is held by a live X server (display-exact=true)"))
    } else {
        Err(format!(
            "no free X11 display available in range :{min_display}..=:{max_display}"
        ))
    }
}

/// Resolve the Xorg executable path and any extra arguments from `xserver-command`.
pub fn resolve_xserver_command(raw: &str) -> (PathBuf, Vec<String>) {
    let parts = crate::shell_words(raw);
    let (cmd, extra) = match parts.split_first() {
        Some((c, rest)) => (c.clone(), rest.to_vec()),
        None => ("Xorg".to_string(), Vec::new()),
    };
    let bin = if matches!(cmd.as_str(), "X" | "Xorg") {
        if Path::new("/usr/lib/xorg/Xorg").is_file() {
            PathBuf::from("/usr/lib/xorg/Xorg")
        } else {
            PathBuf::from("/usr/bin/Xorg")
        }
    } else {
        PathBuf::from(cmd)
    };
    (bin, extra)
}

/// Build the Xorg command-line argument vector for `display_num` and `vt` (`vt == 0` = no VT
/// arguments, for nested/virtual servers in the sandbox harness).
pub fn build_xorg_args(
    cfg: &DmConfig,
    extra_args: &[String],
    display_num: u32,
    vt: u32,
    auth_path: &Path,
) -> Vec<String> {
    let mut args = Vec::with_capacity(extra_args.len() + 10);
    args.push(format!(":{display_num}"));
    if vt > 0 {
        args.push(format!("vt{vt}"));
    }
    if !cfg.xserver_allow_tcp {
        args.push("-nolisten".into());
        args.push("tcp".into());
    }
    if vt > 0 {
        args.push("-novtswitch".into());
    }
    args.push("-auth".into());
    args.push(auth_path.to_string_lossy().into_owned());
    args.push("-background".into());
    args.push("none".into());
    args.push("-noreset".into());
    args.extend(extra_args.iter().cloned());
    args
}

/// Where X servers keep their sockets/locks, and whether to drive a real VT.
#[derive(Debug, Clone)]
pub struct XEnv {
    pub x11_dir: PathBuf,
    pub lock_dir: PathBuf,
    /// Drive `vt<N>` / VT switching (false in the sandbox harness).
    pub use_vt: bool,
    /// Owner an X server's lock/socket/process must have (root; the daemon uid in the sandbox).
    pub trust: XTrust,
}

impl Default for XEnv {
    fn default() -> Self {
        Self {
            x11_dir: PathBuf::from("/tmp/.X11-unix"),
            lock_dir: PathBuf::from("/tmp"),
            use_vt: true,
            trust: XTrust { uid: 0 },
        }
    }
}

/// Active managed Xorg server instance.
pub struct XServer {
    pub display_num: u32,
    pub display_name: String,
    pub vt: u32,
    pub auth_path: PathBuf,
    pub cookie: MagicCookie,
    proc: Supervised,
    x11_dir: PathBuf,
    lock_dir: PathBuf,
}

/// Minimal, explicit environment for the X server (nothing inherited from the daemon).
pub fn xorg_env() -> Vec<(&'static str, &'static str)> {
    vec![("PATH", crate::session::DEFAULT_USER_PATH)]
}

impl XServer {
    /// Generate a fresh MIT-MAGIC-COOKIE-1, pick a display `>= minimum_display_number`
    /// (reclaiming stale artifacts), write `/run/nfua-dm/auth-<display>-<rand>` (`0600`),
    /// spawn Xorg with `SIGUSR1` readiness notification and wait (event-driven) for it.
    pub fn start(cfg: &DmConfig, run_dir: &Path, signals: &Signals, xenv: &XEnv) -> Result<Self, String> {
        let max_display = cfg.minimum_display_number.saturating_add(63);
        let display_num = find_free_display_with(
            cfg.minimum_display_number,
            max_display,
            &xenv.x11_dir,
            &xenv.lock_dir,
            Path::new("/proc"),
            cfg.display_exact,
            xenv.trust,
        )?;
        let vt = if xenv.use_vt { cfg.minimum_vt } else { 0 };
        let display_name = format!(":{display_num}");
        let rand_hex = xauth::random_hex(8).map_err(|e| format!("auth filename random: {e}"))?;
        let auth_path = run_dir.join(format!("auth-{display_num}-{rand_hex}"));
        let cookie = MagicCookie::generate().map_err(|e| format!("cookie generation: {e}"))?;
        xauth::write_xauthority_atomic(&auth_path, &xauth::cookie_entries(display_num, &cookie), None)
            .map_err(|e| format!("write xauthority {}: {e}", auth_path.display()))?;

        let (bin, extra) = resolve_xserver_command(&cfg.xserver_command);
        let mut args = build_xorg_args(cfg, &extra, display_num, vt, &auth_path);
        if xenv.use_vt {
            // Xorg exits at once when it cannot write its log: on a full or read-only /var/log
            // the log goes to the daemon's own tmpfs runtime dir instead.
            let fallback =
                crate::diskspace::xorg_log_fallback(crate::diskspace::fs_state(Path::new("/var/log")), run_dir, display_num);
            if crate::diskspace::add_logfile_arg(&mut args, fallback.as_deref()) {
                crate::log_msg(&format!(
                    "/var/log is full or read-only; the X server logs to {}",
                    run_dir.join(format!("Xorg.{display_num}.log")).display()
                ));
            }
        }

        // Activate the target VT BEFORE spawning `Xorg vt<N> -novtswitch` so Xorg initializes
        // on an already-active VT (DRM master + modeset on frame 1). Bounded; never blocks on a
        // wedged previous server. Xorg's own `VT_ACTIVATE` + `VT_WAITACTIVE` would wait forever
        // on a console the kernel drops switches for, so this is also what keeps Xorg from
        // hanging behind a console a splash left in graphics mode.
        if vt > 0 {
            if let Err(e) = activate_vt(vt, VT_SWITCH_TIMEOUT) {
                crate::log_msg(&format!("VT {vt} switch: {e} (continuing)"));
            }
        }

        signals.clear_usr1();
        let parent = unsafe { libc::getpid() };
        let mut cmd = Command::new(&bin);
        cmd.args(&args)
            .env_clear()
            .envs(xorg_env())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        // SAFETY: async-signal-safe calls only. Xorg sends SIGUSR1 to its parent when it
        // starts with SIGUSR1 ignored; PDEATHSIG makes an orphaned server exit with us. The
        // parent re-check closes the window where the daemon died before PDEATHSIG was armed.
        unsafe {
            cmd.pre_exec(move || {
                crate::supervise::reset_child_signal_mask();
                libc::signal(libc::SIGUSR1, libc::SIG_IGN);
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                cloexec_all_from_3();
                Ok(())
            });
        }

        let proc = match Supervised::spawn(&mut cmd) {
            Ok(p) => p,
            Err(e) => {
                let _ = fs::remove_file(&auth_path);
                return Err(format!("failed to spawn {}: {e}", bin.display()));
            }
        };
        let mut server = Self {
            display_num,
            display_name,
            vt,
            auth_path,
            cookie,
            proc,
            x11_dir: xenv.x11_dir.clone(),
            lock_dir: xenv.lock_dir.clone(),
        };

        // Event-driven readiness: SIGUSR1 (signalfd) or Xorg exit (pidfd), with a socket
        // connect check as a fallback when the signal was missed. No sleep polling.
        let sock_path = server.x11_dir.join(format!("X{display_num}"));
        let deadline = Instant::now() + XORG_READY_TIMEOUT;
        loop {
            if signals.pump() {
                server.stop_inner();
                return Err("stop requested while Xorg was starting".into());
            }
            if signals.take_usr1_from(server.proc.pid()) {
                break;
            }
            if let Some(st) = server.proc.try_status() {
                server.cleanup_artifacts(true);
                let _ = fs::remove_file(&server.auth_path);
                return Err(format!("Xorg exited early before becoming ready: {st}"));
            }
            let rem = supervise::remaining(deadline);
            if rem.is_zero() {
                let live = matches!(
                    probe_socket(&sock_path),
                    SocketProbe::Accepting | SocketProbe::Busy
                );
                if live && server.proc.try_status().is_none() {
                    break;
                }
                server.stop_inner();
                return Err(format!(
                    "timed out waiting for Xorg on {} (vt{vt})",
                    server.display_name
                ));
            }
            let mut p = [
                pfd(signals.fd(), libc::POLLIN),
                pfd(server.proc.pidfd(), libc::POLLIN),
            ];
            let _ = poll_fds(&mut p, timeout_ms(Some(rem)));
        }

        // The server is only usable once its VT is the active one; a greeter on an unseen VT
        // is a black screen. Retry, then fail through the normal restart path.
        if vt > 0 {
            let mut last_err = None;
            for attempt in 1..=VT_ACTIVATE_ATTEMPTS {
                match activate_vt(vt, VT_SWITCH_TIMEOUT) {
                    Ok(()) => {
                        last_err = None;
                        break;
                    }
                    Err(e) => {
                        crate::log_msg(&format!("VT {vt} activation attempt {attempt}: {e}"));
                        last_err = Some(e);
                    }
                }
                if signals.pump() {
                    server.stop_inner();
                    return Err("stop requested while activating the VT".into());
                }
            }
            if let Some(e) = last_err {
                server.stop_inner();
                return Err(format!("vt{vt} did not become active: {e}"));
            }
        }
        Ok(server)
    }

    pub fn pid(&self) -> libc::pid_t {
        self.proc.pid()
    }

    pub fn pidfd(&self) -> std::os::unix::io::RawFd {
        self.proc.pidfd()
    }

    /// True once the Xorg process has exited (reaps it).
    pub fn has_exited(&mut self) -> bool {
        self.proc.has_exited()
    }

    /// True if the Xorg server process is still alive.
    pub fn is_alive(&mut self) -> bool {
        !self.has_exited()
    }

    /// Remove our server's lockfile + socket if they still name our (now dead) pid. Works
    /// through the pinned directories; a socket something still listens on is left alone.
    fn cleanup_artifacts(&self, dead: bool) {
        if !dead {
            return;
        }
        let (Ok(Some(ldir)), Ok(Some(xdir))) =
            (PinnedDir::open(&self.lock_dir), PinnedDir::open(&self.x11_dir))
        else {
            return;
        };
        let sock_name = format!("X{}", self.display_num);
        let (Ok(c_lock), Ok(c_sock)) = (
            CString::new(format!(".X{}-lock", self.display_num)),
            CString::new(sock_name.clone()),
        ) else {
            return;
        };
        let Some(lst) = ldir.lstat(&c_lock) else {
            return;
        };
        if ldir.read_lock_pid(&c_lock, &lst) == Some(self.proc.pid()) {
            ldir.unlink_if_same(&c_lock, &lst);
            if let Some(sst) = xdir.lstat(&c_sock) {
                if matches!(
                    probe_socket(&xdir.via_fd(&sock_name)),
                    SocketProbe::Refused | SocketProbe::Absent
                ) {
                    xdir.unlink_if_same(&c_sock, &sst);
                }
            }
        }
    }

    fn stop_inner(&mut self) {
        let st = self.proc.terminate(XORG_STOP_GRACE, false);
        // After a SIGKILL Xorg cannot unlink its own lock/socket; do it so the next start
        // reuses the same display number.
        self.cleanup_artifacts(st.is_some());
        let _ = fs::remove_file(&self.auth_path);
    }

    /// Gracefully stop Xorg (`SIGTERM` → wait 5 s on the pidfd → `SIGKILL`) and remove the
    /// auth cookie plus any lock/socket left behind.
    pub fn stop(mut self) {
        self.stop_inner();
    }
}

impl Drop for XServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// `VT_ACTIVATE`, then wait (bounded) until `/sys/class/tty/tty0/active` reports the VT.
///
/// Never uses `VT_WAITACTIVE`: with a wedged previous server holding `VT_PROCESS` that ioctl
/// blocks forever and is not interruptible by `SIGTERM`.
fn activate_vt(vt: u32, timeout: Duration) -> io::Result<()> {
    activate_vt_with(&mut KernelVt, vt, timeout)
}

/// What [`activate_vt_with`] needs from the kernel VT layer (faked in the tests).
trait VtControl {
    /// The foreground VT.
    fn active(&mut self) -> Option<u32>;
    /// `(vt_mode.mode, KD mode)` of `tty<n>`.
    fn modes(&mut self, n: u32) -> Option<(u8, libc::c_int)>;
    /// `KDSETMODE KD_TEXT` on `tty<n>`.
    fn set_text_mode(&mut self, n: u32) -> io::Result<()>;
    /// `VT_ACTIVATE vt`.
    fn request(&mut self, vt: u32) -> io::Result<()>;
    /// Wait (bounded) until `vt` is the foreground VT.
    fn wait_active(&mut self, vt: u32, timeout: Duration) -> bool;
}

/// The real kernel: `/dev/tty0`, `/dev/tty<n>` and the sysfs `active` attribute.
struct KernelVt;

impl VtControl for KernelVt {
    fn active(&mut self) -> Option<u32> {
        active_console(Path::new(VT_ACTIVE_ATTR))
    }
    fn modes(&mut self, n: u32) -> Option<(u8, libc::c_int)> {
        console_modes(n)
    }
    fn set_text_mode(&mut self, n: u32) -> io::Result<()> {
        console_text_mode(n)
    }
    fn request(&mut self, vt: u32) -> io::Result<()> {
        request_vt(vt)
    }
    fn wait_active(&mut self, vt: u32, timeout: Duration) -> bool {
        wait_vt_active(Path::new(VT_ACTIVE_ATTR), vt, timeout)
    }
}

const VT_ACTIVE_ATTR: &str = "/sys/class/tty/tty0/active";
const VT_AUTO: u8 = 0;

/// The switch itself, over any [`VtControl`].
///
/// The kernel's `set_console()` silently drops a switch away from a console in `VT_AUTO` +
/// `KD_GRAPHICS`: the ioctl returns 0 and nothing happens. A boot splash leaves its console in
/// exactly that state when it exits without putting it back into text mode (`plymouth quit
/// --retain-splash`, `plymouth deactivate`, a killed plymouthd). Nobody owns such a console, so
/// it is put back into text mode before the request is sent, as the kernel itself does
/// (`reset_vc()`) for a `VT_PROCESS` owner that died. The first request then goes through
/// at once instead of being dropped for the whole timeout.
///
/// While the foreground console has no switch owner (`VT_AUTO`), a request that did not land is
/// sent again every [`VT_RESEND_EVERY`] (its mode may change under us, e.g. a getty resetting
/// it). A `VT_PROCESS` owner (an X server) keeps a pending request itself and is never
/// re-signalled.
fn activate_vt_with<C: VtControl>(c: &mut C, vt: u32, timeout: Duration) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut said = false;
    let mut send = true;
    loop {
        if send {
            match c.active() {
                Some(cur) if cur == vt => return Ok(()),
                Some(cur) if c.modes(cur).is_some_and(|(vm, kd)| switch_request_dropped(vm, kd)) => {
                    let done = c.set_text_mode(cur);
                    if !said {
                        said = true;
                        crate::log_msg(&match done {
                            Ok(()) => format!(
                                "tty{cur} was left in graphics mode with nobody handling VT switches \
                                 (boot splash); put it back into text mode for the switch to tty{vt}"
                            ),
                            Err(e) => format!(
                                "tty{cur} is held in graphics mode with nobody handling VT switches, \
                                 and text mode could not be restored ({e}); asking for tty{vt} again"
                            ),
                        });
                    }
                }
                _ => {}
            }
            c.request(vt)?;
        }
        let rem = supervise::remaining(deadline);
        if c.wait_active(vt, rem.min(VT_RESEND_EVERY)) {
            return Ok(());
        }
        if supervise::remaining(deadline).is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, format!("tty{vt} not active within {timeout:?}")));
        }
        send = c
            .active()
            .and_then(|cur| if cur == vt { None } else { c.modes(cur) })
            .is_some_and(|(vm, _)| vm == VT_AUTO);
    }
}

/// How often a request that did not land is repeated (only to a console with no switch owner).
const VT_RESEND_EVERY: Duration = Duration::from_millis(100);

fn request_vt(vt: u32) -> io::Result<()> {
    const VT_ACTIVATE: libc::c_ulong = 0x5606;
    let fd = unsafe { libc::open(c"/dev/tty0".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOCTTY) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let rc = unsafe { libc::ioctl(fd, VT_ACTIVATE, vt as libc::c_int) };
    let err = io::Error::last_os_error();
    unsafe {
        libc::close(fd);
    }
    if rc != 0 {
        return Err(err);
    }
    Ok(())
}

/// The active VT number from the sysfs `active` attribute (`tty<N>`).
fn active_console(attr: &Path) -> Option<u32> {
    parse_active_tty(&fs::read_to_string(attr).ok()?)
}

pub fn parse_active_tty(text: &str) -> Option<u32> {
    text.trim().strip_prefix("tty")?.parse().ok().filter(|n| *n > 0)
}

/// `(vt_mode.mode, KD mode)` of `tty<n>`: `VT_GETMODE` + `KDGETMODE`, read-only queries.
fn console_modes(n: u32) -> Option<(u8, libc::c_int)> {
    const VT_GETMODE: libc::c_ulong = 0x5601;
    const KDGETMODE: libc::c_ulong = 0x4B3B;
    #[repr(C)]
    struct VtMode {
        mode: libc::c_char,
        waitv: libc::c_char,
        relsig: libc::c_short,
        acqsig: libc::c_short,
        frsig: libc::c_short,
    }
    let path = CString::new(format!("/dev/tty{n}")).ok()?;
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return None;
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut vm = VtMode {
        mode: 0,
        waitv: 0,
        relsig: 0,
        acqsig: 0,
        frsig: 0,
    };
    let mut kd: libc::c_int = 0;
    let ok = unsafe {
        libc::ioctl(fd.as_raw_fd(), VT_GETMODE, &mut vm as *mut VtMode) == 0
            && libc::ioctl(fd.as_raw_fd(), KDGETMODE, &mut kd as *mut libc::c_int) == 0
    };
    ok.then_some((vm.mode as u8, kd))
}

/// `KDSETMODE KD_TEXT` on `tty<n>` (needs `CAP_SYS_TTY_CONFIG`; the daemon runs as root).
fn console_text_mode(n: u32) -> io::Result<()> {
    const KDSETMODE: libc::c_ulong = 0x4B3A;
    const KD_TEXT: libc::c_ulong = 0;
    let path = CString::new(format!("/dev/tty{n}")).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDWR | libc::O_CLOEXEC | libc::O_NOCTTY | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    if unsafe { libc::ioctl(fd.as_raw_fd(), KDSETMODE, KD_TEXT) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// True when the kernel drops a switch request away from a console in this state: `VT_AUTO`
/// (no process handles the switch) while in `KD_GRAPHICS`.
pub fn switch_request_dropped(vt_mode: u8, kd_mode: libc::c_int) -> bool {
    const KD_GRAPHICS: libc::c_int = 1;
    vt_mode == VT_AUTO && kd_mode == KD_GRAPHICS
}

/// Wait until the sysfs `active` attribute at `attr` reads `tty<vt>`. Uses `POLLPRI` sysfs
/// notification where the kernel provides it, re-reading at most every 20 ms otherwise.
pub fn wait_vt_active(attr: &Path, vt: u32, timeout: Duration) -> bool {
    use std::os::unix::io::AsRawFd;
    let want = format!("tty{vt}");
    let Ok(f) = fs::File::open(attr) else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 32];
    loop {
        let n = unsafe { libc::pread(f.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
        if n > 0 && std::str::from_utf8(&buf[..n as usize]).map(str::trim) == Ok(want.as_str()) {
            return true;
        }
        let rem = supervise::remaining(deadline);
        if rem.is_zero() {
            return false;
        }
        let mut p = [pfd(f.as_raw_fd(), libc::POLLPRI | libc::POLLERR)];
        let _ = poll_fds(&mut p, timeout_ms(Some(rem.min(Duration::from_millis(20)))));
    }
}

/// Probe the first free display on the live host (`/tmp`), reclaiming stale artifacts.
pub fn find_free_display(min_display: u32) -> Result<u32, String> {
    let max_display = min_display.saturating_add(63).max(63);
    find_free_display_in(
        min_display,
        max_display,
        Path::new("/tmp/.X11-unix"),
        Path::new("/tmp"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn tmp(tag: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!("nfua-dm-xdisp-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("X11-unix")).unwrap();
        fs::create_dir_all(base.join("locks")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        for d in ["X11-unix", "locks"] {
            fs::set_permissions(base.join(d), fs::Permissions::from_mode(0o755)).unwrap();
        }
        base
    }

    /// A pid that is guaranteed dead (spawned and reaped).
    fn dead_pid() -> libc::pid_t {
        let mut c = Command::new("/bin/true").spawn().unwrap();
        let pid = c.id() as libc::pid_t;
        c.wait().unwrap();
        pid
    }

    #[test]
    fn test_build_xorg_args_defaults_and_tcp() {
        let cfg = DmConfig::default();
        let (bin, extra) = resolve_xserver_command("/usr/lib/xorg/Xorg -keeptty");
        assert_eq!(bin, PathBuf::from("/usr/lib/xorg/Xorg"));
        assert_eq!(extra, vec!["-keeptty"]);
        let args = build_xorg_args(&cfg, &extra, 0, 7, Path::new("/run/nfua-dm/auth-0"));
        assert_eq!(args[0], ":0");
        assert_eq!(args[1], "vt7");
        assert!(args.windows(2).any(|w| w == ["-nolisten", "tcp"]));
        assert!(args.contains(&"-novtswitch".to_string()));
        assert!(args.windows(2).any(|w| w == ["-auth", "/run/nfua-dm/auth-0"]));
        assert_eq!(args.last().map(String::as_str), Some("-keeptty"));

        // Virtual server (no VT): no vtN / -novtswitch.
        let a2 = build_xorg_args(&cfg, &[], 150, 0, Path::new("/x"));
        assert!(!a2.iter().any(|a| a.starts_with("vt") || a == "-novtswitch"));
    }

    #[test]
    fn test_live_socket_is_never_reclaimed() {
        let base = tmp("live");
        let x11 = base.join("X11-unix");
        let locks = base.join("locks");
        // :0 has a listening socket (a live server) and a lock naming a dead pid.
        let _listener = UnixListener::bind(x11.join("X0")).unwrap();
        fs::write(locks.join(".X0-lock"), format!("{:>10}\n", dead_pid())).unwrap();
        // :1 lock names a live X-looking pid? use our own pid (not an X server -> stale unless
        // socket accepts). Give :1 a live listener too so it is busy.
        let _l1 = UnixListener::bind(x11.join("X1")).unwrap();
        assert_eq!(find_free_display_in(0, 10, &x11, &locks).unwrap(), 2);
        assert!(locks.join(".X0-lock").exists(), "live display lock must not be touched");
        assert!(x11.join("X0").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_dead_pid_lock_and_refusing_socket_are_reclaimed_on_display_zero() {
        let base = tmp("stale");
        let x11 = base.join("X11-unix");
        let locks = base.join("locks");
        fs::write(locks.join(".X0-lock"), format!("{:>10}\n", dead_pid())).unwrap();
        {
            // Bound then dropped: the socket file remains but refuses connections.
            let _l = UnixListener::bind(x11.join("X0")).unwrap();
        }
        assert!(x11.join("X0").exists());
        assert_eq!(find_free_display_in(0, 10, &x11, &locks).unwrap(), 0);
        assert!(!locks.join(".X0-lock").exists());
        assert!(!x11.join("X0").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_recycled_pid_lock_is_reclaimed_but_live_x_pid_is_not() {
        let base = tmp("recycled");
        let x11 = base.join("X11-unix");
        let locks = base.join("locks");
        let proc_root = base.join("proc");
        let me = std::process::id() as libc::pid_t;
        fs::create_dir_all(proc_root.join(me.to_string())).unwrap();

        // Our (live) pid is not an X server -> recycled pid -> stale.
        fs::write(proc_root.join(format!("{me}/comm")), "cargo-test\n").unwrap();
        fs::write(locks.join(".X0-lock"), format!("{me:>10}\n")).unwrap();
        let me_trust = XTrust::current();
        assert_eq!(probe_display(0, &x11, &locks, &proc_root, me_trust), Ok(DisplayState::Reclaimed));

        // Same live pid but comm says Xorg -> busy, never touched.
        fs::write(proc_root.join(format!("{me}/comm")), "Xorg\n").unwrap();
        fs::write(locks.join(".X0-lock"), format!("{me:>10}\n")).unwrap();
        assert_eq!(probe_display(0, &x11, &locks, &proc_root, me_trust), Ok(DisplayState::Busy));
        assert!(locks.join(".X0-lock").exists());

        // display-exact: busy :0 is an error, not a drift to :1.
        assert!(find_free_display_with(0, 10, &x11, &locks, &proc_root, true, me_trust).is_err());
        assert_eq!(find_free_display_with(0, 10, &x11, &locks, &proc_root, false, me_trust).unwrap(), 1);
        let _ = fs::remove_dir_all(&base);
    }

    /// A listener whose accept queue is full must read as busy at once (a blocking connect
    /// would hang the daemon outside its signalfd loop).
    #[test]
    fn test_full_accept_queue_probe_is_nonblocking_and_busy() {
        let base = tmp("fullq");
        let path = base.join("X11-unix/X0");
        let c = CString::new(path.as_os_str().as_bytes()).unwrap();
        let lfd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(lfd >= 0);
        let _listener = unsafe { OwnedFd::from_raw_fd(lfd) };
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (d, s) in addr.sun_path.iter_mut().zip(c.as_bytes()) {
            *d = *s as libc::c_char;
        }
        let alen = std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t;
        assert_eq!(unsafe { libc::bind(lfd, (&addr as *const libc::sockaddr_un).cast(), alen) }, 0);
        assert_eq!(unsafe { libc::listen(lfd, 0) }, 0);
        // Fill the queue (never accepted) until the kernel says EAGAIN.
        let mut held = Vec::new();
        let mut full = false;
        for _ in 0..64 {
            let fd = unsafe {
                libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC, 0)
            };
            let rc = unsafe { libc::connect(fd, (&addr as *const libc::sockaddr_un).cast(), alen) };
            held.push(unsafe { OwnedFd::from_raw_fd(fd) });
            if rc != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EAGAIN) {
                full = true;
                break;
            }
        }
        assert!(full, "accept queue never filled");
        let t0 = Instant::now();
        assert_eq!(probe_socket(&path), SocketProbe::Busy);
        assert!(t0.elapsed() < Duration::from_millis(500), "probe blocked: {:?}", t0.elapsed());
        // Through the display probe too: a full queue is a live server, never reclaimed.
        let t1 = Instant::now();
        let st = probe_display(0, &base.join("X11-unix"), &base.join("locks"), Path::new("/proc"), XTrust::current());
        assert_eq!(st, Ok(DisplayState::Busy));
        assert!(t1.elapsed() < Duration::from_millis(500));
        assert!(path.exists());
        drop(held);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_probe_socket_classifies_refused_and_absent() {
        let base = tmp("sockcls");
        let path = base.join("X11-unix/X3");
        assert_eq!(probe_socket(&path), SocketProbe::Absent);
        drop(UnixListener::bind(&path).unwrap());
        // A concurrent test's fork() can hold the dropped listener until its exec: allow that
        // window to close.
        let t0 = Instant::now();
        while probe_socket(&path) != SocketProbe::Refused && t0.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(probe_socket(&path), SocketProbe::Refused);
        let _l = { let _ = fs::remove_file(&path); UnixListener::bind(&path).unwrap() };
        assert_eq!(probe_socket(&path), SocketProbe::Accepting);
        let _ = fs::remove_dir_all(&base);
    }

    /// A local user can plant a listening `X0` socket and a `.X0-lock` naming a live process
    /// called `Xorg`; neither is owned by the trusted uid, so both are removed and `:0` stays
    /// usable (no lockout with `display-exact=true`).
    #[test]
    fn test_hostile_non_root_lock_and_socket_are_reclaimed() {
        let base = tmp("hostile");
        let x11 = base.join("X11-unix");
        let locks = base.join("locks");
        let proc_root = base.join("proc");
        let me = std::process::id() as libc::pid_t;
        fs::create_dir_all(proc_root.join(me.to_string())).unwrap();
        fs::write(proc_root.join(format!("{me}/comm")), "Xorg\n").unwrap();
        let _hostile_listener = UnixListener::bind(x11.join("X0")).unwrap();
        fs::write(locks.join(".X0-lock"), format!("{me:>10}\n")).unwrap();
        // Trusted owner is root; every planted entry here is owned by the (non-root) test uid.
        let root_trust = XTrust { uid: 0 };
        assert_ne!(XTrust::current().uid, 0, "run the test suite unprivileged");
        assert_eq!(
            find_free_display_with(0, 0, &x11, &locks, &proc_root, true, root_trust),
            Ok(0)
        );
        assert!(!locks.join(".X0-lock").exists(), "hostile lock must be removed");
        assert!(!x11.join("X0").exists(), "hostile socket must be removed");
        // A non-socket entry in the socket dir is debris as well.
        fs::write(x11.join("X0"), "not a socket").unwrap();
        assert_eq!(probe_display(0, &x11, &locks, &proc_root, XTrust::current()), Ok(DisplayState::Reclaimed));
        // A live process named Xorg but not owned by the trusted uid is not a server.
        assert!(!pid_is_live_x_server(me, &proc_root, root_trust));
        assert!(pid_is_live_x_server(me, &proc_root, XTrust::current()));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_untrusted_parent_dirs_are_refused() {
        use std::os::unix::fs::PermissionsExt;
        let base = tmp("dirs");
        let x11 = base.join("X11-unix");
        let locks = base.join("locks");
        // World-writable without the sticky bit: anyone could swap entries.
        fs::set_permissions(&x11, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(probe_display(0, &x11, &locks, Path::new("/proc"), XTrust::current()).is_err());
        fs::set_permissions(&x11, fs::Permissions::from_mode(0o1777)).unwrap();
        assert_eq!(probe_display(0, &x11, &locks, Path::new("/proc"), XTrust::current()), Ok(DisplayState::Free));
        // A symlinked directory is never followed.
        let link = base.join("x11-link");
        std::os::unix::fs::symlink(&x11, &link).unwrap();
        assert!(probe_display(0, &link, &locks, Path::new("/proc"), XTrust::current()).is_err());
        // A missing socket dir simply has no entries.
        assert_eq!(
            probe_display(0, &base.join("missing"), &locks, Path::new("/proc"), XTrust::current()),
            Ok(DisplayState::Free)
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_unlink_never_removes_a_replaced_entry() {
        let base = tmp("swap");
        let locks = base.join("locks");
        let dir = PinnedDir::open(&locks).unwrap().unwrap();
        let name = CString::new(".X5-lock").unwrap();
        fs::write(locks.join(".X5-lock"), "1\n").unwrap();
        let seen = dir.lstat(&name).unwrap();
        // Replaced between inspection and unlink (new inode): must survive.
        fs::remove_file(locks.join(".X5-lock")).unwrap();
        fs::write(locks.join(".X5-lock-new"), "2\n").unwrap();
        fs::rename(locks.join(".X5-lock-new"), locks.join(".X5-lock")).unwrap();
        assert!(!dir.unlink_if_same(&name, &seen));
        assert!(locks.join(".X5-lock").exists());
        let seen2 = dir.lstat(&name).unwrap();
        assert!(dir.unlink_if_same(&name, &seen2));
        assert!(!locks.join(".X5-lock").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_xorg_env_is_minimal() {
        let env = xorg_env();
        assert_eq!(env, vec![("PATH", crate::session::DEFAULT_USER_PATH)]);
    }

    #[test]
    fn test_find_free_display_exhausted_range_is_err() {
        let base = tmp("exhaust");
        let x11 = base.join("X11-unix");
        let locks = base.join("locks");
        let _a = UnixListener::bind(x11.join("X0")).unwrap();
        let _b = UnixListener::bind(x11.join("X1")).unwrap();
        assert!(find_free_display_in(0, 1, &x11, &locks).is_err());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_wait_vt_active_is_bounded() {
        let base = tmp("vt");
        let attr = base.join("active");
        fs::write(&attr, "tty1\n").unwrap();
        let t0 = Instant::now();
        assert!(!wait_vt_active(&attr, 7, Duration::from_millis(150)));
        assert!(t0.elapsed() < Duration::from_secs(1));
        fs::write(&attr, "tty7\n").unwrap();
        assert!(wait_vt_active(&attr, 7, Duration::from_millis(150)));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_only_a_splash_style_console_drops_switch_requests() {
        // VT_AUTO + KD_GRAPHICS: plymouth holding tty1, the case the kernel silently drops.
        assert!(switch_request_dropped(0, 1));
        // Text console, or a VT_PROCESS owner (an X server) that handles the switch itself.
        assert!(!switch_request_dropped(0, 0));
        assert!(!switch_request_dropped(1, 1));
        assert!(!switch_request_dropped(1, 0));
    }

    /// A model of the kernel VT layer (`set_console()` / `change_console()` / `vt_kdsetmode()`).
    struct FakeVt {
        fg: u32,
        /// `(vt_mode.mode, KD mode)` per console; absent = `VT_AUTO` + `KD_TEXT`.
        modes: std::collections::HashMap<u32, (u8, libc::c_int)>,
        /// `KDSETMODE` is refused (an unprivileged caller).
        text_mode_denied: bool,
        /// After this many waits, something else (a getty's tty reset) puts `fg` into text mode.
        reset_after_waits: Option<u32>,
        requests: u32,
        dropped: u32,
        owner_signals: u32,
        text_mode_calls: u32,
        waits: u32,
    }

    const KD_TEXT: libc::c_int = 0;
    const KD_GRAPHICS: libc::c_int = 1;
    const VT_PROCESS: u8 = 1;

    impl FakeVt {
        fn new(fg: u32, mode: (u8, libc::c_int)) -> Self {
            Self {
                fg,
                modes: [(fg, mode)].into_iter().collect(),
                text_mode_denied: false,
                reset_after_waits: None,
                requests: 0,
                dropped: 0,
                owner_signals: 0,
                text_mode_calls: 0,
                waits: 0,
            }
        }
        fn mode(&self, n: u32) -> (u8, libc::c_int) {
            self.modes.get(&n).copied().unwrap_or((VT_AUTO, KD_TEXT))
        }
    }

    impl VtControl for FakeVt {
        fn active(&mut self) -> Option<u32> {
            Some(self.fg)
        }
        fn modes(&mut self, n: u32) -> Option<(u8, libc::c_int)> {
            Some(self.mode(n))
        }
        fn set_text_mode(&mut self, n: u32) -> io::Result<()> {
            self.text_mode_calls += 1;
            if self.text_mode_denied {
                return Err(io::Error::from_raw_os_error(libc::EPERM));
            }
            let vm = self.mode(n).0;
            self.modes.insert(n, (vm, KD_TEXT));
            Ok(())
        }
        fn request(&mut self, vt: u32) -> io::Result<()> {
            self.requests += 1;
            match self.mode(self.fg) {
                (VT_AUTO, KD_GRAPHICS) => self.dropped += 1,
                (VT_PROCESS, _) => self.owner_signals += 1,
                _ => self.fg = vt,
            }
            Ok(())
        }
        fn wait_active(&mut self, vt: u32, timeout: Duration) -> bool {
            self.waits += 1;
            if self.reset_after_waits == Some(self.waits) {
                let vm = self.mode(self.fg).0;
                self.modes.insert(self.fg, (vm, KD_TEXT));
            }
            if self.fg != vt {
                std::thread::sleep(timeout);
            }
            self.fg == vt
        }
    }

    /// The Beta 9.0 boot: the splash quit with its frame retained, so tty1 is `VT_AUTO` +
    /// `KD_GRAPHICS`. The old code sent a request the kernel dropped and then sat out the whole
    /// 3 s timeout. Now tty1 goes back to text mode first and the one and only request lands.
    #[test]
    fn test_a_console_the_splash_left_in_graphics_never_burns_the_timeout() {
        let mut k = FakeVt::new(1, (VT_AUTO, KD_GRAPHICS));
        let t0 = Instant::now();
        activate_vt_with(&mut k, 7, VT_SWITCH_TIMEOUT).unwrap();
        assert!(t0.elapsed() < Duration::from_millis(50), "took {:?}", t0.elapsed());
        assert_eq!(k.fg, 7);
        assert_eq!((k.requests, k.dropped, k.text_mode_calls), (1, 0, 1));
        assert_eq!(k.mode(1), (VT_AUTO, KD_TEXT));
    }

    /// The installed-disk variant of the same stall: the first request was dropped, then a getty
    /// reset tty1 to text mode while we waited. A text-mode `VT_AUTO` console has no owner to
    /// keep the request, so it is asked again and the switch lands on the next round.
    #[test]
    fn test_a_dropped_request_is_sent_again_once_the_console_is_back_in_text_mode() {
        let mut k = FakeVt::new(1, (VT_AUTO, KD_GRAPHICS));
        k.text_mode_denied = true;
        k.reset_after_waits = Some(1);
        let t0 = Instant::now();
        activate_vt_with(&mut k, 7, VT_SWITCH_TIMEOUT).unwrap();
        assert!(t0.elapsed() < Duration::from_millis(500), "took {:?}", t0.elapsed());
        assert_eq!(k.fg, 7);
        assert_eq!((k.requests, k.dropped), (2, 1));
    }

    /// A text console switches at once: no mode change, one request, no wait.
    #[test]
    fn test_a_text_console_switches_with_one_request() {
        let mut k = FakeVt::new(1, (VT_AUTO, KD_TEXT));
        activate_vt_with(&mut k, 7, VT_SWITCH_TIMEOUT).unwrap();
        assert_eq!((k.fg, k.requests, k.text_mode_calls, k.waits), (7, 1, 0, 1));
        // Already there: nothing is sent at all.
        let mut k = FakeVt::new(7, (VT_PROCESS, KD_GRAPHICS));
        activate_vt_with(&mut k, 7, VT_SWITCH_TIMEOUT).unwrap();
        assert_eq!((k.requests, k.owner_signals, k.text_mode_calls), (0, 0, 0));
    }

    /// An X server owning the console (`VT_PROCESS`) is asked once and never re-signalled, its
    /// graphics mode is never touched, and the wait stays bounded.
    #[test]
    fn test_a_vt_process_owner_is_signalled_once_and_never_forced_to_text() {
        let mut k = FakeVt::new(2, (VT_PROCESS, KD_GRAPHICS));
        let t0 = Instant::now();
        let e = activate_vt_with(&mut k, 7, Duration::from_millis(350)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert_eq!((k.requests, k.owner_signals, k.text_mode_calls), (1, 1, 0));
        assert_eq!(k.mode(2), (VT_PROCESS, KD_GRAPHICS));
    }

    /// A console that stays stuck (text mode refused, nobody resets it) still ends at the timeout.
    #[test]
    fn test_a_stuck_console_is_still_bounded() {
        let mut k = FakeVt::new(1, (VT_AUTO, KD_GRAPHICS));
        k.text_mode_denied = true;
        let t0 = Instant::now();
        assert!(activate_vt_with(&mut k, 7, Duration::from_millis(350)).is_err());
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert_eq!(k.fg, 1);
        assert!(k.requests >= 3 && k.requests == k.dropped, "{} requests", k.requests);
    }

    #[test]
    fn test_parse_active_tty() {
        assert_eq!(parse_active_tty("tty7\n"), Some(7));
        assert_eq!(parse_active_tty("tty1"), Some(1));
        assert_eq!(parse_active_tty("tty0"), None);
        assert_eq!(parse_active_tty("ttyS0"), None);
        assert_eq!(parse_active_tty(""), None);
    }
}
