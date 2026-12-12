//! `nfua-input-guard-rs`: Event-driven, zero-polling X11 input guard replacing the 4 legacy
//! bash/`xev`/`udevadm` processes (`keyboard-layout-guard` + `mouse-flat-guard` + `xev` lifeline
//! + `xinput watch-props` children) in a single tiny native Rust daemon.
//!
//! Architecture:
//! - Connects directly to X11 via `x11rb::rust_connection::RustConnection`: the X11 socket
//!   itself IS the session lifeline — when the X server ends, the daemon exits 0 cleanly with
//!   zero `xev` subprocesses.
//! - Subscribes to XInput2 `XI_HierarchyChanged` + `XI_PropertyEvent`, root `_XKB_RULES_NAMES`
//!   `PropertyNotify`, and XKB `NewKeyboardNotify` / `MapNotify` / `StateNotify` (Mod2/NumLock).
//! - Blocks in `poll(2)` on `[x11_fd, signal_pipe_fd]` with infinite timeout (`-1`) when idle
//!   and debounces hotplug / property bursts by 300 ms (capped at 1500 ms so continuous noise
//!   cannot starve enforcement).
//! - Holds exclusive `flock` on `$XDG_RUNTIME_DIR/nfua-input-guard.lock` and publishes its PID
//!   to `$XDG_RUNTIME_DIR/mouse-flat-guard.pid` for seamless `SIGUSR1` reload compatibility with
//!   `nfua-settings`.
//! - Reads `~/.config/mouse-flat-guard.conf` (`profile=0 1 0` or `1 0 0`, `speed=-1.0..=1.0`,
//!   falling back to flat `0 1 0` + `0.000000` on missing/malformed entries) and enforces libinput
//!   pointer profile + speed directly via XI2 properties plus core pointer control (`xset m 1 0`).
//! - Checks XKB layout (`us,ua`), options (`compose:menu`, `numpad:mac`), and NumLock (`Mod2`)
//!   and re-applies ONLY when drifted.

use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nfua_common_rs::paths::{self, XdgKind};
use serde_json::json;
use x11rb::connection::Connection as _;
use x11rb::errors::ConnectionError;
use x11rb::protocol::xinput::{self, ConnectionExt as _, DeviceType, XIEventMask};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, ModMask, PropMode};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::{ensure_parent, format_local_datetime, proc_alive, which_exe, SignalPipe};

const APP_NAME: &str = "nfua-input-guard";
const USE_CORE_KEYBOARD: xkb::DeviceSpec = 0x100;
const XI_ALL_DEVICES: u16 = 0;

pub const DEBOUNCE_MS: u64 = 300;
pub const MAX_DEBOUNCE_WAIT_MS: u64 = 1_500;
const MAX_CONF_BYTES: u64 = 64 * 1024;
const MAX_PID_FILE_BYTES: u64 = 64;
pub const MAX_KBD_LOG_BYTES: u64 = 256 * 1024;
pub const HELPER_TIMEOUT: Duration = Duration::from_secs(5);
pub const KBD_BACKOFF_INITIAL_MS: u64 = 1_000;
pub const KBD_BACKOFF_MAX_MS: u64 = 60_000;
const XK_NUM_LOCK: u32 = 0xff7f;

static PID_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub const REQUIRED_LAYOUT: &str = "us,ua";
pub const REQUIRED_OPTIONS: &[&str] = &["compose:menu", "numpad:mac"];

const HELP: &str = "\
nfua-input-guard: event-driven X11 mouse acceleration & keyboard layout guard for NFUA OS.

    nfua-input-guard                 run event-driven daemon (blocks until X server exits or SIGTERM)
    nfua-input-guard --once          apply mouse & keyboard guards once and exit
    nfua-input-guard --status        print JSON daemon status & active config (read-only)
    nfua-input-guard --reload        send SIGUSR1 to running guard to re-read mouse-flat-guard.conf
    nfua-input-guard --stop | --quit send SIGTERM to stop the running guard
    nfua-input-guard --help          show this help";

// ---------------------------------------------------------------------------
// Paths & Single-Instance Lock / Compat PID File
// ---------------------------------------------------------------------------

pub fn config_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_INPUT_GUARD_CONF") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::xdg_base(XdgKind::Config).join("mouse-flat-guard.conf")
}

pub fn lock_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_INPUT_GUARD_LOCK") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::runtime_dir().join("nfua-input-guard.lock")
}

pub fn compat_pid_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_MOUSE_FLAT_GUARD_PID") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::runtime_dir().join("mouse-flat-guard.pid")
}

fn kbd_log_path() -> PathBuf {
    paths::xdg_base(XdgKind::Cache).join("keyboard-layout-guard.log")
}

fn verify_owned_regular_file(file: &File) -> std::io::Result<fs::Metadata> {
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    // SAFETY: `getuid(2)` is always safe and cannot fail.
    let uid = unsafe { libc::getuid() };
    if meta.uid() != uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "file not owned by current user",
        ));
    }
    Ok(meta)
}

fn append_kbd_log_at(path: &Path, msg: &str) {
    ensure_parent(path);
    let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
    else {
        return;
    };
    let Ok(meta) = verify_owned_regular_file(&f) else {
        return;
    };
    let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
    if meta.len() >= MAX_KBD_LOG_BYTES {
        let _ = f.set_len(0);
    }
    let _ = writeln!(f, "{} {msg}", format_local_datetime());
}

fn append_kbd_log(msg: &str) {
    append_kbd_log_at(&kbd_log_path(), msg);
}

/// Exclusive non-blocking `flock` instance guard.
pub struct FlockGuard {
    _file: File,
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        // SAFETY: Valid owned file descriptor; explicitly unlock before closing.
        unsafe {
            libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Try to acquire an exclusive non-blocking `flock` on `path` and record the current PID.
/// Returns `Ok(Some(guard))` when acquired, `Ok(None)` when another process already holds it.
pub fn acquire_lock_at(path: &Path) -> std::io::Result<Option<FlockGuard>> {
    ensure_parent(path);
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    verify_owned_regular_file(&file)?;
    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    // SAFETY: Valid open file descriptor passed to non-blocking `flock(2)`.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK)
            || err.raw_os_error() == Some(libc::EAGAIN)
        {
            return Ok(None);
        }
        return Err(err);
    }
    let _ = file.set_len(0);
    let _ = file.seek(SeekFrom::Start(0));
    let _ = writeln!(file, "{}", std::process::id());
    let _ = file.flush();
    Ok(Some(FlockGuard { _file: file }))
}

fn read_pid_from_open_file(file: &mut File) -> Option<u32> {
    let mut buf = Vec::new();
    let _ = file.seek(SeekFrom::Start(0));
    file.take(MAX_PID_FILE_BYTES).read_to_end(&mut buf).ok()?;
    let text = std::str::from_utf8(&buf).ok()?;
    let pid: u32 = text.split_whitespace().next()?.parse().ok()?;
    if pid > 0 && proc_alive(pid) {
        Some(pid)
    } else {
        None
    }
}

/// Read the PID recorded in a lock or PID file if it is an owned regular file and the process is alive.
pub fn read_live_pid(path: &Path) -> Option<u32> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    verify_owned_regular_file(&file).ok()?;
    read_pid_from_open_file(&mut file)
}

/// Check whether a lock file is currently held by another process and return its PID if alive.
/// Never trusts `pid_p` unless `lock_p` is actively locked by another process.
pub fn running_instance_pid(lock_p: &Path, pid_p: &Path) -> Option<u32> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(lock_p)
        .ok()?;
    verify_owned_regular_file(&file).ok()?;
    // SAFETY: Probe non-blocking flock; release immediately if we got it.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
        return None;
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() != Some(libc::EWOULDBLOCK) && err.raw_os_error() != Some(libc::EAGAIN) {
        return None;
    }
    read_pid_from_open_file(&mut file).or_else(|| read_live_pid(pid_p))
}

