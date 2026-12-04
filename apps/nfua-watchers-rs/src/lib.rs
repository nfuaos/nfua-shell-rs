//! Shared D-Bus, signal-pipe, notification, URI, X11 probe, and OS helpers for the
//! 6 NFUA OS headless background watchers (`nfua-watchers-rs`).

use std::collections::HashMap;
use std::env;
use std::ffi::{CStr, CString};
use std::fs;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};
use zbus::blocking::Connection;
use zbus::zvariant::Value;

// ---------------------------------------------------------------------------
// Process-wide self-pipe signal wakeup (zero idle CPU wakeups in poll(2))
// ---------------------------------------------------------------------------

static SIG_PIPE_W: AtomicI32 = AtomicI32::new(-1);
static TERM_FLAG: AtomicBool = AtomicBool::new(false);
static USR1_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_term_signal(_sig: libc::c_int) {
    TERM_FLAG.store(true, Ordering::SeqCst);
    let fd = SIG_PIPE_W.load(Ordering::Relaxed);
    if fd >= 0 {
        let b: u8 = b'T';
        // SAFETY: `write` is async-signal-safe; non-blocking fd.
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

extern "C" fn handle_usr1_signal(_sig: libc::c_int) {
    USR1_FLAG.store(true, Ordering::SeqCst);
    let fd = SIG_PIPE_W.load(Ordering::Relaxed);
    if fd >= 0 {
        let b: u8 = b'U';
        // SAFETY: `write` is async-signal-safe; non-blocking fd.
        unsafe {
            libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

fn install_sigaction(sig: libc::c_int, handler: extern "C" fn(libc::c_int)) {
    // SAFETY: Properly zeroed `sigaction` struct with valid async-signal-safe handler.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0; // Leave SA_RESTART unset so poll(2) wakes immediately with EINTR
        libc::sigaction(sig, &sa, std::ptr::null_mut());
    }
}

/// Self-pipe backed signal watcher for `SIGTERM`, `SIGINT`, `SIGHUP`, and optionally `SIGUSR1`.
pub struct SignalPipe {
    read_fd: OwnedFd,
    _write_fd: OwnedFd,
}

impl SignalPipe {
    pub fn install(with_usr1: bool) -> std::io::Result<Self> {
        TERM_FLAG.store(false, Ordering::SeqCst);
        USR1_FLAG.store(false, Ordering::SeqCst);
        let mut fds = [0i32; 2];
        // SAFETY: Valid 2-int array passed to `pipe2`.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        SIG_PIPE_W.store(fds[1], Ordering::SeqCst);
        install_sigaction(libc::SIGTERM, handle_term_signal);
        install_sigaction(libc::SIGINT, handle_term_signal);
        install_sigaction(libc::SIGHUP, handle_term_signal);
        if with_usr1 {
            install_sigaction(libc::SIGUSR1, handle_usr1_signal);
        }
        // SAFETY: `fds[0]` and `fds[1]` are fresh pipe descriptors.
        Ok(Self {
            read_fd: unsafe { OwnedFd::from_raw_fd(fds[0]) },
            _write_fd: unsafe { OwnedFd::from_raw_fd(fds[1]) },
        })
    }

    pub fn raw_fd(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }

    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: Non-blocking read into stack buffer.
            let n =
                unsafe { libc::read(self.read_fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    pub fn terminated(&self) -> bool {
        TERM_FLAG.load(Ordering::SeqCst)
    }

    pub fn take_usr1(&self) -> bool {
        USR1_FLAG.swap(false, Ordering::SeqCst)
    }

    /// Wait up to `ms` milliseconds, waking immediately if a signal arrives.
    /// Returns `true` if terminated, `false` if timeout expired cleanly.
    pub fn wait_ms(&self, ms: i32) -> bool {
        if self.terminated() {
            return true;
        }
        if ms <= 0 {
            return false;
        }
        let mut pfd = libc::pollfd {
            fd: self.read_fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: Valid single `pollfd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        if rc > 0 && (pfd.revents & libc::POLLIN != 0) {
            self.drain();
        }
        self.terminated()
    }

    /// Manually wake the pipe (e.g. from another thread when D-Bus/socket asks to quit).
    pub fn trigger_quit() {
        TERM_FLAG.store(true, Ordering::SeqCst);
        let fd = SIG_PIPE_W.load(Ordering::Relaxed);
        if fd >= 0 {
            let b: u8 = b'Q';
            // SAFETY: Non-blocking write of 1 byte.
            unsafe {
                libc::write(fd, (&b as *const u8).cast(), 1);
            }
        }
    }
}

impl Drop for SignalPipe {
    fn drop(&mut self) {
        SIG_PIPE_W.store(-1, Ordering::SeqCst);
    }
}

// ---------------------------------------------------------------------------
// Safe D-Bus connection helpers (never touch real system bus in test mode!)
// ---------------------------------------------------------------------------

pub fn in_hidden_test() -> bool {
    env::var("NFUA_COMMON_HIDDEN").ok().as_deref() == Some("1")
}

/// Connect to an explicit D-Bus address (e.g. a private test bus).
pub fn connect_address(addr: &str) -> Result<Connection, String> {
    zbus::blocking::connection::Builder::address(addr)
        .map_err(|e| format!("invalid bus address: {e}"))?
        .build()
        .map_err(|e| format!("bus connect failed: {e}"))
}

/// Connect to the session bus (honors `DBUS_SESSION_BUS_ADDRESS`).
pub fn connect_session() -> Result<Connection, String> {
    Connection::session().map_err(|e| format!("session bus unavailable: {e}"))
}

/// Connect safely to the system bus (or a test stand-in address).
///
/// Precedence:
/// 1. `override_env` (e.g. `NFUA_LOCKSCREEN_LOGIND_BUS` or `NFUA_DEVICES_SYSTEM_BUS`)
/// 2. `DBUS_SYSTEM_BUS_ADDRESS`
/// 3. Refused if `in_hidden_test()`
/// 4. Real `Connection::system()`.
pub fn connect_system_safe(override_env: Option<&str>) -> Result<Connection, String> {
    if let Some(var) = override_env {
        if let Ok(addr) = env::var(var) {
            let trimmed = addr.trim();
            if !trimmed.is_empty() {
                if trimmed == "session" {
                    return connect_session();
                }
                return connect_address(trimmed);
            }
        }
    }
    if let Ok(addr) = env::var("DBUS_SYSTEM_BUS_ADDRESS") {
        let trimmed = addr.trim();
        if !trimmed.is_empty() {
            return connect_address(trimmed);
        }
    }
    if in_hidden_test() {
        return Err(
            "inside a hidden test harness without a stand-in bus address; refusing real system bus"
                .into(),
        );
    }
    Connection::system().map_err(|e| format!("system bus unavailable: {e}"))
}

// ---------------------------------------------------------------------------
// Narrow D-Bus signal subscriptions (zero idle wakeups from unrelated bus traffic)
// ---------------------------------------------------------------------------

/// Build a signal match rule for one `interface.member` (optionally pinned to a sender,
/// object path and string `arg0`). A bare `type='signal'` rule would make the bus wake the
/// daemon for every broadcast signal on the bus, so every watcher subscribes this way instead.
pub fn signal_rule(
    sender: Option<&str>,
    iface: &str,
    member: &str,
    path: Option<&str>,
    arg0: Option<&str>,
) -> Option<zbus::MatchRule<'static>> {
    let mut b = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal);
    if let Some(s) = sender {
        b = b.sender(s).ok()?;
    }
    b = b.interface(iface).ok()?.member(member).ok()?;
    if let Some(p) = path {
        b = b.path(p).ok()?;
    }
    if let Some(a) = arg0 {
        b = b.arg(0, a).ok()?;
    }
    Some(b.build().into_owned())
}

/// `NameOwnerChanged` for exactly one bus name (`arg0` filtered on the bus side).
pub fn name_owner_rule(name: &str) -> Option<zbus::MatchRule<'static>> {
    signal_rule(
        Some("org.freedesktop.DBus"),
        "org.freedesktop.DBus",
        "NameOwnerChanged",
        None,
        Some(name),
    )
}

/// Subscribe to every rule (synchronously, so no signal is missed after this returns) and
/// merge the matching messages into one channel. Each rule gets a thread that blocks on the
/// bus socket; the channel closes once every subscription ends (bus gone).
/// Returns `None` if not a single rule could be subscribed.
pub fn spawn_signal_fanin(
    conn: &Connection,
    rules: Vec<Option<zbus::MatchRule<'static>>>,
    label: &str,
) -> Option<mpsc::Receiver<zbus::Message>> {
    let (tx, rx) = mpsc::channel();
    let mut any = false;
    for rule in rules.into_iter().flatten() {
        let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, conn, None) else {
            continue;
        };
        let tx = tx.clone();
        let spawned = thread::Builder::new()
            .name(format!("{label}-signals"))
            .spawn(move || {
                for item in iter {
                    let Ok(msg) = item else { break };
                    if tx.send(msg).is_err() {
                        break;
                    }
                }
            });
        any |= spawned.is_ok();
    }
    any.then_some(rx)
}

// ---------------------------------------------------------------------------
// Automation (CLAUDE* / NFUA_AUTOMATION) write gate for IPC peers
// ---------------------------------------------------------------------------

/// True if a `NUL`-separated environment block marks an automation session
/// (`CLAUDE*` or `NFUA_AUTOMATION` set non-empty) without `NFUA_ALLOW_AUTOMATION_WRITE=1`.
pub fn environ_is_automation(environ: &[u8]) -> bool {
    let mut marked = false;
    for entry in environ.split(|&b| b == 0) {
        let Some(eq) = entry.iter().position(|&b| b == b'=') else {
            continue;
        };
        let (k, v) = (&entry[..eq], &entry[eq + 1..]);
        if k == b"NFUA_ALLOW_AUTOMATION_WRITE" && v == b"1" {
            return false;
        }
        if !v.is_empty() && (k.starts_with(b"CLAUDE") || k == b"NFUA_AUTOMATION") {
            marked = true;
        }
    }
    marked
}

/// True if the IPC peer `pid` runs inside an automation session. Fails closed: a peer whose
/// environment cannot be read (gone, other user) counts as automation.
pub fn peer_is_automation(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    match fs::read(format!("/proc/{pid}/environ")) {
        Ok(raw) => environ_is_automation(&raw),
        Err(_) => true,
    }
}

// ---------------------------------------------------------------------------
// Native org.freedesktop.Notifications.Notify helper (zero notify-send spawn!)
// ---------------------------------------------------------------------------

/// Send a desktop notification over the session bus via `org.freedesktop.Notifications.Notify`.
/// Returns the notification ID (`0` if the bus or server is unavailable).
pub fn send_notification(
    app_name: &str,
    icon: &str,
    summary: &str,
    body: &str,
    urgent: bool,
    actions: &[&str],
    desktop_entry: Option<&str>,
) -> u32 {
    let Ok(conn) = connect_session() else {
        return 0;
    };
    send_notification_on(
        &conn,
        app_name,
        icon,
        summary,
        body,
        urgent,
        actions,
        desktop_entry,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn send_notification_on(
    conn: &Connection,
    app_name: &str,
    icon: &str,
    summary: &str,
    body: &str,
    urgent: bool,
    actions: &[&str],
    desktop_entry: Option<&str>,
) -> u32 {
    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
    if urgent {
        hints.insert("urgency", Value::U8(2));
    }
    if let Some(de) = desktop_entry {
        hints.insert("desktop-entry", Value::from(de));
    }
    let reply = conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(app_name, 0u32, icon, summary, body, actions, hints, -1i32),
    );
    match reply {
        Ok(msg) => msg.body().deserialize::<u32>().unwrap_or(0),
        Err(_) => 0,
    }
}

// ---------------------------------------------------------------------------
// URI, time, executable, & process utilities
// ---------------------------------------------------------------------------

/// Decode a `file://` URI or plain absolute path to a local filesystem path.
/// Returns `None` for non-local schemes (`smb://`, `sftp://`, `trash:`, `http://`, etc.).
pub fn local_path_from_uri(uri: &str) -> Option<String> {
    if uri.is_empty() {
        return None;
    }
    if uri.starts_with('/') {
        return Some(uri.to_string());
    }
    let rest = uri.strip_prefix("file://")?;
    let raw_path = if rest.starts_with('/') {
        rest
    } else if let Some(after_host) = rest.strip_prefix("localhost/") {
        return Some(format!("/{}", percent_decode(after_host)));
    } else {
        return None;
    };
    Some(percent_decode(raw_path))
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Percent-encode every byte outside RFC 3986 unreserved (`A-Z a-z 0-9 - . _ ~`),
/// matching Python's `urllib.parse.quote(s, safe="")`.
pub fn percent_encode_component(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn proc_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some((_, tail)) = stat.rsplit_once(')') else {
        return false;
    };
    let state = tail.split_whitespace().next().unwrap_or("");
    !matches!(state, "Z" | "X" | "")
}

pub fn proc_ppid(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, tail) = stat.rsplit_once(')')?;
    let mut parts = tail.split_whitespace();
    let _state = parts.next()?;
    parts.next()?.parse::<u32>().ok()
}

/// Return true if `pid` is `ancestor` or descends from `ancestor` within `max_depth` hops.
pub fn proc_descends(mut pid: u32, ancestor: u32, max_depth: usize) -> bool {
    if pid == 0 || ancestor == 0 {
        return false;
    }
    for _ in 0..max_depth {
        if pid == ancestor {
            return true;
        }
        let Some(ppid) = proc_ppid(pid) else {
            return false;
        };
        if ppid <= 1 || ppid == pid {
            return false;
        }
        pid = ppid;
    }
    false
}

pub fn proc_cmdline_contains(pid: u32, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let needle_b = needle.as_bytes();
    raw.windows(needle_b.len()).any(|w| w == needle_b)
}

/// Return true if either of the first `max_args` argv tokens in `/proc/<pid>/cmdline`
/// has file basename equal to `expected`.
pub fn proc_argv_basename_is(pid: u32, expected: &str, max_args: usize) -> bool {
    let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let exp = expected.as_bytes();
    raw.split(|&b| b == 0)
        .take(max_args)
        .filter(|arg| !arg.is_empty())
        .any(|arg| {
            let base = arg.rsplit(|&b| b == b'/').next().unwrap_or(arg);
            base == exp
        })
}

/// Find an executable program on `PATH` (or `~/.local/bin` outside hidden tests).
pub fn which_exe(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let direct = Path::new(name);
    if name.contains('/') {
        if is_executable_file(direct) {
            return Some(direct.to_path_buf());
        }
        return None;
    }
    if let Ok(path_var) = env::var("PATH") {
        for dir in path_var.split(':') {
            let p = Path::new(if dir.is_empty() { "." } else { dir }).join(name);
            if is_executable_file(&p) {
                return Some(p);
            }
        }
    }
    if !in_hidden_test() {
        let local = nfua_common_rs::paths::home_dir()
            .join(".local")
            .join("bin")
            .join(name);
        if is_executable_file(&local) {
            return Some(local);
        }
    }
    None
}

pub fn is_executable_file(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

pub fn now_epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn now_epoch_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

fn local_tm(secs: i64) -> Option<libc::tm> {
    let t = secs as libc::time_t;
    // SAFETY: `localtime_r` writes into our stack-allocated `libc::tm`.
    unsafe {
        let mut out: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut out).is_null() {
            None
        } else {
            Some(out)
        }
    }
}

pub fn format_local_hms() -> String {
    let secs = now_epoch_secs() as i64;
    if let Some(tm) = local_tm(secs) {
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    } else {
        "00:00:00".into()
    }
}

pub fn format_local_datetime() -> String {
    let secs = now_epoch_secs() as i64;
    if let Some(tm) = local_tm(secs) {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    } else {
        "1970-01-01 00:00:00".into()
    }
}

pub fn format_local_stem_ts(rt_us: u64) -> String {
    let secs = (rt_us / 1_000_000) as i64;
    let us = rt_us % 1_000_000;
    if let Some(tm) = local_tm(secs) {
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}-{:06}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
            us
        )
    } else {
        format!("19700101-000000-{us:06}")
    }
}

pub fn format_local_iso8601(rt_us: u64, with_micros: bool) -> String {
    let secs = (rt_us / 1_000_000) as i64;
    let us = rt_us % 1_000_000;
    if let Some(tm) = local_tm(secs) {
        let gmtoff = tm.tm_gmtoff;
        let sign = if gmtoff >= 0 { '+' } else { '-' };
        let abs = gmtoff.unsigned_abs();
        let tz_h = abs / 3600;
        let tz_m = (abs % 3600) / 60;
        if with_micros {
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}{}{:02}{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec,
                us,
                sign,
                tz_h,
                tz_m
            )
        } else {
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}{:02}{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec,
                sign,
                tz_h,
                tz_m
            )
        }
    } else {
        "1970-01-01T00:00:00+0000".into()
    }
}

pub fn is_live_session() -> bool {
    fs::read_to_string("/proc/cmdline")
        .map(|s| s.split_whitespace().any(|t| t == "boot=casper"))
        .unwrap_or(false)
}

/// Format a file path safely for single-line tab-separated socket wire messages.
pub fn clean_wire_field(s: &str) -> String {
    s.replace(['\n', '\r', '\t'], " ")
}

// ---------------------------------------------------------------------------
// X11 XScreenSaver idle probe & fail-closed Grab Probe (zero grab leaks!)
// ---------------------------------------------------------------------------

/// Read an XScreenSaver idle duration in milliseconds via `dlopen("libXss.so.1")` + `libX11.so.6`.
/// Returns `None` if X11 / MIT-SCREEN-SAVER is unavailable.
pub struct XssIdleProbe {
    dpy: *mut libc::c_void,
    root: libc::c_ulong,
    info: *mut XssInfo,
    query_fn: unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong, *mut XssInfo) -> libc::c_int,
    close_fn: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    free_fn: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    _x11_handle: *mut libc::c_void,
    _xss_handle: *mut libc::c_void,
}

#[repr(C)]
struct XssInfo {
    window: libc::c_ulong,
    state: libc::c_int,
    kind: libc::c_int,
    til_or_since: libc::c_ulong,
    idle: libc::c_ulong,
    event_mask: libc::c_ulong,
}

impl XssIdleProbe {
    pub fn open() -> Option<Self> {
        if env::var("DISPLAY").ok().filter(|s| !s.is_empty()).is_none() {
            return None;
        }
        unsafe {
            let x11_name = CString::new("libX11.so.6").ok()?;
            let xss_name = CString::new("libXss.so.1").ok()?;
            let x11_h = libc::dlopen(x11_name.as_ptr(), libc::RTLD_LAZY);
            if x11_h.is_null() {
                return None;
            }
            let xss_h = libc::dlopen(xss_name.as_ptr(), libc::RTLD_LAZY);
            if xss_h.is_null() {
                libc::dlclose(x11_h);
                return None;
            }
            let open_sym = libc::dlsym(x11_h, c"XOpenDisplay".as_ptr());
            let root_sym = libc::dlsym(x11_h, c"XDefaultRootWindow".as_ptr());
            let close_sym = libc::dlsym(x11_h, c"XCloseDisplay".as_ptr());
            let free_sym = libc::dlsym(x11_h, c"XFree".as_ptr());
            let alloc_sym = libc::dlsym(xss_h, c"XScreenSaverAllocInfo".as_ptr());
            let query_sym = libc::dlsym(xss_h, c"XScreenSaverQueryInfo".as_ptr());
            if open_sym.is_null()
                || root_sym.is_null()
                || close_sym.is_null()
                || free_sym.is_null()
                || alloc_sym.is_null()
                || query_sym.is_null()
            {
                libc::dlclose(xss_h);
                libc::dlclose(x11_h);
                return None;
            }
            let open_fn: unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void =
                std::mem::transmute(open_sym);
            let root_fn: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_ulong =
                std::mem::transmute(root_sym);
            let close_fn: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int =
                std::mem::transmute(close_sym);
            let free_fn: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int =
                std::mem::transmute(free_sym);
            let alloc_fn: unsafe extern "C" fn() -> *mut XssInfo = std::mem::transmute(alloc_sym);
            let query_fn: unsafe extern "C" fn(
                *mut libc::c_void,
                libc::c_ulong,
                *mut XssInfo,
            ) -> libc::c_int = std::mem::transmute(query_sym);

            let dpy = open_fn(std::ptr::null());
            if dpy.is_null() {
                libc::dlclose(xss_h);
                libc::dlclose(x11_h);
                return None;
            }
            let root = root_fn(dpy);
            let info = alloc_fn();
            if info.is_null() {
                close_fn(dpy);
                libc::dlclose(xss_h);
                libc::dlclose(x11_h);
                return None;
            }
            Some(Self {
                dpy,
                root,
                info,
                query_fn,
                close_fn,
                free_fn,
                _x11_handle: x11_h,
                _xss_handle: xss_h,
            })
        }
    }

    pub fn idle_ms(&self) -> u64 {
        unsafe {
            if (self.query_fn)(self.dpy, self.root, self.info) != 0 {
                (*self.info).idle
            } else {
                0
            }
        }
    }
}

impl Drop for XssIdleProbe {
    fn drop(&mut self) {
        unsafe {
            if !self.info.is_null() {
                (self.free_fn)(self.info.cast());
            }
            if !self.dpy.is_null() {
                (self.close_fn)(self.dpy);
            }
            libc::dlclose(self._xss_handle);
            libc::dlclose(self._x11_handle);
        }
    }
}

/// Fail-closed X11 keyboard & pointer grab probe mirroring `nfua-lockscreen/lockscreen/xprobe.py`.
///
/// Uses an RAII `Drop` guard for any grab that succeeds during the probe so leaked grabs
/// are impossible even across early returns or panics.
pub struct XGrabProbe {
    dpy: *mut libc::c_void,
    root: libc::c_ulong,
    grab_kbd: unsafe extern "C" fn(
        *mut libc::c_void,
        libc::c_ulong,
        libc::c_int,
        libc::c_int,
        libc::c_int,
        libc::c_ulong,
    ) -> libc::c_int,
    ungrab_kbd: unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> libc::c_int,
    grab_ptr: unsafe extern "C" fn(
        *mut libc::c_void,
        libc::c_ulong,
        libc::c_int,
        libc::c_uint,
        libc::c_int,
        libc::c_int,
        libc::c_ulong,
        libc::c_ulong,
        libc::c_ulong,
    ) -> libc::c_int,
    ungrab_ptr: unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> libc::c_int,
    sync_fn: unsafe extern "C" fn(*mut libc::c_void, libc::c_int) -> libc::c_int,
    close_fn: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    _x11_handle: *mut libc::c_void,
}

// SAFETY: Access is serialized behind a Mutex in `LockCoordinator`.
unsafe impl Send for XGrabProbe {}

struct ProbeReleaseGuard<'a> {
    probe: &'a XGrabProbe,
    release_kbd: bool,
    release_ptr: bool,
}

impl Drop for ProbeReleaseGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            if self.release_kbd {
                (self.probe.ungrab_kbd)(self.probe.dpy, 0);
            }
            if self.release_ptr {
                (self.probe.ungrab_ptr)(self.probe.dpy, 0);
            }
            (self.probe.sync_fn)(self.probe.dpy, 0);
        }
    }
}