/// Verify that a `/proc/<pid>/cmdline` buffer belongs to `nfua-input-guard`
/// (direct `nfua-input-guard` / `nfua-input-guard-rs` binary, or multicall
/// `nfua-shell-bin nfua-input-guard` / `nfua-input-guard-rs`).
pub fn cmdline_is_input_guard(raw: &[u8]) -> bool {
    let mut args = raw.split(|&b| b == 0).filter(|a| !a.is_empty());
    let Some(arg0) = args.next() else {
        return false;
    };
    let base0 = arg0.rsplit(|&b| b == b'/').next().unwrap_or(arg0);
    if base0 == b"nfua-input-guard" || base0 == b"nfua-input-guard-rs" {
        return true;
    }
    if base0 == b"nfua-shell-bin" {
        if let Some(arg1) = args.next() {
            return arg1 == b"nfua-input-guard" || arg1 == b"nfua-input-guard-rs";
        }
    }
    false
}

/// Check `/proc/<pid>/cmdline` to confirm `pid` is actually an `nfua-input-guard` process.
pub fn pid_is_input_guard(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    cmdline_is_input_guard(&raw)
}

/// Send `sig` to `pid` ONLY after pinning it with `pidfd_open(2)` and confirming
/// `/proc/<pid>/cmdline` matches `nfua-input-guard`, eliminating recycled-PID kills.
/// Falls back to verified `kill(2)` only when the kernel returns `ENOSYS`.
pub fn signal_verified_input_guard(pid: u32, sig: libc::c_int) -> std::io::Result<()> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid pid",
        ));
    }
    // SAFETY: Linux `pidfd_open(pid, 0)` returns an O_CLOEXEC fd pinning this exact process.
    let raw_pidfd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
    if raw_pidfd >= 0 {
        // SAFETY: `raw_pidfd` is a newly opened owned file descriptor from `pidfd_open`.
        let pidfd = unsafe { OwnedFd::from_raw_fd(raw_pidfd as libc::c_int) };
        // Verify process identity AFTER pinning the pidfd so a recycled PID can never be signaled.
        if !pid_is_input_guard(pid) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "target pid is not nfua-input-guard",
            ));
        }
        // SAFETY: Valid pidfd with null siginfo pointer per `pidfd_send_signal(2)`.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                pidfd.as_raw_fd(),
                sig,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ENOSYS) {
            return Err(err);
        }
    } else {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ENOSYS) {
            return Err(err);
        }
    }

    // Kernel lacks pidfd_open / pidfd_send_signal (ENOSYS): verify cmdline and use kill(2).
    if !pid_is_input_guard(pid) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "target pid is not nfua-input-guard",
        ));
    }
    // SAFETY: Verified live nfua-input-guard PID belonging to this user.
    let rc = unsafe { libc::kill(pid as libc::pid_t, sig) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Writes `$XDG_RUNTIME_DIR/mouse-flat-guard.pid` atomically via a unique `O_EXCL | O_NOFOLLOW`
/// `0o600` temp file and removes it on drop ONLY if it still contains our PID.
pub struct PidFileGuard {
    path: PathBuf,
    pid: u32,
}

impl PidFileGuard {
    pub fn write(path: PathBuf, pid: u32) -> std::io::Result<Self> {
        ensure_parent(&path);
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("mouse-flat-guard.pid");

        let mut created: Option<(PathBuf, File)> = None;
        for _ in 0..32 {
            let seq = PID_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&tmp)
            {
                Ok(f) => {
                    created = Some((tmp, f));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        let (tmp, mut file) = created.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "could not allocate unique temp pidfile",
            )
        })?;
        let write_res = writeln!(file, "{pid}").and_then(|()| file.flush());
        drop(file);
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(Self { path, pid })
    }
}

impl Drop for PidFileGuard {
    fn drop(&mut self) {
        if let Ok(f) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(&self.path)
        {
            if verify_owned_regular_file(&f).is_ok() {
                let mut buf = Vec::new();
                if f.take(MAX_PID_FILE_BYTES).read_to_end(&mut buf).is_ok() {
                    if let Ok(text) = std::str::from_utf8(&buf) {
                        if text.trim().parse::<u32>().ok() == Some(self.pid) {
                            let _ = fs::remove_file(&self.path);
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Config Parsing (`~/.config/mouse-flat-guard.conf`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccelProfile {
    /// Perfectly flat 1:1 mouse (`0 1 0`).
    Flat,
    /// Adaptive acceleration (`1 0 0`).
    Adaptive,
}

impl AccelProfile {
    pub fn as_conf_str(self) -> &'static str {
        match self {
            Self::Flat => "0 1 0",
            Self::Adaptive => "1 0 0",
        }
    }

    /// Return the 2- or 3-byte `libinput Accel Profile Enabled` array matching the device's
    /// property length (older libinput exposes `[adaptive, flat]`, newer adds `custom`).
    pub fn bytes_for_len(self, prop_len: usize) -> Vec<u8> {
        let full = match self {
            Self::Flat => [0u8, 1u8, 0u8],
            Self::Adaptive => [1u8, 0u8, 0u8],
        };
        let n = prop_len.clamp(2, full.len());
        full[..n].to_vec()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MouseGuardConfig {
    pub profile: AccelProfile,
    pub speed: f32,
}

impl Default for MouseGuardConfig {
    fn default() -> Self {
        Self {
            profile: AccelProfile::Flat,
            speed: 0.0,
        }
    }
}

/// Parse `~/.config/mouse-flat-guard.conf` text with strict fallback to flat `0 1 0` + `0.0`
/// on missing, malformed, non-finite, or out-of-range values.
pub fn parse_mouse_guard_conf(text: &str) -> MouseGuardConfig {
    let mut cfg = MouseGuardConfig::default();
    let mut saw_profile = false;
    let mut saw_speed = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !saw_profile {
            if let Some(val) = line.strip_prefix("profile=") {
                saw_profile = true;
                let v = val.trim();
                cfg.profile = match v {
                    "1 0 0" => AccelProfile::Adaptive,
                    "0 1 0" => AccelProfile::Flat,
                    _ => AccelProfile::Flat,
                };
                continue;
            }
        }
        if !saw_speed {
            if let Some(val) = line.strip_prefix("speed=") {
                saw_speed = true;
                let v = val.trim();
                if let Ok(parsed) = v.parse::<f64>() {
                    if parsed.is_finite() && (-1.0..=1.0).contains(&parsed) {
                        let norm = if parsed == 0.0 { 0.0 } else { parsed };
                        cfg.speed = norm as f32;
                    }
                }
            }
        }
    }
    cfg
}

/// Read and parse `mouse-flat-guard.conf` from disk safely:
/// opens with `O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC`, verifies `fstat` `is_file()`,
/// bounds reads to `<= 64 KiB`, and returns flat defaults on FIFOs, symlinks, oversize/truncated,
/// or unreadable files.
pub fn load_mouse_guard_conf(path: &Path) -> MouseGuardConfig {
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    else {
        return MouseGuardConfig::default();
    };
    let Ok(meta) = file.metadata() else {
        return MouseGuardConfig::default();
    };
    if !meta.file_type().is_file() || meta.len() > MAX_CONF_BYTES {
        return MouseGuardConfig::default();
    }
    let mut buf = Vec::new();
    if file.take(MAX_CONF_BYTES + 1).read_to_end(&mut buf).is_err() {
        return MouseGuardConfig::default();
    }
    if buf.len() as u64 > MAX_CONF_BYTES {
        return MouseGuardConfig::default();
    }
    let Ok(text) = String::from_utf8(buf) else {
        return MouseGuardConfig::default();
    };
    parse_mouse_guard_conf(&text)
}

// ---------------------------------------------------------------------------
// XKB Drift Detection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct XkbRulesNames {
    pub rules: String,
    pub model: String,
    pub layout: String,
    pub variant: String,
    pub options: String,
}

/// Parse the X11 root window `_XKB_RULES_NAMES` property (`rules\0model\0layout\0variant\0options\0`).
pub fn parse_xkb_rules_names(raw: &[u8]) -> XkbRulesNames {
    let mut parts = raw
        .split(|&b| b == 0)
        .map(|s| String::from_utf8_lossy(s).trim().to_string());
    XkbRulesNames {
        rules: parts.next().unwrap_or_default(),
        model: parts.next().unwrap_or_default(),
        layout: parts.next().unwrap_or_default(),
        variant: parts.next().unwrap_or_default(),
        options: parts.next().unwrap_or_default(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XkbDrift {
    pub layout_or_options_drifted: bool,
    pub numlock_drifted: bool,
    pub summary: String,
}

impl XkbDrift {
    pub fn any(&self) -> bool {
        self.layout_or_options_drifted || self.numlock_drifted
    }
}

/// Compare current XKB `_XKB_RULES_NAMES` + NumLock state against NFUA OS requirements:
/// layout `us,ua`, options containing exact tokens `compose:menu` and `numpad:mac`, and NumLock ON.
pub fn detect_xkb_drift(rules: &XkbRulesNames, numlock_on: bool) -> XkbDrift {
    let layout_ok = rules.layout.trim() == REQUIRED_LAYOUT;
    let opt_tokens: Vec<&str> = rules
        .options
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let missing_opts: Vec<&str> = REQUIRED_OPTIONS
        .iter()
        .copied()
        .filter(|req| !opt_tokens.contains(req))
        .collect();

    let layout_or_options_drifted = !layout_ok || !missing_opts.is_empty();
    let numlock_drifted = !numlock_on;

    let mut reasons = Vec::new();
    if !layout_ok {
        reasons.push(format!("layout=\"{}\"", rules.layout));
    }
    if !missing_opts.is_empty() {
        reasons.push(format!("missing_options=[{}]", missing_opts.join(",")));
    }
    if numlock_drifted {
        reasons.push("numlock=\"off\"".to_string());
    }

    XkbDrift {
        layout_or_options_drifted,
        numlock_drifted,
        summary: reasons.join(" "),
    }
}

// ---------------------------------------------------------------------------
// Deterministic Trailing-Edge Debounce State Machine (300 ms, capped 1500 ms)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DebounceState {
    first_event: Option<Instant>,
    deadline: Option<Instant>,
    needs_mouse: bool,
    needs_kbd: bool,
    window: Duration,
    max_wait: Duration,
}

impl DebounceState {
    pub fn new(window: Duration, max_wait: Duration) -> Self {
        Self {
            first_event: None,
            deadline: None,
            needs_mouse: false,
            needs_kbd: false,
            window,
            max_wait,
        }
    }

    /// Schedule mouse and/or keyboard re-check, coalescing bursts up to `max_wait`.
    pub fn schedule(&mut self, now: Instant, mouse: bool, kbd: bool) {
        if !mouse && !kbd {
            return;
        }
        let first = *self.first_event.get_or_insert(now);
        let cap = first + self.max_wait;
        let next = (now + self.window).min(cap);
        self.deadline = Some(next);
        self.needs_mouse |= mouse;
        self.needs_kbd |= kbd;
    }

    /// Clear any pending debounced work (e.g. after an immediate `SIGUSR1` apply).
    pub fn clear(&mut self) {
        self.first_event = None;
        self.deadline = None;
        self.needs_mouse = false;
        self.needs_kbd = false;
    }

    /// Return `poll(2)` timeout in ms: `-1` when idle (zero polling), else remaining ms.
    pub fn poll_timeout_ms(&self, now: Instant) -> i32 {
        let Some(dl) = self.deadline else {
            return -1;
        };
        if now >= dl {
            return 0;
        }
        let rem = dl.saturating_duration_since(now);
        rem.as_millis().clamp(1, i32::MAX as u128) as i32
    }

    /// If the debounce deadline has expired, consume and return `(do_mouse, do_kbd)`.
    pub fn take_if_due(&mut self, now: Instant) -> Option<(bool, bool)> {
        let dl = self.deadline?;
        if now < dl {
            return None;
        }
        let out = (self.needs_mouse, self.needs_kbd);
        self.clear();
        Some(out)
    }
}

impl Default for DebounceState {
    fn default() -> Self {
        Self::new(
            Duration::from_millis(DEBOUNCE_MS),
            Duration::from_millis(MAX_DEBOUNCE_WAIT_MS),
        )
    }
}

/// Exponential backoff state for persistent unresolved keyboard drift so a broken XKB setup
/// or competing daemon cannot trigger a continuous subprocess fork storm.
#[derive(Debug, Clone)]
pub struct DriftBackoff {
    consecutive_failures: u32,
    retry_after: Option<Instant>,
    initial: Duration,
    max: Duration,
}

impl DriftBackoff {
    pub fn new(initial: Duration, max: Duration) -> Self {
        Self {
            consecutive_failures: 0,
            retry_after: None,
            initial,
            max,
        }
    }

    pub fn is_backing_off(&self, now: Instant) -> bool {
        self.retry_after.is_some_and(|until| now < until)
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.retry_after = None;
    }

    pub fn record_failure(&mut self, now: Instant) -> Duration {
        let shift = self.consecutive_failures.min(16);
        let mult = 1u64 << shift;
        let delay_ms = (self.initial.as_millis() as u64)
            .saturating_mul(mult)
            .min(self.max.as_millis() as u64);
        let delay = Duration::from_millis(delay_ms);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.retry_after = Some(now + delay);
        delay
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

impl Default for DriftBackoff {
    fn default() -> Self {
        Self::new(
            Duration::from_millis(KBD_BACKOFF_INITIAL_MS),
            Duration::from_millis(KBD_BACKOFF_MAX_MS),
        )
    }
}

/// Returns true if the current `libinput Accel Speed` float needs repair (including `NaN`/`±inf`).
pub fn accel_speed_needs_update(cur: f32, desired: f32) -> bool {
    !cur.is_finite() || (cur - desired).abs() > 1e-5
}

// ---------------------------------------------------------------------------
// X11 / XI2 / XKB Live Enforcement
// ---------------------------------------------------------------------------

struct XAtoms {
    accel_profile: Atom,
    accel_speed: Atom,
    float_type: Atom,
    xkb_rules_names: Atom,
}

fn intern_atoms(conn: &RustConnection) -> Result<XAtoms, String> {
    let c1 = conn
        .intern_atom(false, b"libinput Accel Profile Enabled")
        .map_err(|e| format!("intern profile atom: {e}"))?;
    let c2 = conn
        .intern_atom(false, b"libinput Accel Speed")
        .map_err(|e| format!("intern speed atom: {e}"))?;
    let c3 = conn
        .intern_atom(false, b"FLOAT")
        .map_err(|e| format!("intern FLOAT atom: {e}"))?;
    let c4 = conn
        .intern_atom(false, b"_XKB_RULES_NAMES")
        .map_err(|e| format!("intern _XKB_RULES_NAMES atom: {e}"))?;
    Ok(XAtoms {
        accel_profile: c1.reply().map_err(|e| format!("reply profile atom: {e}"))?.atom,
        accel_speed: c2.reply().map_err(|e| format!("reply speed atom: {e}"))?.atom,
        float_type: c3.reply().map_err(|e| format!("reply FLOAT atom: {e}"))?.atom,
        xkb_rules_names: c4.reply().map_err(|e| format!("reply _XKB_RULES_NAMES: {e}"))?.atom,
    })
}

/// Apply `MouseGuardConfig` directly via XInput2 properties (zero `xinput`/`xset` forks).
/// Only writes properties when the live value differs, preventing feedback loops.
fn apply_mouse_guard(conn: &RustConnection, atoms: &XAtoms, cfg: MouseGuardConfig) {
    if cfg.profile == AccelProfile::Flat {
        // Equivalent to `xset m 1 0` (disable core X11 pointer acceleration).
        let _ = conn.change_pointer_control(1, 1, 0, true, true);
    }

    let Ok(cookie) = conn.xinput_xi_query_device(XI_ALL_DEVICES) else {
        return;
    };
    let Ok(reply) = cookie.reply() else {
        return;
    };

    for dev in &reply.infos {
        if dev.type_ != DeviceType::SLAVE_POINTER {
            continue;
        }
        // 1. Check & enforce `libinput Accel Speed` (FLOAT / 32-bit IEEE 754)
        let has_libinput_speed = if let Ok(c) = conn.xinput_xi_get_property(
            dev.deviceid,
            false,
            atoms.accel_speed,
            atoms.float_type,
            0,
            1,
        ) {
            if let Ok(prop) = c.reply() {
                if let Some(items) = prop.items.as_data32() {
                    if let Some(&bits) = items.first() {
                        let cur = f32::from_bits(bits);
                        if accel_speed_needs_update(cur, cfg.speed) {
                            let _ = conn.xinput_xi_change_property(
                                dev.deviceid,
                                PropMode::REPLACE,
                                atoms.accel_speed,
                                atoms.float_type,
                                1,
                                &xinput::XIChangePropertyAux::Data32(vec![cfg.speed.to_bits()]),
                            );
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        if !has_libinput_speed {
            continue;
        }

        // 2. Check & enforce `libinput Accel Profile Enabled` (8-bit INTEGER array)
        if let Ok(c) = conn.xinput_xi_get_property(
            dev.deviceid,
            false,
            atoms.accel_profile,
            AtomEnum::INTEGER.into(),
            0,
            8,
        ) {
            if let Ok(prop) = c.reply() {
                if let Some(cur_bytes) = prop.items.as_data8() {
                    if cur_bytes.len() >= 2 {
                        let want = cfg.profile.bytes_for_len(cur_bytes.len());
                        if cur_bytes != want.as_slice() {
                            let num_items = want.len() as u32;
                            let _ = conn.xinput_xi_change_property(
                                dev.deviceid,
                                PropMode::REPLACE,
                                atoms.accel_profile,
                                AtomEnum::INTEGER.into(),
                                num_items,
                                &xinput::XIChangePropertyAux::Data8(want),
                            );
                        }
                    }
                }
            }
        }
    }
    let _ = conn.flush();
}

/// Resolve which real X11 modifier bit (`Mod1`..`Mod5`, etc.) is bound to `XK_Num_Lock`
/// from core keyboard and modifier mappings, falling back to `ModMask::M2` if unmapped.
pub fn resolve_numlock_mod_mask(
    min_keycode: u8,
    keysyms_per_keycode: u8,
    keysyms: &[u32],
    keycodes_per_modifier: u8,
    mod_keycodes: &[u8],
) -> ModMask {
    let kpk = keysyms_per_keycode as usize;
    let kpm = keycodes_per_modifier as usize;
    if kpk == 0 || kpm == 0 {
        return ModMask::M2;
    }
    const MOD_MASKS: [ModMask; 8] = [
        ModMask::SHIFT,
        ModMask::LOCK,
        ModMask::CONTROL,
        ModMask::M1,
        ModMask::M2,
        ModMask::M3,
        ModMask::M4,
        ModMask::M5,
    ];
    for (slot, &mask) in MOD_MASKS.iter().enumerate() {
        let start = slot.saturating_mul(kpm);
        let end = start.saturating_add(kpm).min(mod_keycodes.len());
        if start >= end {
            break;
        }
        for &kc in &mod_keycodes[start..end] {
            if kc == 0 || kc < min_keycode {
                continue;
            }
            let idx = (kc - min_keycode) as usize;
            let ks_start = idx.saturating_mul(kpk);
            let ks_end = ks_start.saturating_add(kpk).min(keysyms.len());
            if ks_start < ks_end && keysyms[ks_start..ks_end].contains(&XK_NUM_LOCK) {
                return mask;
            }
        }
    }
    ModMask::M2
}

fn query_numlock_mod_mask(conn: &RustConnection) -> ModMask {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    if max_kc < min_kc {
        return ModMask::M2;
    }
    let count = max_kc - min_kc + 1;
    let Ok(km_cookie) = conn.get_keyboard_mapping(min_kc, count) else {
        return ModMask::M2;
    };
    let Ok(mm_cookie) = conn.get_modifier_mapping() else {
        return ModMask::M2;
    };
    let Ok(km) = km_cookie.reply() else {
        return ModMask::M2;
    };
    let Ok(mm) = mm_cookie.reply() else {
        return ModMask::M2;
    };
    resolve_numlock_mod_mask(
        min_kc,
        km.keysyms_per_keycode,
        &km.keysyms,
        mm.keycodes_per_modifier(),
        &mm.keycodes,
    )
}

fn lock_numlock_xkb(conn: &RustConnection, numlock_mask: ModMask) {
    let _ = conn.xkb_latch_lock_state(
        USE_CORE_KEYBOARD,
        numlock_mask,
        numlock_mask,
        false,
        0u8.into(),
        ModMask::default(),
        false,
        0,
    );
    let _ = conn.flush();
}

fn query_xkb_state(conn: &RustConnection, root: u32, atoms: &XAtoms) -> Option<(XkbRulesNames, bool, ModMask)> {
    let prop = conn
        .get_property(false, root, atoms.xkb_rules_names, AtomEnum::STRING, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    let rules = parse_xkb_rules_names(&prop.value);
    let numlock_mask = query_numlock_mod_mask(conn);
    let state = conn.xkb_get_state(USE_CORE_KEYBOARD).ok()?.reply().ok()?;
    let numlock_on = state.locked_mods.contains(numlock_mask);
    Some((rules, numlock_on, numlock_mask))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmdOutcome {
    Success,
    Failed(Option<i32>),
    TimedOut,
    SpawnFailed,
}

/// Run a helper subprocess with a strict wall-clock timeout, killing and reaping it if it hangs.
pub fn run_cmd_with_timeout(prog: &OsStr, args: &[&str], timeout: Duration) -> CmdOutcome {
    let mut child = match Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return CmdOutcome::SpawnFailed,
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    CmdOutcome::Success
                } else {
                    CmdOutcome::Failed(status.code())
                };
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return CmdOutcome::TimedOut;
                }
                let rem = deadline.saturating_duration_since(now);
                std::thread::sleep(rem.min(Duration::from_millis(15)));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return CmdOutcome::Failed(None);
            }
        }
    }
}

/// Verify `path` is a non-symlink regular executable file owned by the current user (or root)
/// and not group- or world-writable (`mode & 0o022 == 0`).
pub fn is_safe_setup_script(path: &Path) -> bool {
    // SAFETY: `getuid(2)` is always safe and cannot fail.
    let uid = unsafe { libc::getuid() };
    let check_meta = |m: &fs::Metadata| {
        let mode = m.permissions().mode();
        m.file_type().is_file()
            && (m.uid() == uid || m.uid() == 0)
            && (mode & 0o022) == 0
            && (mode & 0o111) != 0
    };
    let Ok(sym) = fs::symlink_metadata(path) else {
        return false;
    };
    if !check_meta(&sym) {
        return false;
    }
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    check_meta(&meta) && sym.dev() == meta.dev() && sym.ino() == meta.ino()
}

/// Check keyboard layout/options/NumLock and re-apply ONLY when drifted.
/// Verifies effective XKB state afterwards and applies exponential backoff if drift persists.
fn apply_keyboard_guard(
    conn: &RustConnection,
    root: u32,
    atoms: &XAtoms,
    backoff: &mut DriftBackoff,
    force: bool,
) {
    let Some((rules, numlock_on, numlock_mask)) = query_xkb_state(conn, root, atoms) else {
        return;
    };
    let drift = detect_xkb_drift(&rules, numlock_on);
    if !drift.any() {
        backoff.record_success();
        return;
    }

    let now = Instant::now();
    if !force && backoff.is_backing_off(now) {
        return;
    }

    let mut helper_timed_out = false;
    if drift.layout_or_options_drifted {
        let setup_script = paths::home_dir().join(".local/bin/xfce-keyboard-setup");
        if is_safe_setup_script(&setup_script) {
            if run_cmd_with_timeout(setup_script.as_os_str(), &[], HELPER_TIMEOUT)
                == CmdOutcome::TimedOut
            {
                helper_timed_out = true;
            }
        } else {
            if let Some(setxkbmap_exe) = which_exe("setxkbmap") {
                if run_cmd_with_timeout(
                    setxkbmap_exe.as_os_str(),
                    &[
                        "-model",
                        "pc105",
                        "-layout",
                        REQUIRED_LAYOUT,
                        "-option",
                        "",
                        "-option",
                        "caps:menu",
                        "-option",
                        "compose:menu",
                        "-option",
                        "numpad:mac",
                    ],
                    HELPER_TIMEOUT,
                ) == CmdOutcome::TimedOut
                {
                    helper_timed_out = true;
                }
            }
            if let Some(xset_exe) = which_exe("xset") {
                if run_cmd_with_timeout(xset_exe.as_os_str(), &["r", "rate", "250", "40"], HELPER_TIMEOUT)
                    == CmdOutcome::TimedOut
                {
                    helper_timed_out = true;
                }
            }
            if let Some(kb_exe) = which_exe("nfua-keybinder") {
                if run_cmd_with_timeout(kb_exe.as_os_str(), &["--apply-remaps"], HELPER_TIMEOUT)
                    == CmdOutcome::TimedOut
                {
                    helper_timed_out = true;
                }
            }
        }
        let fresh_mask = query_numlock_mod_mask(conn);
        lock_numlock_xkb(conn, fresh_mask);
    } else if drift.numlock_drifted {
        lock_numlock_xkb(conn, numlock_mask);
    }

    // Verify effective XKB state after repair and back off exponentially if drift persists.
    let still_drifted = query_xkb_state(conn, root, atoms)
        .map(|(after_rules, after_numlock, _)| detect_xkb_drift(&after_rules, after_numlock).any())
        .unwrap_or(true);

    if still_drifted || helper_timed_out {
        let delay = backoff.record_failure(Instant::now());
        append_kbd_log(&format!(
            "keyboard drift ({}): unresolved (timeout={helper_timed_out}); backing off {}ms",
            drift.summary,
            delay.as_millis()
        ));
    } else {
        backoff.record_success();
        if drift.layout_or_options_drifted {
            append_kbd_log(&format!("keyboard drift ({}): restored", drift.summary));
        } else {
            append_kbd_log("numlock was off: locked again");
        }
    }
}

fn setup_x11_subscriptions(conn: &RustConnection, root: u32) -> Result<XAtoms, String> {
    let atoms = intern_atoms(conn)?;

    // Subscribe to root _XKB_RULES_NAMES changes
    let _ = conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    );

    // Negotiate XInput2 and subscribe to HierarchyChanged + PropertyEvent on all devices
    if let Ok(c) = conn.xinput_xi_query_version(2, 2) {
        let _ = c.reply();
        let mask = XIEventMask::HIERARCHY | XIEventMask::PROPERTY;
        let _ = conn.xinput_xi_select_events(
            root,
            &[xinput::EventMask {
                deviceid: XI_ALL_DEVICES,
                mask: vec![mask],
            }],
        );
    }

    // Negotiate XKB and subscribe to NewKeyboard / Map / State (Mod2 lock) events
    if let Ok(c) = conn.xkb_use_extension(1, 0) {
        if c.reply().map(|r| r.supported).unwrap_or(false) {
            let nkn = xkb::NKNDetail::KEYCODES | xkb::NKNDetail::DEVICE_ID;
            let aux = xkb::SelectEventsAux::new()
                .new_keyboard_notify(xkb::SelectEventsAuxNewKeyboardNotify {
                    affect_new_keyboard: nkn,
                    new_keyboard_details: nkn,
                })
                .state_notify(xkb::SelectEventsAuxStateNotify {
                    affect_state: xkb::StatePart::MODIFIER_LOCK,
                    state_details: xkb::StatePart::MODIFIER_LOCK,
                });
            let map_parts = xkb::MapPart::KEY_SYMS | xkb::MapPart::MODIFIER_MAP;
            let _ = conn.xkb_select_events(
                USE_CORE_KEYBOARD,
                xkb::EventType::default(),
                xkb::EventType::MAP_NOTIFY,
                map_parts,
                map_parts,
                &aux,
            );
        }
    }

    conn.flush().map_err(|e| format!("x11 flush: {e}"))?;
    Ok(atoms)
}

fn run_once() -> ExitCode {
    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP_NAME}: cannot connect to X11 display: {e}");
            return ExitCode::from(1);
        }
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        eprintln!("{APP_NAME}: invalid X11 screen index {screen_num}");
        return ExitCode::from(1);
    };
    let root = screen.root;
    let atoms = match intern_atoms(&conn) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{APP_NAME}: {e}");
            return ExitCode::from(1);
        }
    };
    if let Ok(c) = conn.xinput_xi_query_version(2, 2) {
        let _ = c.reply();
    }
    if let Ok(c) = conn.xkb_use_extension(1, 0) {
        let _ = c.reply();
    }
    let cfg = load_mouse_guard_conf(&config_path());
    let mut kbd_backoff = DriftBackoff::default();
    apply_mouse_guard(&conn, &atoms, cfg);
    apply_keyboard_guard(&conn, root, &atoms, &mut kbd_backoff, true);
    ExitCode::SUCCESS
}

fn run_daemon() -> ExitCode {
    let lock_p = lock_path();
    let _lock = match acquire_lock_at(&lock_p) {
        Ok(Some(g)) => g,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{APP_NAME}: lock error ({}): {e}", lock_p.display());
            return ExitCode::from(1);
        }
    };

    let (conn, screen_num) = match RustConnection::connect(None) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{APP_NAME}: cannot connect to X11 display: {e}");
            return ExitCode::from(1);
        }
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        eprintln!("{APP_NAME}: invalid X11 screen index {screen_num}");
        return ExitCode::from(1);
    };
    let root = screen.root;
    let atoms = match setup_x11_subscriptions(&conn, root) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{APP_NAME}: {e}");
            return ExitCode::from(1);
        }
    };

    let sig = match SignalPipe::install(true) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{APP_NAME}: failed to install signal handlers: {e}");
            return ExitCode::from(1);
        }
    };