impl XGrabProbe {
    pub fn open() -> Option<Self> {
        if env::var("DISPLAY").ok().filter(|s| !s.is_empty()).is_none() {
            return None;
        }
        unsafe {
            let x11_name = CString::new("libX11.so.6").ok()?;
            let h = libc::dlopen(x11_name.as_ptr(), libc::RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            let open_sym = libc::dlsym(h, c"XOpenDisplay".as_ptr());
            let root_sym = libc::dlsym(h, c"XDefaultRootWindow".as_ptr());
            let gk_sym = libc::dlsym(h, c"XGrabKeyboard".as_ptr());
            let uk_sym = libc::dlsym(h, c"XUngrabKeyboard".as_ptr());
            let gp_sym = libc::dlsym(h, c"XGrabPointer".as_ptr());
            let up_sym = libc::dlsym(h, c"XUngrabPointer".as_ptr());
            let sync_sym = libc::dlsym(h, c"XSync".as_ptr());
            let close_sym = libc::dlsym(h, c"XCloseDisplay".as_ptr());
            if open_sym.is_null()
                || root_sym.is_null()
                || gk_sym.is_null()
                || uk_sym.is_null()
                || gp_sym.is_null()
                || up_sym.is_null()
                || sync_sym.is_null()
                || close_sym.is_null()
            {
                libc::dlclose(h);
                return None;
            }
            let open_fn: unsafe extern "C" fn(*const libc::c_char) -> *mut libc::c_void =
                std::mem::transmute(open_sym);
            let root_fn: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_ulong =
                std::mem::transmute(root_sym);
            let dpy = open_fn(std::ptr::null());
            if dpy.is_null() {
                libc::dlclose(h);
                return None;
            }
            let root = root_fn(dpy);
            Some(Self {
                dpy,
                root,
                grab_kbd: std::mem::transmute(gk_sym),
                ungrab_kbd: std::mem::transmute(uk_sym),
                grab_ptr: std::mem::transmute(gp_sym),
                ungrab_ptr: std::mem::transmute(up_sym),
                sync_fn: std::mem::transmute(sync_sym),
                close_fn: std::mem::transmute(close_sym),
                _x11_handle: h,
            })
        }
    }

    /// Returns `(keyboard_held_by_other, pointer_held_by_other)`.
    pub fn held(&self) -> (bool, bool) {
        const GRAB_SUCCESS: libc::c_int = 0;
        const ALREADY_GRABBED: libc::c_int = 1;
        const GRAB_FROZEN: libc::c_int = 4;
        const GRAB_MODE_ASYNC: libc::c_int = 1;

        let mut guard = ProbeReleaseGuard {
            probe: self,
            release_kbd: false,
            release_ptr: false,
        };
        let k = unsafe {
            (self.grab_kbd)(
                self.dpy,
                self.root,
                0,
                GRAB_MODE_ASYNC,
                GRAB_MODE_ASYNC,
                0,
            )
        };
        if k == GRAB_SUCCESS {
            guard.release_kbd = true;
        }
        let p = unsafe {
            (self.grab_ptr)(
                self.dpy,
                self.root,
                0,
                0,
                GRAB_MODE_ASYNC,
                GRAB_MODE_ASYNC,
                0,
                0,
                0,
            )
        };
        if p == GRAB_SUCCESS {
            guard.release_ptr = true;
        }
        drop(guard);
        (
            k == ALREADY_GRABBED || k == GRAB_FROZEN,
            p == ALREADY_GRABBED || p == GRAB_FROZEN,
        )
    }
}

impl Drop for XGrabProbe {
    fn drop(&mut self) {
        unsafe {
            if !self.dpy.is_null() {
                (self.close_fn)(self.dpy);
            }
            libc::dlclose(self._x11_handle);
        }
    }
}

/// Read an optional UTF-8 C string from a raw pointer.
///
/// # Safety
/// `ptr` must be null or point to a valid NUL-terminated C string.
pub unsafe fn cstr_to_string(ptr: *const libc::c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    Some(unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned())
}

/// Ensure parent directory exists for a file path.
pub fn ensure_parent(path: &Path) {
    if let Some(p) = path.parent() {
        let _ = fs::create_dir_all(p);
    }
}

/// Resolve `~/.config/nfua/<id>` (or data/state/cache) without failing on IO errors.
pub fn app_dir_path(kind: nfua_common_rs::paths::XdgKind, id: &str) -> PathBuf {
    nfua_common_rs::paths::app_dir(kind, id)
        .unwrap_or_else(|_| nfua_common_rs::paths::xdg_base(kind).join("nfua").join(id))
}

/// Push `LineServer`'s listener fd and active client fds into a `pollfd` slice.
pub fn push_server_fds(pfds: &mut Vec<libc::pollfd>, srv: &nfua_common_rs::ipc::LineServer) {
    pfds.push(libc::pollfd {
        fd: srv.listener_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    for cfd in srv.client_fds() {
        pfds.push(libc::pollfd {
            fd: cfd,
            events: libc::POLLIN,
            revents: 0,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_local_path_from_uri() {
        assert_eq!(
            local_path_from_uri("file:///tmp/hello%20world/test%231.txt").as_deref(),
            Some("/tmp/hello world/test#1.txt")
        );
        assert_eq!(
            local_path_from_uri("file://localhost/tmp/a%20b").as_deref(),
            Some("/tmp/a b")
        );
        assert_eq!(local_path_from_uri("/var/log").as_deref(), Some("/var/log"));
        assert_eq!(local_path_from_uri("smb://server/share"), None);
        assert_eq!(local_path_from_uri("trash:///"), None);
        assert_eq!(local_path_from_uri(""), None);
    }

    #[test]
    fn test_percent_encode_component() {
        assert_eq!(percent_encode_component("Office Laser"), "Office%20Laser");
        assert_eq!(percent_encode_component("Lab_Pro-400.1~"), "Lab_Pro-400.1~");
        assert_eq!(percent_encode_component(""), "");
        assert_eq!(percent_encode_component("ü"), "%C3%BC");
        assert_eq!(percent_encode_component("a/b?c#d"), "a%2Fb%3Fc%23d");
    }

    #[test]
    fn test_percent_decode_malformed_never_panics() {
        assert_eq!(percent_decode("%"), "%");
        assert_eq!(percent_decode("%2"), "%2");
        assert_eq!(percent_decode("a%zzb"), "a%zzb");
        assert_eq!(percent_decode("%20"), " ");
        // Invalid UTF-8 after decoding is replaced, never a panic
        assert_eq!(percent_decode("%FF%FE"), "\u{FFFD}\u{FFFD}");
        assert_eq!(local_path_from_uri("file://"), None);
        assert_eq!(local_path_from_uri("file:"), None);
        assert_eq!(local_path_from_uri("file://otherhost/etc"), None);
    }

    #[test]
    fn test_environ_is_automation_gate() {
        assert!(!environ_is_automation(b""));
        assert!(!environ_is_automation(b"HOME=/tmp\0PATH=/bin\0"));
        assert!(environ_is_automation(b"HOME=/tmp\0CLAUDECODE=1\0"));
        assert!(environ_is_automation(b"NFUA_AUTOMATION=yes\0"));
        // Empty values do not mark a session
        assert!(!environ_is_automation(b"CLAUDECODE=\0"));
        // Explicit opt-in overrides the gate, in any order
        assert!(!environ_is_automation(b"CLAUDECODE=1\0NFUA_ALLOW_AUTOMATION_WRITE=1\0"));
        assert!(!environ_is_automation(b"NFUA_ALLOW_AUTOMATION_WRITE=1\0CLAUDECODE=1"));
        // Garbage without '=' is ignored
        assert!(!environ_is_automation(b"\xff\xfe\0==\0"));
        // Fail closed on unknown pids
        assert!(peer_is_automation(0));
        assert!(peer_is_automation(999_999_999));
    }

    #[test]
    fn test_signal_rules_build() {
        let r = signal_rule(
            None,
            "org.freedesktop.login1.Manager",
            "PrepareForSleep",
            Some("/org/freedesktop/login1"),
            None,
        )
        .expect("rule");
        let txt = r.to_string();
        assert!(txt.contains("type='signal'"));
        assert!(txt.contains("member='PrepareForSleep'"));
        let n = name_owner_rule("org.freedesktop.Avahi").expect("rule");
        assert!(n.to_string().contains("arg0='org.freedesktop.Avahi'"));
        // Invalid names are refused instead of panicking
        assert!(signal_rule(None, "not an iface", "X", None, None).is_none());
        assert!(signal_rule(None, "a.b", "M", Some("relative/path"), None).is_none());
    }

    #[test]
    fn test_clean_wire_field() {
        assert_eq!(clean_wire_field("a\tb\nc\rd"), "a b c d");
    }

    #[test]
    fn test_proc_helpers_self() {
        let me = std::process::id();
        assert!(proc_alive(me));
        assert!(!proc_alive(0));
        assert!(!proc_alive(999_999_999));
        assert!(proc_descends(me, me, 4));
        if let Some(ppid) = proc_ppid(me) {
            if ppid > 1 {
                assert!(proc_descends(me, ppid, 4));
            }
        }
    }

    #[test]
    fn test_time_formatters() {
        let iso = format_local_iso8601(1_700_000_000_123_456, true);
        assert!(iso.contains('T'));
        assert!(iso.contains(".123456"));
        let stem = format_local_stem_ts(1_700_000_000_000_042);
        assert!(stem.ends_with("-000042"));
    }
}

pub mod applets;