    let _pid_guard = PidFileGuard::write(compat_pid_path(), std::process::id()).ok();
    let conf_p = config_path();

    // Enforce immediately on startup
    let mut cfg = load_mouse_guard_conf(&conf_p);
    let mut kbd_backoff = DriftBackoff::default();
    apply_mouse_guard(&conn, &atoms, cfg);
    apply_keyboard_guard(&conn, root, &atoms, &mut kbd_backoff, true);

    let x11_fd = conn.stream().as_raw_fd();
    let sig_fd = sig.raw_fd();
    let mut debounce = DebounceState::default();

    loop {
        // 1. Drain all queued X11 events (exits 0 cleanly if X server disconnected)
        let mut x11_gone = false;
        loop {
            match conn.poll_for_event() {
                Ok(Some(ev)) => {
                    let now = Instant::now();
                    match ev {
                        Event::XinputHierarchy(_) => {
                            debounce.schedule(now, true, true);
                        }
                        Event::XinputProperty(pe) => {
                            if pe.property == atoms.accel_profile
                                || pe.property == atoms.accel_speed
                            {
                                debounce.schedule(now, true, false);
                            }
                        }
                        Event::PropertyNotify(pe) => {
                            if pe.window == root && pe.atom == atoms.xkb_rules_names {
                                debounce.schedule(now, false, true);
                            }
                        }
                        Event::XkbNewKeyboardNotify(_)
                        | Event::XkbMapNotify(_)
                        | Event::XkbStateNotify(_) => {
                            debounce.schedule(now, false, true);
                        }
                        _ => {}
                    }
                }
                Ok(None) => break,
                Err(ConnectionError::IoError(_))
                | Err(ConnectionError::UnknownError)
                | Err(ConnectionError::InsufficientMemory) => {
                    x11_gone = true;
                    break;
                }
                Err(_) => break,
            }
        }
        if x11_gone || sig.terminated() {
            break;
        }

        // 2. Immediate reload on SIGUSR1 (sent by nfua-settings Mouse Properties)
        if sig.take_usr1() {
            cfg = load_mouse_guard_conf(&conf_p);
            debounce.clear();
            kbd_backoff.record_success();
            apply_mouse_guard(&conn, &atoms, cfg);
            apply_keyboard_guard(&conn, root, &atoms, &mut kbd_backoff, true);
        }

        // 3. Fire debounced enforcement if due
        if let Some((do_mouse, do_kbd)) = debounce.take_if_due(Instant::now()) {
            if do_mouse {
                cfg = load_mouse_guard_conf(&conf_p);
                apply_mouse_guard(&conn, &atoms, cfg);
            }
            if do_kbd {
                apply_keyboard_guard(&conn, root, &atoms, &mut kbd_backoff, false);
            }
        }

        if sig.terminated() {
            break;
        }

        // 4. Block in poll(2) until X11 event, signal, or debounce deadline (-1 when idle!)
        let timeout_ms = debounce.poll_timeout_ms(Instant::now());
        let mut pfds = [
            libc::pollfd {
                fd: x11_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sig_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: Valid 2-element `pollfd` array.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            eprintln!("{APP_NAME}: poll error: {err}");
            break;
        }
        if rc > 0 {
            if pfds[1].revents & libc::POLLIN != 0 {
                sig.drain();
            }
            if pfds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                // X server socket closed: exit cleanly with zero reconnect loop.
                break;
            }
            if pfds[1].revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
                break;
            }
        }
    }

    ExitCode::SUCCESS
}

fn print_status() -> ExitCode {
    let lock_p = lock_path();
    let pid_p = compat_pid_path();
    let conf_p = config_path();
    let pid = running_instance_pid(&lock_p, &pid_p);
    let cfg = load_mouse_guard_conf(&conf_p);
    let out = json!({
        "app": APP_NAME,
        "running": pid.is_some(),
        "pid": pid,
        "config": conf_p.display().to_string(),
        "lock": lock_p.display().to_string(),
        "compat_pidfile": pid_p.display().to_string(),
        "profile": cfg.profile.as_conf_str(),
        "speed": format!("{:.6}", cfg.speed),
        "debounce_ms": DEBOUNCE_MS,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".into())
    );
    ExitCode::SUCCESS
}

fn signal_running(sig: libc::c_int, verb: &str) -> ExitCode {
    let lock_p = lock_path();
    let pid_p = compat_pid_path();
    // Only trust a PID while the exclusive flock is actively held by the running instance.
    let Some(pid) = running_instance_pid(&lock_p, &pid_p) else {
        println!("{APP_NAME}: not running");
        return ExitCode::SUCCESS;
    };
    match signal_verified_input_guard(pid, sig) {
        Ok(()) => {
            println!("{APP_NAME}: sent {verb} to pid {pid}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{APP_NAME}: failed to signal pid {pid}: {e}");
            ExitCode::from(1)
        }
    }
}

pub fn __nfua_applet_main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{APP_NAME} {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--status") {
        return print_status();
    }
    if args.iter().any(|a| a == "--reload") {
        return signal_running(libc::SIGUSR1, "SIGUSR1");
    }
    if args.iter().any(|a| a == "--stop" || a == "--quit") {
        return signal_running(libc::SIGTERM, "SIGTERM");
    }
    if args.iter().any(|a| a == "--once") {
        return run_once();
    }
    run_daemon()
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_mouse_guard_conf_valid_values() {
        let flat = parse_mouse_guard_conf(
            "# written by nfua-settings\nprofile=0 1 0\nspeed=0.000000\n",
        );
        assert_eq!(flat.profile, AccelProfile::Flat);
        assert_eq!(flat.speed, 0.0);

        let adaptive = parse_mouse_guard_conf(
            "  # comment\n\nprofile=1 0 0\nspeed=-0.400000\n",
        );
        assert_eq!(adaptive.profile, AccelProfile::Adaptive);
        assert!((adaptive.speed - (-0.4)).abs() < 1e-6);

        let edge_neg = parse_mouse_guard_conf("profile=0 1 0\nspeed=-1.000000\n");
        assert!((edge_neg.speed - (-1.0)).abs() < 1e-6);

        let edge_pos = parse_mouse_guard_conf("profile=1 0 0\nspeed=1.000000\n");
        assert!((edge_pos.speed - 1.0).abs() < 1e-6);

        // Negative zero normalizes to +0.0
        let neg_zero = parse_mouse_guard_conf("profile=0 1 0\nspeed=-0.000000\n");
        assert_eq!(neg_zero.speed.to_bits(), 0.0f32.to_bits());

        // First matching line wins (matches legacy `sed | head -n 1`)
        let dup = parse_mouse_guard_conf("profile=1 0 0\nprofile=0 1 0\nspeed=0.25\nspeed=0.9\n");
        assert_eq!(dup.profile, AccelProfile::Adaptive);
        assert!((dup.speed - 0.25).abs() < 1e-6);
    }

    #[test]
    fn test_parse_mouse_guard_conf_malformed_and_out_of_range_fall_back_to_flat_zero() {
        let cases = [
            "",
            "# only comments\n",
            "profile=bogus\nspeed=not_a_number\n",
            "profile=0 0 1\nspeed=1.000001\n",
            "profile=1 1 1\nspeed=-1.500000\n",
            "profile=adaptive\nspeed=NaN\n",
            "profile=flat\nspeed=inf\n",
            "profile=\nspeed=-inf\n",
        ];
        for text in cases {
            let cfg = parse_mouse_guard_conf(text);
            assert_eq!(cfg.profile, AccelProfile::Flat, "case: {text:?}");
            assert_eq!(cfg.speed, 0.0, "case: {text:?}");
        }

        // Missing file also falls back cleanly to flat 0 1 0 / 0.0
        let missing = env::temp_dir().join("nfua-input-guard-definitely-missing.conf");
        let cfg = load_mouse_guard_conf(&missing);
        assert_eq!(cfg, MouseGuardConfig::default());

        // Profile bytes adapt cleanly to 2-byte and 3-byte libinput property widths
        assert_eq!(AccelProfile::Flat.bytes_for_len(2), vec![0, 1]);
        assert_eq!(AccelProfile::Flat.bytes_for_len(3), vec![0, 1, 0]);
        assert_eq!(AccelProfile::Adaptive.bytes_for_len(2), vec![1, 0]);
        assert_eq!(AccelProfile::Adaptive.bytes_for_len(3), vec![1, 0, 0]);
    }

    #[test]
    fn test_xkb_rules_parser_and_drift_detection() {
        let raw_ok = b"evdev\0pc105\0us,ua\0,\0caps:menu,compose:menu,numpad:mac\0";
        let rules = parse_xkb_rules_names(raw_ok);
        assert_eq!(rules.rules, "evdev");
        assert_eq!(rules.model, "pc105");
        assert_eq!(rules.layout, "us,ua");
        assert_eq!(rules.options, "caps:menu,compose:menu,numpad:mac");

        let d_ok = detect_xkb_drift(&rules, true);
        assert!(!d_ok.any());
        assert!(!d_ok.layout_or_options_drifted);
        assert!(!d_ok.numlock_drifted);

        // Only NumLock off -> lightweight NumLock-only fix, no setxkbmap needed
        let d_num = detect_xkb_drift(&rules, false);
        assert!(d_num.any());
        assert!(!d_num.layout_or_options_drifted);
        assert!(d_num.numlock_drifted);

        // Layout drifted after USB hotplug (X server reverted to "us")
        let rules_us = parse_xkb_rules_names(b"evdev\0pc105\0us\0\0caps:menu,compose:menu,numpad:mac\0");
        let d_us = detect_xkb_drift(&rules_us, true);
        assert!(d_us.layout_or_options_drifted);
        assert!(!d_us.numlock_drifted);

        // Missing compose:menu or numpad:mac (and substring trap must not false-pass)
        let rules_trap = parse_xkb_rules_names(b"evdev\0pc105\0us,ua\0\0xcompose:menu_fake,numpad:mac\0");
        let d_trap = detect_xkb_drift(&rules_trap, true);
        assert!(d_trap.layout_or_options_drifted);
        assert!(d_trap.summary.contains("compose:menu"));

        let rules_no_numpad = parse_xkb_rules_names(b"evdev\0pc105\0us,ua\0\0compose:menu\0");
        let d_no_numpad = detect_xkb_drift(&rules_no_numpad, false);
        assert!(d_no_numpad.layout_or_options_drifted);
        assert!(d_no_numpad.numlock_drifted);

        // Empty / truncated _XKB_RULES_NAMES never panics
        let empty = parse_xkb_rules_names(b"");
        let d_empty = detect_xkb_drift(&empty, false);
        assert!(d_empty.layout_or_options_drifted);
        assert!(d_empty.numlock_drifted);
    }

    #[test]
    fn test_debounce_coalescing_idle_timeout_and_starvation_cap() {
        let mut db = DebounceState::new(
            Duration::from_millis(300),
            Duration::from_millis(1500),
        );
        let t0 = Instant::now();

        // Idle => infinite poll timeout (-1), nothing due
        assert_eq!(db.poll_timeout_ms(t0), -1);
        assert_eq!(db.take_if_due(t0), None);

        // Hotplug event arms 300 ms deadline
        db.schedule(t0, true, false);
        assert_eq!(db.poll_timeout_ms(t0), 300);
        assert_eq!(db.take_if_due(t0 + Duration::from_millis(200)), None);

        // Second event at +200 ms merges kbd flag and extends trailing edge to +500 ms
        db.schedule(t0 + Duration::from_millis(200), false, true);
        assert_eq!(db.poll_timeout_ms(t0 + Duration::from_millis(200)), 300);
        assert_eq!(db.take_if_due(t0 + Duration::from_millis(450)), None);

        // Due at +500 ms -> fires both mouse & kbd once, then returns to idle (-1)
        assert_eq!(db.take_if_due(t0 + Duration::from_millis(500)), Some((true, true)));
        assert_eq!(db.poll_timeout_ms(t0 + Duration::from_millis(500)), -1);

        // Continuous noisy events cannot starve past MAX_DEBOUNCE_WAIT_MS (1500 ms)
        let t1 = t0 + Duration::from_secs(5);
        for step in 0..8 {
            db.schedule(t1 + Duration::from_millis(step * 200), true, false);
        }
        assert_eq!(db.take_if_due(t1 + Duration::from_millis(1499)), None);
        assert_eq!(db.take_if_due(t1 + Duration::from_millis(1500)), Some((true, false)));
    }

    #[test]
    fn test_lock_and_compat_pidfile_lifecycle() {
        let tmp = env::temp_dir().join(format!("nfua-input-guard-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let lock_p = tmp.join("nfua-input-guard.lock");
        let pid_p = tmp.join("mouse-flat-guard.pid");

        // First acquire succeeds, second fails non-blockingly
        let g1 = acquire_lock_at(&lock_p).unwrap();
        assert!(g1.is_some());
        let g2 = acquire_lock_at(&lock_p).unwrap();
        assert!(g2.is_none(), "second concurrent flock must return None");
        assert_eq!(read_live_pid(&lock_p), Some(std::process::id()));
        drop(g1);

        // After drop, lock can be acquired again
        let g3 = acquire_lock_at(&lock_p).unwrap();
        assert!(g3.is_some());
        drop(g3);

        // PidFileGuard cleans up only when PID still matches
        {
            let _pg = PidFileGuard::write(pid_p.clone(), std::process::id()).unwrap();
            assert_eq!(read_live_pid(&pid_p), Some(std::process::id()));
        }
        assert!(!pid_p.exists(), "PidFileGuard should clean up its own pidfile");

        // If overwritten by another PID, drop leaves it untouched
        {
            let _pg = PidFileGuard::write(pid_p.clone(), 12345).unwrap();
            fs::write(&pid_p, "99999\n").unwrap();
        }
        assert_eq!(fs::read_to_string(&pid_p).unwrap().trim(), "99999");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_lock_pid_log_security_flags_modes_and_caps() {
        use std::os::unix::ffi::OsStrExt;

        let tmp = env::temp_dir().join(format!("nfua-ig-sec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let lock_p = tmp.join("guard.lock");
        let pid_p = tmp.join("guard.pid");
        let log_p = tmp.join("kbd.log");

        // 1. Lock has mode 0o600 and FD_CLOEXEC so children never inherit flock
        let g = acquire_lock_at(&lock_p).unwrap().unwrap();
        let lock_mode = fs::symlink_metadata(&lock_p).unwrap().permissions().mode() & 0o777;
        assert_eq!(lock_mode, 0o600);
        let fd_flags = unsafe { libc::fcntl(g._file.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(fd_flags & libc::FD_CLOEXEC, 0, "lock fd must have FD_CLOEXEC");

        // running_instance_pid sees the live locked instance while flock is held
        assert_eq!(running_instance_pid(&lock_p, &pid_p), Some(std::process::id()));
        drop(g);

        // Once unlocked, running_instance_pid returns None EVEN IF pid_p contains our live PID
        let _pg = PidFileGuard::write(pid_p.clone(), std::process::id()).unwrap();
        let pid_mode = fs::symlink_metadata(&pid_p).unwrap().permissions().mode() & 0o777;
        assert_eq!(pid_mode, 0o600);
        assert_eq!(
            running_instance_pid(&lock_p, &pid_p),
            None,
            "unlocked lock file must never fall back to stale pidfile"
        );
        drop(_pg);

        // 2. Lock refuses symlinks and FIFOs
        let victim = tmp.join("victim.txt");
        fs::write(&victim, "keep-me").unwrap();
        let sym_lock = tmp.join("sym.lock");
        std::os::unix::fs::symlink(&victim, &sym_lock).unwrap();
        assert!(acquire_lock_at(&sym_lock).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-me");

        let fifo_lock = tmp.join("fifo.lock");
        let fifo_c = std::ffi::CString::new(fifo_lock.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        assert!(acquire_lock_at(&fifo_lock).is_err());

        // 3. PidFileGuard::write atomically replaces a pre-planted symlink without touching its target
        let sym_pid = tmp.join("sym.pid");
        std::os::unix::fs::symlink(&victim, &sym_pid).unwrap();
        {
            let _pg2 = PidFileGuard::write(sym_pid.clone(), std::process::id()).unwrap();
            assert!(fs::symlink_metadata(&sym_pid).unwrap().file_type().is_file());
            assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-me");
        }

        // 4. Log file enforces 0o600, refuses symlinks, and caps/truncates above 256 KiB
        let sym_log = tmp.join("sym.log");
        std::os::unix::fs::symlink(&victim, &sym_log).unwrap();
        append_kbd_log_at(&sym_log, "should-not-write");
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-me");

        // Pre-fill log past MAX_KBD_LOG_BYTES and verify next append truncates it cleanly
        fs::write(&log_p, vec![b'x'; (MAX_KBD_LOG_BYTES + 1024) as usize]).unwrap();
        fs::set_permissions(&log_p, fs::Permissions::from_mode(0o644)).unwrap();
        append_kbd_log_at(&log_p, "fresh-entry");
        let log_meta = fs::symlink_metadata(&log_p).unwrap();
        assert_eq!(log_meta.permissions().mode() & 0o777, 0o600);
        assert!(log_meta.len() < 1024, "oversized log must be truncated");
        assert!(fs::read_to_string(&log_p).unwrap().contains("fresh-entry"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_cmdline_and_verified_pidfd_signaling() {
        assert!(cmdline_is_input_guard(b"nfua-input-guard\0"));
        assert!(cmdline_is_input_guard(b"/usr/local/bin/nfua-input-guard\0--once\0"));
        assert!(cmdline_is_input_guard(b"/home/u/.local/libexec/nfua/nfua-input-guard-rs\0"));
        assert!(cmdline_is_input_guard(b"/usr/libexec/nfua-shell-bin\0nfua-input-guard\0"));
        assert!(cmdline_is_input_guard(b"nfua-shell-bin\0nfua-input-guard-rs\0"));

        assert!(!cmdline_is_input_guard(b""));
        assert!(!cmdline_is_input_guard(b"/usr/bin/sleep\x0060\0"));
        assert!(!cmdline_is_input_guard(b"/usr/bin/vim\0nfua-input-guard\0"));
        assert!(!cmdline_is_input_guard(b"nfua-shell-bin\0nfua-powerd\0"));
        assert!(!cmdline_is_input_guard(b"python3\0-c\0nfua-input-guard\0"));

        // Signaling a non-input-guard PID (this test runner itself) is refused safely
        let err = signal_verified_input_guard(std::process::id(), 0).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(signal_verified_input_guard(0, 0).is_err());
    }

    #[test]
    fn test_load_conf_fifo_symlink_oversize_and_nan_repair() {
        use std::os::unix::ffi::OsStrExt;

        let tmp = env::temp_dir().join(format!("nfua-ig-conf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // Valid config loads cleanly
        let good = tmp.join("good.conf");
        fs::write(&good, "profile=1 0 0\nspeed=0.5\n").unwrap();
        let cfg = load_mouse_guard_conf(&good);
        assert_eq!(cfg.profile, AccelProfile::Adaptive);
        assert!((cfg.speed - 0.5).abs() < 1e-6);

        // FIFO must not block and falls back to flat defaults
        let fifo = tmp.join("conf.fifo");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        assert_eq!(load_mouse_guard_conf(&fifo), MouseGuardConfig::default());

        // Symlink refused via O_NOFOLLOW
        let sym = tmp.join("conf.sym");
        std::os::unix::fs::symlink(&good, &sym).unwrap();
        assert_eq!(load_mouse_guard_conf(&sym), MouseGuardConfig::default());

        // Oversized (> 64 KiB) file rejected rather than silently truncated
        let big = tmp.join("big.conf");
        let mut big_data = b"profile=1 0 0\nspeed=0.5\n".to_vec();
        big_data.resize((MAX_CONF_BYTES + 128) as usize, b'#');
        fs::write(&big, big_data).unwrap();
        assert_eq!(load_mouse_guard_conf(&big), MouseGuardConfig::default());

        // Truncated/invalid UTF-8 file falls back cleanly
        let bad_utf8 = tmp.join("bad_utf8.conf");
        fs::write(&bad_utf8, b"profile=1 0 0\n\xff\xfe").unwrap();
        assert_eq!(load_mouse_guard_conf(&bad_utf8), MouseGuardConfig::default());

        // NaN and ±inf accel speed values must trigger repair
        assert!(accel_speed_needs_update(f32::NAN, 0.0));
        assert!(accel_speed_needs_update(f32::INFINITY, 0.0));
        assert!(accel_speed_needs_update(f32::NEG_INFINITY, 0.0));
        assert!(accel_speed_needs_update(0.25, 0.0));
        assert!(!accel_speed_needs_update(0.0, 0.0));
        assert!(!accel_speed_needs_update(1e-6, 0.0));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_dynamic_numlock_modifier_resolution() {
        // Keycodes 8..=15, 2 keysyms per keycode; put XK_Num_Lock on keycode 12 (index 4).
        let min_kc = 8u8;
        let kpk = 2u8;
        let mut keysyms = vec![0u32; 8 * 2];
        keysyms[4 * 2] = XK_NUM_LOCK;

        // Bind keycode 12 in slot 5 (Mod3) with 2 keycodes per modifier
        let mut mods_m3 = vec![0u8; 8 * 2];
        mods_m3[5 * 2 + 1] = 12;
        assert_eq!(
            resolve_numlock_mod_mask(min_kc, kpk, &keysyms, 2, &mods_m3),
            ModMask::M3
        );

        // Bind keycode 12 in slot 7 (Mod5)
        let mut mods_m5 = vec![0u8; 8 * 2];
        mods_m5[7 * 2] = 12;
        assert_eq!(
            resolve_numlock_mod_mask(min_kc, kpk, &keysyms, 2, &mods_m5),
            ModMask::M5
        );

        // Unmapped or empty falls back safely to Mod2
        let empty_mods = vec![0u8; 8 * 2];
        assert_eq!(
            resolve_numlock_mod_mask(min_kc, kpk, &keysyms, 2, &empty_mods),
            ModMask::M2
        );
        assert_eq!(resolve_numlock_mod_mask(8, 0, &[], 0, &[]), ModMask::M2);
    }

    #[test]
    fn test_helper_timeout_backoff_and_setup_script_safety() {
        // Bounded subprocess timeout
        if let Some(true_bin) = which_exe("true") {
            assert_eq!(
                run_cmd_with_timeout(true_bin.as_os_str(), &[], Duration::from_secs(2)),
                CmdOutcome::Success
            );
        }
        if let Some(false_bin) = which_exe("false") {
            assert_eq!(
                run_cmd_with_timeout(false_bin.as_os_str(), &[], Duration::from_secs(2)),
                CmdOutcome::Failed(Some(1))
            );
        }
        if let Some(sleep_bin) = which_exe("sleep") {
            let t0 = Instant::now();
            let res = run_cmd_with_timeout(
                sleep_bin.as_os_str(),
                &["10"],
                Duration::from_millis(80),
            );
            assert_eq!(res, CmdOutcome::TimedOut);
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "timed-out helper must be killed promptly"
            );
        }
        assert_eq!(
            run_cmd_with_timeout(
                OsStr::new("/nonexistent/nfua-helper-missing"),
                &[],
                Duration::from_millis(100),
            ),
            CmdOutcome::SpawnFailed
        );

        // Exponential backoff doubles and caps at max, then resets on success
        let mut bo = DriftBackoff::new(Duration::from_millis(1000), Duration::from_millis(5000));
        let t0 = Instant::now();
        assert!(!bo.is_backing_off(t0));
        assert_eq!(bo.record_failure(t0), Duration::from_millis(1000));
        assert!(bo.is_backing_off(t0 + Duration::from_millis(500)));
        assert!(!bo.is_backing_off(t0 + Duration::from_millis(1000)));
        assert_eq!(bo.record_failure(t0 + Duration::from_millis(1000)), Duration::from_millis(2000));
        assert_eq!(bo.record_failure(t0 + Duration::from_millis(3000)), Duration::from_millis(4000));
        assert_eq!(bo.record_failure(t0 + Duration::from_millis(7000)), Duration::from_millis(5000));
        assert_eq!(bo.consecutive_failures(), 4);
        bo.record_success();
        assert_eq!(bo.consecutive_failures(), 0);
        assert!(!bo.is_backing_off(t0));

        // setup_script ownership & permission checks
        let tmp = env::temp_dir().join(format!("nfua-ig-setup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let ok_script = tmp.join("ok-setup");
        fs::write(&ok_script, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&ok_script, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_safe_setup_script(&ok_script));

        fs::set_permissions(&ok_script, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(is_safe_setup_script(&ok_script));

        // Group-writable, world-writable, non-executable, symlink, and dir are all rejected
        let grp_w = tmp.join("grp-w");
        fs::write(&grp_w, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&grp_w, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(!is_safe_setup_script(&grp_w));

        let world_w = tmp.join("world-w");
        fs::write(&world_w, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&world_w, fs::Permissions::from_mode(0o757)).unwrap();
        assert!(!is_safe_setup_script(&world_w));

        let no_exec = tmp.join("no-exec");
        fs::write(&no_exec, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&no_exec, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_safe_setup_script(&no_exec));

        let sym = tmp.join("sym-setup");
        std::os::unix::fs::symlink(&ok_script, &sym).unwrap();
        assert!(!is_safe_setup_script(&sym));
        assert!(!is_safe_setup_script(&tmp));

        let _ = fs::remove_dir_all(&tmp);
    }
}
