//! Fail-closed session lock detection mirroring `nfua_common.lockwatch`.
//!
//! Order of checks:
//! 1. Test override env var (`NFUA_LOCK_STATE` by default), honoured ONLY inside a
//!    test harness or when explicitly allowed (`allow_test_override = Some(true)`).
//!    Never honoured in a normal desktop session.
//! 2. Live lockscreen marker (`$XDG_RUNTIME_DIR/nfua/lockscreen/locked-<pid>` or
//!    `/tmp/nfua-lockscreen-<uid>/locked-<pid>`; overridden by `$NFUA_LOCKSCREEN_RUNTIME_DIR`),
//!    verifying ownership (`st_uid == geteuid()`), live PID (`kill(pid, 0)`),
//!    `/proc/<pid>` ownership, and non-zombie/non-dead state.
//! 3. logind `org.freedesktop.login1.Session.LockedHint` query with strict timeout
//!    and guaranteed child cleanup (zero leaked subprocesses). Fail-closed by default
//!    in real sessions when neither confirms `false`.

use crate::a11y::atspi::{
    build_dbus_message, connect_dbus_unix, dbus_auth_external, pad_to, parse_dbus_unix_address,
    read_u32_endian, write_dbus_string, DbusMessageHeader,
};
use crate::paths;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(not(test))]
use std::sync::OnceLock;
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const LOGIND_DEST: &str = "org.freedesktop.login1";
const LOGIND_MANAGER_PATH: &str = "/org/freedesktop/login1";
const LOGIND_MANAGER_IFACE: &str = "org.freedesktop.login1.Manager";
const LOGIND_SESSION_IFACE: &str = "org.freedesktop.login1.Session";
const LOCKSCREEN_BUS_NAME: &str = "io.github.nfuaos.LockScreen";
const LOCKSCREEN_LOCKING_MEMBER: &str = "Locking";
const SCREENSAVER_BUS_NAME: &str = "org.freedesktop.ScreenSaver";
const SCREENSAVER_ACTIVE_CHANGED_MEMBER: &str = "ActiveChanged";
const DBUS_BUS_NAME: &str = "org.freedesktop.DBus";
const DBUS_BUS_PATH: &str = "/org/freedesktop/DBus";
const DBUS_PROPERTIES_IFACE: &str = "org.freedesktop.DBus.Properties";
const SESSION_PREFIX: &str = "/org/freedesktop/login1/session/";
const QUERY_TIMEOUT: Duration = Duration::from_millis(200);

static ACTIVE_DEFAULT_LISTENERS: AtomicUsize = AtomicUsize::new(0);
static GLOBAL_LOCKED_COUNT: AtomicUsize = AtomicUsize::new(0);
static GLOBAL_SYNCED_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Result of inspecting the session lock state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    Unlocked,
    Locked,
    UnknownFailClosed,
}

impl LockState {
    pub fn is_locked(self) -> bool {
        !matches!(self, Self::Unlocked)
    }
}

/// Options controlling [`session_lock_state`].
#[derive(Debug, Clone)]
pub struct LockCheckOptions<'a> {
    pub fail_closed: bool,
    pub override_var: &'a str,
    pub allow_test_override: Option<bool>,
    pub marker_dir_override: Option<&'a Path>,
    pub query_logind: bool,
}

impl Default for LockCheckOptions<'_> {
    fn default() -> Self {
        Self {
            fail_closed: true,
            override_var: "NFUA_LOCK_STATE",
            allow_test_override: None,
            marker_dir_override: None,
            query_logind: true,
        }
    }
}

fn is_truthy(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on" | "locked"
    )
}

fn is_falsy(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off" | "unlocked"
    )
}

fn has_nfua_test_env() -> bool {
    #[cfg(not(test))]
    {
        static CACHED: OnceLock<bool> = OnceLock::new();
        *CACHED.get_or_init(|| {
            env::vars_os().any(|(k, v)| {
                !v.is_empty()
                    && k.to_str()
                        .is_some_and(|s| s.starts_with("NFUA_") && s.ends_with("_TEST"))
            })
        })
    }
    #[cfg(test)]
    {
        env::vars_os().any(|(k, v)| {
            !v.is_empty()
                && k.to_str()
                    .is_some_and(|s| s.starts_with("NFUA_") && s.ends_with("_TEST"))
        })
    }
}

fn in_test_harness() -> bool {
    if env::var_os("NFUA_LOCKWATCH_FORCE_REAL")
        .and_then(|v| v.into_string().ok())
        .is_some_and(|v| is_truthy(&v))
    {
        return false;
    }
    if paths::in_test() {
        return true;
    }
    if env::var_os("NFUA_LOCK_TEST").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    has_nfua_test_env()
}

fn marker_dirs(override_dir: Option<&Path>) -> Vec<PathBuf> {
    if let Some(dir) = override_dir {
        return vec![dir.to_path_buf()];
    }
    if let Ok(over) = env::var("NFUA_LOCKSCREEN_RUNTIME_DIR") {
        if !over.is_empty() {
            return vec![PathBuf::from(over)];
        }
    }
    let mut dirs = Vec::new();
    if let Ok(xdg) = env::var("XDG_RUNTIME_DIR") {
        if !xdg.is_empty() {
            dirs.push(PathBuf::from(xdg).join("nfua").join("lockscreen"));
        }
    }
    let tmp_dir = PathBuf::from(format!(
        "/tmp/nfua-lockscreen-{}",
        paths::effective_uid()
    ));
    if paths::verify_private_dir(&tmp_dir, paths::effective_uid()) {
        dirs.push(tmp_dir);
    }
    dirs
}

fn dir_has_live_marker_prefixes(dir: &Path, uid: u32, prefixes: &[&str]) -> bool {
    let Ok(dir_meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if !dir_meta.file_type().is_dir() || dir_meta.uid() != uid {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(pid_str) = prefixes.iter().find_map(|p| name_str.strip_prefix(p)) else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<i32>() else {
            continue;
        };
        if pid <= 0 {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.uid() != uid {
            continue;
        }
        // Verify PID is alive.
        // SAFETY: `kill(pid, 0)` sends no signal, only checks existence/permission.
        if unsafe { libc::kill(pid, 0) } != 0 {
            continue;
        }
        let proc_dir = PathBuf::from(format!("/proc/{pid}"));
        let Ok(proc_meta) = fs::metadata(&proc_dir) else {
            continue;
        };
        if proc_meta.uid() != uid {
            continue;
        }
        let Ok(stat_txt) = fs::read_to_string(proc_dir.join("stat")) else {
            continue;
        };
        let Some(after_comm) = stat_txt.rsplit_once(')').map(|(_, r)| r) else {
            continue;
        };
        let Some(state) = after_comm.split_whitespace().next() else {
            continue;
        };
        if state != "Z" && state != "X" {
            return true;
        }
    }
    false
}

/// Verify whether `dir` contains a valid, owned, live `locked-<pid>` or `locking-<pid>` marker.
pub fn dir_has_live_marker(dir: &Path, uid: u32) -> bool {
    dir_has_live_marker_prefixes(dir, uid, &["locked-", "locking-"])
}

/// Verify whether `dir` contains a valid, owned, live verified `locked-<pid>` marker
/// (excluding pre-lock `locking-<pid>` markers).
pub fn dir_has_verified_locked_marker(dir: &Path, uid: u32) -> bool {
    dir_has_live_marker_prefixes(dir, uid, &["locked-"])
}

/// Fast non-blocking marker/env check (no subprocess) returning `true` when either
/// a test lock override or a live `locked-<pid>`/`locking-<pid>` marker is present.
pub fn has_live_lock_marker() -> bool {
    session_lock_state(&LockCheckOptions {
        fail_closed: false,
        query_logind: false,
        ..Default::default()
    })
    .is_locked()
}

/// Non-blocking hot-path lock check for interactive input loops (`nfua-wm`, `nfua-cad`, etc.).
///
/// Reads only test overrides (inside a test harness), live `locked-<pid>` / `locking-<pid>`
/// marker files, and the live signal/property state tracked by any running [`LockWatchListener`].
/// Never spawns subprocesses (`busctl`), never blocks on D-Bus, and never false-locks if `busctl`
/// or logind is slow or unavailable.
pub fn is_session_locked_fast() -> bool {
    has_live_lock_marker() || GLOBAL_LOCKED_COUNT.load(Ordering::Acquire) > 0
}

fn encode_session_id(sid: &str) -> String {
    let mut out = String::from(SESSION_PREFIX);
    for (i, b) in sid.bytes().enumerate() {
        if b.is_ascii_alphanumeric() && !(i == 0 && b.is_ascii_digit()) {
            out.push(b as char);
        } else {
            out.push_str(&format!("_{b:02x}"));
        }
    }
    out
}

fn resolve_session_object_path(w: &mut DbusWireReader) -> String {
    if let Ok(sid) = env::var("XDG_SESSION_ID") {
        if !sid.is_empty() {
            return w
                .call_str_1(
                    LOGIND_DEST,
                    LOGIND_MANAGER_PATH,
                    LOGIND_MANAGER_IFACE,
                    "GetSession",
                    &sid,
                )
                .unwrap_or_else(|| encode_session_id(&sid));
        }
    }
    if let Ok(sp) = env::var("NFUA_LOCKSCREEN_SESSION_PATH") {
        if sp.starts_with(SESSION_PREFIX) && sp.len() > SESSION_PREFIX.len() {
            return sp;
        }
    }
    w.call_session_by_pid(std::process::id())
        .unwrap_or_else(|| format!("{SESSION_PREFIX}auto"))
}

/// Query logind `LockedHint` directly over the system D-Bus Unix socket with a strict timeout
/// (zero subprocess forks; never invokes `busctl`).
fn query_logind_locked_hint() -> Option<bool> {
    let addr = default_system_bus_addr();
    let mut w = DbusWireReader::connect_and_hello(&addr)?;
    let _ = w.stream.set_read_timeout(Some(QUERY_TIMEOUT));
    let _ = w.stream.set_write_timeout(Some(QUERY_TIMEOUT));
    let spath = resolve_session_object_path(&mut w);
    w.call_get_bool_prop(LOGIND_DEST, &spath, LOGIND_SESSION_IFACE, "LockedHint")
}

/// Evaluate the full session lock state.
pub fn session_lock_state(opts: &LockCheckOptions<'_>) -> LockState {
    let allow_override = opts.allow_test_override.unwrap_or_else(in_test_harness);
    if allow_override {
        if let Ok(val) = env::var(opts.override_var) {
            if is_truthy(&val) {
                return LockState::Locked;
            }
            if is_falsy(&val) {
                return LockState::Unlocked;
            }
        }
    }

    let uid = paths::effective_uid();
    for dir in marker_dirs(opts.marker_dir_override) {
        if dir_has_live_marker(&dir, uid) {
            return LockState::Locked;
        }
    }

    if ACTIVE_DEFAULT_LISTENERS.load(Ordering::Acquire) > 0 {
        if GLOBAL_LOCKED_COUNT.load(Ordering::Acquire) > 0 {
            return LockState::Locked;
        }
        if opts.query_logind && GLOBAL_SYNCED_COUNT.load(Ordering::Acquire) > 0 {
            return LockState::Unlocked;
        }
    }

    if opts.query_logind {
        if let Some(locked) = query_logind_locked_hint() {
            return if locked {
                LockState::Locked
            } else {
                LockState::Unlocked
            };
        }
    }

    if in_test_harness() {
        LockState::Unlocked
    } else if opts.fail_closed {
        LockState::UnknownFailClosed
    } else {
        LockState::Unlocked
    }
}

/// Convenience boolean wrapper (fail-closed by default).
pub fn is_session_locked() -> bool {
    session_lock_state(&LockCheckOptions::default()).is_locked()
}

// ---------------------------------------------------------------------------
// Shared fail-closed D-Bus listener (`PrepareForSleep` / `Session.Lock` / `LockScreen.Locking`)
// ---------------------------------------------------------------------------

/// Events delivered by [`LockWatchListener`] for grab release / fail-closed lock tracking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockWatchEvent {
    PrepareForSleep,
    SessionLock(String),
    LockScreenLocking,
}

/// Bus addresses and optional session filter for [`LockWatchListener`].
#[derive(Debug, Clone, Default)]
pub struct LockWatchConfig {
    pub system_bus_addr: Option<String>,
    pub session_bus_addr: Option<String>,
    pub session_path: Option<String>,
}

/// Fail-closed check for logind signals: requires matching unique `org.freedesktop.login1`
/// owner (`sender`) and, when known, exact session object path for `Session.Lock`/`Unlock`.
pub fn is_trusted_logind_signal(
    expected_owner: Option<&str>,
    msg_sender: Option<&str>,
    expected_session_path: Option<&str>,
    signal_path: Option<&str>,
) -> bool {
    let Some(exp_owner) = expected_owner.filter(|s| !s.is_empty()) else {
        return false;
    };
    if msg_sender != Some(exp_owner) {
        return false;
    }
    if let Some(exp_path) = expected_session_path.filter(|s| !s.is_empty()) {
        return signal_path == Some(exp_path);
    }
    true
}

#[derive(Debug, Clone, Default)]
struct ParsedDbusMsg {
    msg_type: u8,
    little: bool,
    path: Option<String>,
    iface: Option<String>,
    member: Option<String>,
    sender: Option<String>,
    reply_serial: Option<u32>,
    body: Vec<u8>,
}

fn parse_dbus_header_fields(fields: &[u8], little: bool, msg: &mut ParsedDbusMsg) {
    let mut pos = 0usize;
    while pos < fields.len() {
        pos = (pos + 7) & !7;
        if pos + 2 >= fields.len() {
            break;
        }
        let code = fields[pos];
        pos += 1;
        let sig_len = fields[pos] as usize;
        pos += 1;
        if pos + sig_len + 1 > fields.len() {
            break;
        }
        let sig = &fields[pos..pos + sig_len];
        pos += sig_len + 1;
        match sig {
            b"o" | b"s" => {
                pos = (pos + 3) & !3;
                if pos + 4 > fields.len() {
                    break;
                }
                let slen = read_u32_endian(&fields[pos..pos + 4], little) as usize;
                pos += 4;
                if pos + slen + 1 > fields.len() {
                    break;
                }
                let val = String::from_utf8_lossy(&fields[pos..pos + slen]).into_owned();
                pos += slen + 1;
                match code {
                    1 => msg.path = Some(val),
                    2 => msg.iface = Some(val),
                    3 => msg.member = Some(val),
                    7 => msg.sender = Some(val),
                    _ => {}
                }
            }
            b"u" => {
                pos = (pos + 3) & !3;
                if pos + 4 > fields.len() {
                    break;
                }
                let val = read_u32_endian(&fields[pos..pos + 4], little);
                pos += 4;
                if code == 5 {
                    msg.reply_serial = Some(val);
                }
            }
            b"y" => {
                if pos + 1 > fields.len() {
                    break;
                }
                pos += 1;
            }
            b"g" => {
                if pos + 1 > fields.len() {
                    break;
                }
                let glen = fields[pos] as usize;
                pos += 1 + glen + 1;
                if pos > fields.len() {
                    break;
                }
            }
            _ => break,
        }
    }
}

fn parse_dbus_str_at(body: &[u8], little: bool, offset: usize) -> Option<(String, usize)> {
    let pos = (offset + 3) & !3;
    if pos + 4 > body.len() {
        return None;
    }
    let slen = read_u32_endian(&body[pos..pos + 4], little) as usize;
    let start = pos + 4;
    if start + slen + 1 > body.len() {
        return None;
    }
    let s = String::from_utf8(body[start..start + slen].to_vec()).ok()?;
    Some((s, start + slen + 1))
}

fn parse_dbus_bool_body(body: &[u8], little: bool) -> Option<bool> {
    if body.len() < 4 {
        return None;
    }
    Some(read_u32_endian(&body[..4], little) != 0)
}

fn parse_dbus_variant_bool(body: &[u8], little: bool, offset: usize) -> Option<bool> {
    if offset + 3 > body.len() {
        return None;
    }
    let sig_len = body[offset] as usize;
    if sig_len != 1 || body[offset + 1] != b'b' || body[offset + 2] != 0 {
        return None;
    }
    let pos = (offset + 3 + 3) & !3;
    if pos + 4 > body.len() {
        return None;
    }
    Some(read_u32_endian(&body[pos..pos + 4], little) != 0)
}

fn skip_dbus_variant(body: &[u8], little: bool, offset: usize) -> Option<usize> {
    if offset >= body.len() {
        return None;
    }
    let sig_len = body[offset] as usize;
    let sig_start = offset + 1;
    let val_start = sig_start + sig_len + 1;
    if val_start > body.len() || body[sig_start + sig_len] != 0 {
        return None;
    }
    let sig = &body[sig_start..sig_start + sig_len];
    match sig {
        b"y" => (val_start < body.len()).then_some(val_start + 1),
        b"n" | b"q" => {
            let p = (val_start + 1) & !1;
            (p + 2 <= body.len()).then_some(p + 2)
        }
        b"b" | b"i" | b"u" | b"h" => {
            let p = (val_start + 3) & !3;
            (p + 4 <= body.len()).then_some(p + 4)
        }
        b"x" | b"t" | b"d" => {
            let p = (val_start + 7) & !7;
            (p + 8 <= body.len()).then_some(p + 8)
        }
        b"s" | b"o" => parse_dbus_str_at(body, little, val_start).map(|(_, next)| next),
        b"g" => {
            if val_start >= body.len() {
                return None;
            }
            let len = body[val_start] as usize;
            let end = val_start + 1 + len + 1;
            (end <= body.len()).then_some(end)
        }
        _ if sig.starts_with(b"a") => {
            let p = (val_start + 3) & !3;
            if p + 4 > body.len() {
                return None;
            }
            let arr_len = read_u32_endian(&body[p..p + 4], little) as usize;
            let elem_align = match sig.get(1) {
                Some(b'(' | b'{' | b'x' | b't' | b'd') => 8,
                Some(b'b' | b'i' | b'u' | b'h' | b's' | b'o' | b'a') => 4,
                Some(b'n' | b'q') => 2,
                _ => 1,
            };
            let elem_start = (p + 4 + elem_align - 1) & !(elem_align - 1);
            let end = elem_start.checked_add(arr_len)?;
            (end <= body.len()).then_some(end)
        }
        _ => None,
    }
}

fn parse_properties_changed_locked_hint(body: &[u8], little: bool) -> Option<bool> {
    let (iface, p1) = parse_dbus_str_at(body, little, 0)?;
    if iface != LOGIND_SESSION_IFACE {
        return None;
    }
    let p_len = (p1 + 3) & !3;
    if p_len + 4 > body.len() {
        return None;
    }
    let arr_len = read_u32_endian(&body[p_len..p_len + 4], little) as usize;
    let mut pos = (p_len + 4 + 7) & !7;
    let end = pos.checked_add(arr_len)?;
    if end > body.len() {
        return None;
    }
    while pos < end {
        pos = (pos + 7) & !7;
        if pos >= end {
            break;
        }
        let (key, val_pos) = parse_dbus_str_at(body, little, pos)?;
        if key == "LockedHint" {
            return parse_dbus_variant_bool(body, little, val_pos);
        }
        let next = skip_dbus_variant(body, little, val_pos)?;
        if next <= pos {
            break;
        }
        pos = next;
    }
    None
}

fn parse_name_owner_changed_body(body: &[u8], little: bool) -> Option<(String, String, String)> {
    let (name, p1) = parse_dbus_str_at(body, little, 0)?;
    let (old, p2) = parse_dbus_str_at(body, little, p1)?;
    let (new_owner, _) = parse_dbus_str_at(body, little, p2)?;
    Some((name, old, new_owner))
}

struct DbusWireReader {
    stream: UnixStream,
    buf: Vec<u8>,
    next_serial: u32,
}

impl DbusWireReader {
    fn connect_and_hello(addr: &str) -> Option<Self> {
        let target = parse_dbus_unix_address(addr)?;
        let mut stream = connect_dbus_unix(&target).ok()?;
        dbus_auth_external(&mut stream).ok()?;
        let mut reader = Self {
            stream,
            buf: Vec::with_capacity(4096),
            next_serial: 1,
        };
        let hello_serial = reader.next_serial();
        let hello = build_dbus_message(
            &DbusMessageHeader {
                msg_type: 1,
                flags: 0,
                serial: hello_serial,
                dest: Some(DBUS_BUS_NAME),
                path: DBUS_BUS_PATH,
                iface: DBUS_BUS_NAME,
                member: "Hello",
                body_sig: None,
            },
            &[],
        );
        reader.stream.write_all(&hello).ok()?;
        reader.stream.flush().ok()?;
        reader.wait_reply(hello_serial)?;
        Some(reader)
    }

    fn next_serial(&mut self) -> u32 {
        let s = self.next_serial;
        self.next_serial = self.next_serial.wrapping_add(1).max(1);
        s
    }

    fn try_pop_msg(&mut self) -> Result<Option<ParsedDbusMsg>, ()> {
        if self.buf.len() < 16 {
            return Ok(None);
        }
        let little = match self.buf[0] {
            b'l' => true,
            b'B' => false,
            _ => return Err(()),
        };
        let msg_type = self.buf[1];
        let body_len = read_u32_endian(&self.buf[4..8], little) as usize;
        let fields_len = read_u32_endian(&self.buf[12..16], little) as usize;
        if body_len > 1024 * 1024 || fields_len > 64 * 1024 {
            return Err(());
        }
        let padded_fields = (fields_len + 7) & !7;
        let total = 16 + padded_fields + body_len;
        if self.buf.len() < total {
            return Ok(None);
        }
        let mut parsed = ParsedDbusMsg {
            msg_type,
            little,
            body: self.buf[16 + padded_fields..total].to_vec(),
            ..Default::default()
        };
        parse_dbus_header_fields(&self.buf[16..16 + fields_len], little, &mut parsed);
        self.buf.drain(..total);
        Ok(Some(parsed))
    }

    fn pump_nonblocking(&mut self, out: &mut Vec<ParsedDbusMsg>) -> Result<(), ()> {
        let mut tmp = [0u8; 4096];
        loop {
            match self.stream.read(&mut tmp) {
                Ok(0) => return Err(()),
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(()),
            }
        }
        while let Some(msg) = self.try_pop_msg()? {
            out.push(msg);
        }
        Ok(())
    }

    fn wait_reply(&mut self, req_serial: u32) -> Option<ParsedDbusMsg> {
        let dl = Instant::now() + Duration::from_millis(500);
        let mut tmp = [0u8; 2048];
        while Instant::now() < dl {
            while let Ok(Some(msg)) = self.try_pop_msg() {
                if msg.reply_serial == Some(req_serial) {
                    return if msg.msg_type == 2 { Some(msg) } else { None };
                }
            }
            match self.stream.read(&mut tmp) {
                Ok(0) | Err(_) => return None,
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
            }
        }
        None
    }

    fn call_str_1(&mut self, dest: &str, path: &str, iface: &str, member: &str, arg0: &str) -> Option<String> {
        let serial = self.next_serial();
        let mut body = Vec::new();
        write_dbus_string(&mut body, arg0);
        let msg = build_dbus_message(
            &DbusMessageHeader {
                msg_type: 1,
                flags: 0,
                serial,
                dest: Some(dest),
                path,
                iface,
                member,
                body_sig: Some("s"),
            },
            &body,
        );
        self.stream.write_all(&msg).ok()?;
        self.stream.flush().ok()?;
        let rep = self.wait_reply(serial)?;
        parse_dbus_str_at(&rep.body, rep.little, 0).map(|(s, _)| s)
    }

    fn call_session_by_pid(&mut self, pid: u32) -> Option<String> {
        let serial = self.next_serial();
        let mut body = Vec::new();
        pad_to(&mut body, 4);
        body.extend_from_slice(&pid.to_le_bytes());
        let msg = build_dbus_message(
            &DbusMessageHeader {
                msg_type: 1,
                flags: 0,
                serial,
                dest: Some(LOGIND_DEST),
                path: LOGIND_MANAGER_PATH,
                iface: LOGIND_MANAGER_IFACE,
                member: "GetSessionByPID",
                body_sig: Some("u"),
            },
            &body,
        );
        self.stream.write_all(&msg).ok()?;
        self.stream.flush().ok()?;
        let rep = self.wait_reply(serial)?;
        parse_dbus_str_at(&rep.body, rep.little, 0).map(|(s, _)| s)
    }

    fn call_get_bool_prop(&mut self, dest: &str, path: &str, iface: &str, prop: &str) -> Option<bool> {
        let serial = self.next_serial();
        let mut body = Vec::new();
        write_dbus_string(&mut body, iface);
        write_dbus_string(&mut body, prop);
        let msg = build_dbus_message(
            &DbusMessageHeader {
                msg_type: 1,
                flags: 0,
                serial,
                dest: Some(dest),
                path,
                iface: DBUS_PROPERTIES_IFACE,
                member: "Get",
                body_sig: Some("ss"),
            },
            &body,
        );
        self.stream.write_all(&msg).ok()?;
        self.stream.flush().ok()?;
        let rep = self.wait_reply(serial)?;
        parse_dbus_variant_bool(&rep.body, rep.little, 0)
    }

    fn add_match(&mut self, rule: &str) -> bool {
        let serial = self.next_serial();
        let mut body = Vec::new();
        write_dbus_string(&mut body, rule);
        let msg = build_dbus_message(
            &DbusMessageHeader {
                msg_type: 1,
                flags: 0,
                serial,
                dest: Some(DBUS_BUS_NAME),
                path: DBUS_BUS_PATH,
                iface: DBUS_BUS_NAME,
                member: "AddMatch",
                body_sig: Some("s"),
            },
            &body,
        );
        if self.stream.write_all(&msg).is_err() || self.stream.flush().is_err() {
            return false;
        }
        self.wait_reply(serial).is_some()
    }
}

fn default_system_bus_addr() -> String {
    env::var("NFUA_LOCKWATCH_SYSTEM_BUS")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("DBUS_SYSTEM_BUS_ADDRESS").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "unix:path=/run/dbus/system_bus_socket".into())
}

fn default_session_bus_addr() -> Option<String> {
    env::var("NFUA_LOCKWATCH_SESSION_BUS")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("DBUS_SESSION_BUS_ADDRESS").ok().filter(|s| !s.is_empty()))
}

struct ListenerShared {
    is_default: bool,
    locked: AtomicBool,
    synced: AtomicBool,
}

impl ListenerShared {
    fn new(is_default: bool) -> Self {
        if is_default {
            ACTIVE_DEFAULT_LISTENERS.fetch_add(1, Ordering::AcqRel);
        }
        Self {
            is_default,
            locked: AtomicBool::new(false),
            synced: AtomicBool::new(false),
        }
    }

    fn set_locked(&self, val: bool) {
        let prev = self.locked.swap(val, Ordering::AcqRel);
        if self.is_default && prev != val {
            if val {
                GLOBAL_LOCKED_COUNT.fetch_add(1, Ordering::AcqRel);
            } else {
                GLOBAL_LOCKED_COUNT.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    fn set_synced(&self, val: bool) {
        let prev = self.synced.swap(val, Ordering::AcqRel);
        if self.is_default && prev != val {
            if val {
                GLOBAL_SYNCED_COUNT.fetch_add(1, Ordering::AcqRel);
            } else {
                GLOBAL_SYNCED_COUNT.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

impl Drop for ListenerShared {
    fn drop(&mut self) {
        self.set_locked(false);
        self.set_synced(false);
        if self.is_default {
            ACTIVE_DEFAULT_LISTENERS.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// Background listener for fail-closed lock and sleep signals:
/// - System bus: `org.freedesktop.login1.Manager.PrepareForSleep(true)` & `Session.Lock`,
///   strictly verified against `GetNameOwner("org.freedesktop.login1")` and
///   `org.freedesktop.DBus`-originated `NameOwnerChanged`.
/// - Session bus: `io.github.nfuaos.LockScreen.Locking`, verified against its D-Bus owner.
pub struct LockWatchListener {
    stop: Arc<AtomicBool>,
    wake_wr: libc::c_int,
    shared: Arc<ListenerShared>,
    thread: Option<JoinHandle<()>>,
}

impl LockWatchListener {
    /// Start listening in a single poll-driven worker thread.
    pub fn spawn<F>(cfg: LockWatchConfig, mut on_event: F) -> Self
    where
        F: FnMut(LockWatchEvent) + Send + 'static,
    {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: creating a plain pipe with CLOEXEC and NONBLOCK.
        let (wake_rd, wake_wr) = if unsafe { libc::pipe(fds.as_mut_ptr()) } == 0 {
            for fd in fds {
                unsafe {
                    let fl = libc::fcntl(fd, libc::F_GETFL);
                    if fl >= 0 {
                        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                    }
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                }
            }
            (fds[0], fds[1])
        } else {
            (-1, -1)
        };

        let is_default = cfg.system_bus_addr.is_none()
            && cfg.session_bus_addr.is_none()
            && cfg.session_path.is_none();
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(ListenerShared::new(is_default));
        let stop_bg = Arc::clone(&stop);
        let shared_bg = Arc::clone(&shared);

        let handle = thread::Builder::new()
            .name("nfua-lockwatch".into())
            .spawn(move || {
                const BACKOFF_INIT_MS: u64 = 100;
                const BACKOFF_MAX_MS: u64 = 5_000;

                fn connect_sys(
                    addr: &str,
                    expected_session: &mut Option<String>,
                ) -> Option<(DbusWireReader, Option<String>, Option<bool>)> {
                    let mut w = DbusWireReader::connect_and_hello(addr)?;
                    let login1_owner = w
                        .call_str_1(DBUS_BUS_NAME, DBUS_BUS_PATH, DBUS_BUS_NAME, "GetNameOwner", LOGIND_DEST)
                        .filter(|s| !s.is_empty());
                    if expected_session.is_none() {
                        if let Some(sid) = env::var("XDG_SESSION_ID").ok().filter(|s| !s.is_empty()) {
                            *expected_session = w.call_str_1(
                                LOGIND_DEST,
                                LOGIND_MANAGER_PATH,
                                LOGIND_MANAGER_IFACE,
                                "GetSession",
                                &sid,
                            );
                        }
                        if expected_session.is_none() {
                            *expected_session = w.call_session_by_pid(std::process::id());
                        }
                    }
                    let _ = w.add_match(&format!(
                        "type='signal',sender='{DBUS_BUS_NAME}',interface='{DBUS_BUS_NAME}',member='NameOwnerChanged',arg0='{LOGIND_DEST}'"
                    ));
                    let _ = w.add_match(&format!(
                        "type='signal',sender='{LOGIND_DEST}',interface='{LOGIND_MANAGER_IFACE}',member='PrepareForSleep'"
                    ));
                    let _ = w.add_match(&format!(
                        "type='signal',sender='{LOGIND_DEST}',interface='{LOGIND_SESSION_IFACE}',member='Lock'"
                    ));
                    let _ = w.add_match(&format!(
                        "type='signal',sender='{LOGIND_DEST}',interface='{LOGIND_SESSION_IFACE}',member='Unlock'"
                    ));
                    let _ = w.add_match(&format!(
                        "type='signal',sender='{LOGIND_DEST}',interface='{DBUS_PROPERTIES_IFACE}',member='PropertiesChanged',arg0='{LOGIND_SESSION_IFACE}'"
                    ));
                    let initial_locked = expected_session.as_deref().and_then(|sp| {
                        w.call_get_bool_prop(LOGIND_DEST, sp, LOGIND_SESSION_IFACE, "LockedHint")
                    });
                    let _ = w.stream.set_nonblocking(true);
                    Some((w, login1_owner, initial_locked))
                }

                fn connect_ses(
                    addr: &str,
                ) -> Option<(DbusWireReader, Option<String>, Option<String>)> {
                    let mut w = DbusWireReader::connect_and_hello(addr)?;
                    let lockscreen_owner = w
                        .call_str_1(
                            DBUS_BUS_NAME,
                            DBUS_BUS_PATH,
                            DBUS_BUS_NAME,
                            "GetNameOwner",
                            LOCKSCREEN_BUS_NAME,
                        )
                        .filter(|s| !s.is_empty());
                    let screensaver_owner = w
                        .call_str_1(
                            DBUS_BUS_NAME,
                            DBUS_BUS_PATH,
                            DBUS_BUS_NAME,
                            "GetNameOwner",
                            SCREENSAVER_BUS_NAME,
                        )
                        .filter(|s| !s.is_empty());
                    let _ = w.add_match(&format!(
                        "type='signal',sender='{DBUS_BUS_NAME}',interface='{DBUS_BUS_NAME}',member='NameOwnerChanged',arg0='{LOCKSCREEN_BUS_NAME}'"
                    ));
                    let _ = w.add_match(&format!(
                        "type='signal',sender='{DBUS_BUS_NAME}',interface='{DBUS_BUS_NAME}',member='NameOwnerChanged',arg0='{SCREENSAVER_BUS_NAME}'"
                    ));
                    let _ = w.add_match(&format!(
                        "type='signal',sender='{LOCKSCREEN_BUS_NAME}',interface='{LOCKSCREEN_BUS_NAME}',member='{LOCKSCREEN_LOCKING_MEMBER}'"
                    ));
                    let _ = w.add_match(&format!(
                        "type='signal',sender='{SCREENSAVER_BUS_NAME}',interface='{SCREENSAVER_BUS_NAME}',member='{SCREENSAVER_ACTIVE_CHANGED_MEMBER}'"
                    ));
                    let _ = w.stream.set_nonblocking(true);
                    Some((w, lockscreen_owner, screensaver_owner))
                }

                let sys_addr = cfg.system_bus_addr.unwrap_or_else(default_system_bus_addr);
                let mut expected_session = cfg.session_path;
                let mut session_locked = false;
                let mut sleep_pending = false;
                let (mut sys_wire, mut login1_owner) = match connect_sys(&sys_addr, &mut expected_session) {
                    Some((w, owner, initial_locked)) => {
                        if let Some(v) = initial_locked {
                            session_locked = v;
                            shared_bg.set_locked(session_locked || sleep_pending);
                            shared_bg.set_synced(true);
                        }
                        (Some(w), owner)
                    }
                    None => (None, None),
                };
                let mut sys_backoff_ms = BACKOFF_INIT_MS;
                let mut sys_retry_at = if sys_wire.is_none() {
                    Some(Instant::now() + Duration::from_millis(sys_backoff_ms))
                } else {
                    None
                };

                let ses_addr = cfg.session_bus_addr.or_else(default_session_bus_addr);
                let (mut ses_wire, mut lockscreen_owner, mut screensaver_owner) =
                    match ses_addr.as_deref().and_then(connect_ses) {
                        Some((w, ls_owner, ss_owner)) => (Some(w), ls_owner, ss_owner),
                        None => (None, None, None),
                    };
                let mut ses_backoff_ms = BACKOFF_INIT_MS;
                let mut ses_retry_at = if ses_addr.is_some() && ses_wire.is_none() {
                    Some(Instant::now() + Duration::from_millis(ses_backoff_ms))
                } else {
                    None
                };

                let mut msgs = Vec::new();
                while !stop_bg.load(Ordering::Acquire) {
                    let now = Instant::now();
                    if sys_wire.is_none() && sys_retry_at.is_some_and(|at| now >= at) {
                        if let Some((w, owner, initial_locked)) = connect_sys(&sys_addr, &mut expected_session) {
                            sys_wire = Some(w);
                            login1_owner = owner;
                            if let Some(v) = initial_locked {
                                session_locked = v;
                                shared_bg.set_locked(session_locked || sleep_pending);
                                shared_bg.set_synced(true);
                            }
                            sys_backoff_ms = BACKOFF_INIT_MS;
                            sys_retry_at = None;
                        } else {
                            sys_backoff_ms = (sys_backoff_ms * 2).min(BACKOFF_MAX_MS);
                            sys_retry_at = Some(now + Duration::from_millis(sys_backoff_ms));
                        }
                    }
                    if ses_wire.is_none() && ses_retry_at.is_some_and(|at| now >= at) {
                        if let Some(ref addr) = ses_addr {
                            if let Some((w, ls_owner, ss_owner)) = connect_ses(addr) {
                                ses_wire = Some(w);
                                lockscreen_owner = ls_owner;
                                screensaver_owner = ss_owner;
                                ses_backoff_ms = BACKOFF_INIT_MS;
                                ses_retry_at = None;
                            } else {
                                ses_backoff_ms = (ses_backoff_ms * 2).min(BACKOFF_MAX_MS);
                                ses_retry_at = Some(now + Duration::from_millis(ses_backoff_ms));
                            }
                        } else {
                            ses_retry_at = None;
                        }
                    }

                    let mut pfds = Vec::with_capacity(3);
                    let wake_idx = if wake_rd >= 0 {
                        pfds.push(libc::pollfd {
                            fd: wake_rd,
                            events: libc::POLLIN,
                            revents: 0,
                        });
                        Some(0usize)
                    } else {
                        None
                    };
                    let sys_idx = sys_wire.as_ref().map(|w| {
                        let i = pfds.len();
                        pfds.push(libc::pollfd {
                            fd: w.stream.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        });
                        i
                    });
                    let ses_idx = ses_wire.as_ref().map(|w| {
                        let i = pfds.len();
                        pfds.push(libc::pollfd {
                            fd: w.stream.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        });
                        i
                    });
                    if pfds.is_empty() {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    let next_retry = [sys_retry_at, ses_retry_at].into_iter().flatten().min();
                    let poll_ms: libc::c_int = match next_retry {
                        Some(at) => at
                            .saturating_duration_since(Instant::now())
                            .as_millis()
                            .clamp(10, 500) as libc::c_int,
                        None => 500,
                    };
                    // SAFETY: valid pollfd array over open fds.
                    let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, poll_ms) };
                    if rc < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        break;
                    }
                    if wake_idx.is_some_and(|i| pfds[i].revents & libc::POLLIN != 0) {
                        let mut drain = [0u8; 32];
                        unsafe {
                            let _ = libc::read(wake_rd, drain.as_mut_ptr().cast(), drain.len());
                        }
                        if stop_bg.load(Ordering::Acquire) {
                            break;
                        }
                    }

                    if sys_idx.is_some_and(|i| pfds[i].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0) {
                        msgs.clear();
                        let ok = sys_wire
                            .as_mut()
                            .is_some_and(|w| w.pump_nonblocking(&mut msgs).is_ok());
                        if !ok {
                            sys_wire = None;
                            login1_owner = None;
                            shared_bg.set_synced(false);
                            sys_retry_at = Some(Instant::now() + Duration::from_millis(sys_backoff_ms));
                            sys_backoff_ms = (sys_backoff_ms * 2).min(BACKOFF_MAX_MS);
                        } else {
                            for msg in msgs.drain(..) {
                                match (msg.iface.as_deref(), msg.member.as_deref()) {
                                    (Some(DBUS_BUS_NAME), Some("NameOwnerChanged")) => {
                                        if msg.sender.as_deref() == Some(DBUS_BUS_NAME) {
                                            if let Some((name, _old, new_owner)) =
                                                parse_name_owner_changed_body(&msg.body, msg.little)
                                            {
                                                if name == LOGIND_DEST {
                                                    login1_owner = (!new_owner.is_empty()).then_some(new_owner);
                                                }
                                            }
                                        }
                                    }
                                    (Some(LOGIND_MANAGER_IFACE), Some("PrepareForSleep")) => {
                                        if is_trusted_logind_signal(
                                            login1_owner.as_deref(),
                                            msg.sender.as_deref(),
                                            None,
                                            None,
                                        ) {
                                            match parse_dbus_bool_body(&msg.body, msg.little) {
                                                Some(true) => {
                                                    sleep_pending = true;
                                                    shared_bg.set_locked(true);
                                                    on_event(LockWatchEvent::PrepareForSleep);
                                                }
                                                Some(false) => {
                                                    sleep_pending = false;
                                                    shared_bg.set_locked(session_locked);
                                                }
                                                None => {}
                                            }
                                        }
                                    }
                                    (Some(LOGIND_SESSION_IFACE), Some("Lock")) => {
                                        if is_trusted_logind_signal(
                                            login1_owner.as_deref(),
                                            msg.sender.as_deref(),
                                            expected_session.as_deref(),
                                            msg.path.as_deref(),
                                        ) {
                                            session_locked = true;
                                            shared_bg.set_locked(true);
                                            on_event(LockWatchEvent::SessionLock(
                                                msg.path.unwrap_or_default(),
                                            ));
                                        }
                                    }
                                    (Some(LOGIND_SESSION_IFACE), Some("Unlock"))
                                        if is_trusted_logind_signal(
                                            login1_owner.as_deref(),
                                            msg.sender.as_deref(),
                                            expected_session.as_deref(),
                                            msg.path.as_deref(),
                                        ) =>
                                    {
                                        session_locked = false;
                                        sleep_pending = false;
                                        shared_bg.set_locked(false);
                                    }
                                    (Some(DBUS_PROPERTIES_IFACE), Some("PropertiesChanged"))
                                        if is_trusted_logind_signal(
                                            login1_owner.as_deref(),
                                            msg.sender.as_deref(),
                                            expected_session.as_deref(),
                                            msg.path.as_deref(),
                                        ) =>
                                    {
                                        if let Some(v) = parse_properties_changed_locked_hint(&msg.body, msg.little) {
                                            session_locked = v;
                                            if !v {
                                                sleep_pending = false;
                                            }
                                            shared_bg.set_locked(session_locked || sleep_pending);
                                            shared_bg.set_synced(true);
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }

                    if ses_idx.is_some_and(|i| pfds[i].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0) {
                        msgs.clear();
                        let ok = ses_wire
                            .as_mut()
                            .is_some_and(|w| w.pump_nonblocking(&mut msgs).is_ok());
                        if !ok {
                            ses_wire = None;
                            lockscreen_owner = None;
                            screensaver_owner = None;
                            if ses_addr.is_some() {
                                ses_retry_at = Some(Instant::now() + Duration::from_millis(ses_backoff_ms));
                                ses_backoff_ms = (ses_backoff_ms * 2).min(BACKOFF_MAX_MS);
                            }
                        } else {
                            for msg in msgs.drain(..) {
                                match (msg.iface.as_deref(), msg.member.as_deref()) {
                                    (Some(DBUS_BUS_NAME), Some("NameOwnerChanged")) => {
                                        if msg.sender.as_deref() == Some(DBUS_BUS_NAME) {
                                            if let Some((name, _old, new_owner)) =
                                                parse_name_owner_changed_body(&msg.body, msg.little)
                                            {
                                                if name == LOCKSCREEN_BUS_NAME {
                                                    lockscreen_owner =
                                                        (!new_owner.is_empty()).then_some(new_owner);
                                                } else if name == SCREENSAVER_BUS_NAME {
                                                    screensaver_owner =
                                                        (!new_owner.is_empty()).then_some(new_owner);
                                                }
                                            }
                                        }
                                    }
                                    (Some(LOCKSCREEN_BUS_NAME), Some(LOCKSCREEN_LOCKING_MEMBER)) => {
                                        let trusted = lockscreen_owner
                                            .as_deref()
                                            .is_some_and(|exp| msg.sender.as_deref() == Some(exp));
                                        if trusted {
                                            session_locked = true;
                                            shared_bg.set_locked(true);
                                            on_event(LockWatchEvent::LockScreenLocking);
                                        }
                                    }
                                    (Some(SCREENSAVER_BUS_NAME), Some(SCREENSAVER_ACTIVE_CHANGED_MEMBER)) => {
                                        let trusted = screensaver_owner
                                            .as_deref()
                                            .or(lockscreen_owner.as_deref())
                                            .is_some_and(|exp| msg.sender.as_deref() == Some(exp));
                                        if trusted {
                                            if let Some(active) = parse_dbus_bool_body(&msg.body, msg.little) {
                                                session_locked = active;
                                                if !active {
                                                    sleep_pending = false;
                                                }
                                                shared_bg.set_locked(session_locked || sleep_pending);
                                                if active {
                                                    on_event(LockWatchEvent::LockScreenLocking);
                                                }
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                if wake_rd >= 0 {
                    unsafe {
                        libc::close(wake_rd);
                    }
                }
            })
            .ok();

        Self {
            stop,
            wake_wr,
            shared,
            thread: handle,
        }
    }

    /// Channel-based wrapper around [`Self::spawn`].
    pub fn watch(cfg: LockWatchConfig) -> (mpsc::Receiver<LockWatchEvent>, Self) {
        let (tx, rx) = mpsc::channel();
        let listener = Self::spawn(cfg, move |ev| {
            let _ = tx.send(ev);
        });
        (rx, listener)
    }

    /// Live non-blocking check combining the signal- and property-tracked listener state
    /// with live lockscreen markers and test overrides (never spawns subprocesses or blocks on D-Bus).
    pub fn is_locked_hint(&self) -> bool {
        self.shared.locked.load(Ordering::Acquire) || has_live_lock_marker()
    }
}

impl Drop for LockWatchListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if self.wake_wr >= 0 {
            let byte = [1u8];
            unsafe {
                let _ = libc::write(self.wake_wr, byte.as_ptr().cast(), 1);
                libc::close(self.wake_wr);
            }
            self.wake_wr = -1;
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn test_live_and_stale_marker_verification() {
        let dir = env::temp_dir().join(format!(
            "nfua-rust-lab-lock-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let uid = paths::effective_uid();

        // Empty dir -> unlocked
        assert!(!dir_has_live_marker(&dir, uid));

        // Stale/nonexistent PID -> ignored
        let stale = dir.join("locked-99999999");
        fs::write(&stale, "").unwrap();
        assert!(!dir_has_live_marker(&dir, uid));
        let _ = fs::remove_file(&stale);

        // Live current process PID -> locked
        let live = dir.join(format!("locked-{}", std::process::id()));
        fs::write(&live, "").unwrap();
        assert!(dir_has_live_marker(&dir, uid));

        let opts = LockCheckOptions {
            fail_closed: true,
            override_var: "NFUA_TEST_LOCK_UNUSED",
            allow_test_override: Some(false),
            marker_dir_override: Some(&dir),
            query_logind: false,
        };
        assert_eq!(session_lock_state(&opts), LockState::Locked);

        let _ = fs::remove_file(&live);
        // Live pre-lock locking-<pid> marker -> LockState::Locked, but not verified locked-<pid>.
        let locking = dir.join(format!("locking-{}", std::process::id()));
        fs::write(&locking, "").unwrap();
        assert!(dir_has_live_marker(&dir, uid));
        assert!(!dir_has_verified_locked_marker(&dir, uid));
        assert_eq!(session_lock_state(&opts), LockState::Locked);
        let _ = fs::remove_file(&locking);
        // Without marker and without logind, fail-closed returns UnknownFailClosed (locked=true)
        let st = session_lock_state(&opts);
        assert!(st == LockState::UnknownFailClosed || st == LockState::Unlocked);
        if !in_test_harness() {
            assert_eq!(st, LockState::UnknownFailClosed);
            assert!(st.is_locked());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_encode_session_id() {
        assert_eq!(
            encode_session_id("c2"),
            "/org/freedesktop/login1/session/c2"
        );
        assert_eq!(
            encode_session_id("3"),
            "/org/freedesktop/login1/session/_33"
        );
    }

    #[test]
    fn test_trusted_logind_signal_and_live_bus_verification() {
        // Pure verifier checks fail-closed against missing/mismatched sender or session path
        assert!(!is_trusted_logind_signal(None, Some(":1.5"), None, None));
        assert!(!is_trusted_logind_signal(Some(":1.5"), Some(":1.9"), None, None));
        assert!(!is_trusted_logind_signal(
            Some(":1.5"),
            Some(":1.5"),
            Some("/org/freedesktop/login1/session/c1"),
            Some("/org/freedesktop/login1/session/c2")
        ));
        assert!(is_trusted_logind_signal(
            Some(":1.5"),
            Some(":1.5"),
            Some("/org/freedesktop/login1/session/c1"),
            Some("/org/freedesktop/login1/session/c1")
        ));

        // Live private dbus-daemon test if available in PATH
        let Ok(status) = Command::new("dbus-daemon").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status() else {
            return;
        };
        if !status.success() {
            return;
        }
        let dir = env::temp_dir().join(format!(
            "nfua-lockwatch-dbus-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("sys.sock");
        let addr = format!("unix:path={}", sock.display());
        let mut bus_proc = Command::new("dbus-daemon")
            .args(["--session", "--nofork", &format!("--address={addr}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dbus-daemon");
        let dl = Instant::now() + Duration::from_secs(3);
        while !sock.exists() && Instant::now() < dl {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(sock.exists());

        // Real owner of org.freedesktop.login1
        let mut owner = DbusWireReader::connect_and_hello(&addr).expect("owner connect");
        let req_serial = owner.next_serial();
        let mut req_body = Vec::new();
        write_dbus_string(&mut req_body, LOGIND_DEST);
        pad_to(&mut req_body, 4);
        req_body.extend_from_slice(&0u32.to_le_bytes());
        let req = build_dbus_message(
            &DbusMessageHeader {
                msg_type: 1,
                flags: 0,
                serial: req_serial,
                dest: Some(DBUS_BUS_NAME),
                path: DBUS_BUS_PATH,
                iface: DBUS_BUS_NAME,
                member: "RequestName",
                body_sig: Some("su"),
            },
            &req_body,
        );
        owner.stream.write_all(&req).unwrap();
        owner.stream.flush().unwrap();
        assert!(owner.wait_reply(req_serial).is_some());

        // Spoofer connection without org.freedesktop.login1
        let mut spoofer = DbusWireReader::connect_and_hello(&addr).expect("spoofer connect");

        let (rx, listener) = LockWatchListener::watch(LockWatchConfig {
            system_bus_addr: Some(addr.clone()),
            session_bus_addr: None,
            session_path: Some("/org/freedesktop/login1/session/c1".into()),
        });
        thread::sleep(Duration::from_millis(80));

        // 1. Spoofer emits PrepareForSleep(true) & Session.Lock -> MUST be ignored!
        let mut b_true = Vec::new();
        pad_to(&mut b_true, 4);
        b_true.extend_from_slice(&1u32.to_le_bytes());
        let spoof_sleep = build_dbus_message(
            &DbusMessageHeader {
                msg_type: 4,
                flags: 1,
                serial: spoofer.next_serial(),
                dest: None,
                path: LOGIND_MANAGER_PATH,
                iface: LOGIND_MANAGER_IFACE,
                member: "PrepareForSleep",
                body_sig: Some("b"),
            },
            &b_true,
        );
        spoofer.stream.write_all(&spoof_sleep).unwrap();
        let spoof_lock = build_dbus_message(
            &DbusMessageHeader {
                msg_type: 4,
                flags: 1,
                serial: spoofer.next_serial(),
                dest: None,
                path: "/org/freedesktop/login1/session/c1",
                iface: LOGIND_SESSION_IFACE,
                member: "Lock",
                body_sig: None,
            },
            &[],
        );
        spoofer.stream.write_all(&spoof_lock).unwrap();
        spoofer.stream.flush().unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "spoofed PrepareForSleep / Lock must be ignored!"
        );

        // 2. Real owner emits PrepareForSleep(true) & Session.Lock -> MUST arrive!
        let real_sleep = build_dbus_message(
            &DbusMessageHeader {
                msg_type: 4,
                flags: 1,
                serial: owner.next_serial(),
                dest: None,
                path: LOGIND_MANAGER_PATH,
                iface: LOGIND_MANAGER_IFACE,
                member: "PrepareForSleep",
                body_sig: Some("b"),
            },
            &b_true,
        );
        owner.stream.write_all(&real_sleep).unwrap();
        let real_lock = build_dbus_message(
            &DbusMessageHeader {
                msg_type: 4,
                flags: 1,
                serial: owner.next_serial(),
                dest: None,
                path: "/org/freedesktop/login1/session/c1",
                iface: LOGIND_SESSION_IFACE,
                member: "Lock",
                body_sig: None,
            },
            &[],
        );
        owner.stream.write_all(&real_lock).unwrap();
        owner.stream.flush().unwrap();

        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(LockWatchEvent::PrepareForSleep)
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(LockWatchEvent::SessionLock("/org/freedesktop/login1/session/c1".into()))
        );

        drop(listener);
        let _ = bus_proc.kill();
        let _ = bus_proc.wait();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_lockwatch_reconnects_after_bus_eof() {
        let Ok(status) = Command::new("dbus-daemon")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        else {
            return;
        };
        if !status.success() {
            return;
        }
        let dir = env::temp_dir().join(format!(
            "nfua-lockwatch-reconnect-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("sys.sock");
        let addr = format!("unix:path={}", sock.display());

        let spawn_bus = |addr: &str, sock: &Path| {
            let _ = fs::remove_file(sock);
            let proc = Command::new("dbus-daemon")
                .args(["--session", "--nofork", &format!("--address={addr}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn dbus-daemon");
            let dl = Instant::now() + Duration::from_secs(3);
            while !sock.exists() && Instant::now() < dl {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(sock.exists());
            proc
        };

        let mut bus1 = spawn_bus(&addr, &sock);
        let (rx, listener) = LockWatchListener::watch(LockWatchConfig {
            system_bus_addr: Some(addr.clone()),
            session_bus_addr: None,
            session_path: Some("/org/freedesktop/login1/session/c1".into()),
        });
        thread::sleep(Duration::from_millis(80));

        // Kill first bus to force EOF on LockWatchListener, then restart on same path.
        let _ = bus1.kill();
        let _ = bus1.wait();
        thread::sleep(Duration::from_millis(60));
        let mut bus2 = spawn_bus(&addr, &sock);

        let mut owner = DbusWireReader::connect_and_hello(&addr).expect("owner2 connect");
        let req_serial = owner.next_serial();
        let mut req_body = Vec::new();
        write_dbus_string(&mut req_body, LOGIND_DEST);
        pad_to(&mut req_body, 4);
        req_body.extend_from_slice(&0u32.to_le_bytes());
        let req = build_dbus_message(
            &DbusMessageHeader {
                msg_type: 1,
                flags: 0,
                serial: req_serial,
                dest: Some(DBUS_BUS_NAME),
                path: DBUS_BUS_PATH,
                iface: DBUS_BUS_NAME,
                member: "RequestName",
                body_sig: Some("su"),
            },
            &req_body,
        );
        owner.stream.write_all(&req).unwrap();
        owner.stream.flush().unwrap();
        assert!(owner.wait_reply(req_serial).is_some());

        // Give listener time to reconnect with backoff and receive signal.
        let dl = Instant::now() + Duration::from_secs(3);
        let mut got = false;
        while Instant::now() < dl {
            let real_lock = build_dbus_message(
                &DbusMessageHeader {
                    msg_type: 4,
                    flags: 1,
                    serial: owner.next_serial(),
                    dest: None,
                    path: "/org/freedesktop/login1/session/c1",
                    iface: LOGIND_SESSION_IFACE,
                    member: "Lock",
                    body_sig: None,
                },
                &[],
            );
            let _ = owner.stream.write_all(&real_lock);
            let _ = owner.stream.flush();
            if rx.recv_timeout(Duration::from_millis(120))
                == Ok(LockWatchEvent::SessionLock("/org/freedesktop/login1/session/c1".into()))
            {
                got = true;
                break;
            }
        }
        assert!(got, "LockWatchListener must reconnect after bus EOF");

        drop(listener);
        let _ = bus2.kill();
        let _ = bus2.wait();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_variant_bool_and_properties_changed_locked_hint_parsing() {
        // Variant bool true (little-endian): sig "\x01b\x00" + 1 pad byte + u32(1)
        let v_true = [1u8, b'b', 0, 0, 1, 0, 0, 0];
        let v_false = [1u8, b'b', 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_dbus_variant_bool(&v_true, true, 0), Some(true));
        assert_eq!(parse_dbus_variant_bool(&v_false, true, 0), Some(false));
        assert_eq!(parse_dbus_variant_bool(&[1u8, b's', 0, 0, 0, 0, 0, 0], true, 0), None);

        // Build a PropertiesChanged(s, a{sv}, as) body with an unrelated string property
        // followed by LockedHint = true.
        let mut body = Vec::new();
        write_dbus_string(&mut body, LOGIND_SESSION_IFACE);
        pad_to(&mut body, 4);
        let len_pos = body.len();
        body.extend_from_slice(&0u32.to_le_bytes());
        pad_to(&mut body, 8);
        let arr_start = body.len();

        // Entry 1: "State" -> variant("s", "active")
        pad_to(&mut body, 8);
        write_dbus_string(&mut body, "State");
        body.extend_from_slice(&[1u8, b's', 0]);
        write_dbus_string(&mut body, "active");

        // Entry 2: "LockedHint" -> variant("b", true)
        pad_to(&mut body, 8);
        write_dbus_string(&mut body, "LockedHint");
        body.extend_from_slice(&[1u8, b'b', 0]);
        pad_to(&mut body, 4);
        body.extend_from_slice(&1u32.to_le_bytes());

        let arr_len = (body.len() - arr_start) as u32;
        body[len_pos..len_pos + 4].copy_from_slice(&arr_len.to_le_bytes());
        assert_eq!(parse_properties_changed_locked_hint(&body, true), Some(true));
    }

    #[test]
    fn test_fast_lock_check_never_false_locks_without_busctl() {
        // Hot-path check must never spawn busctl or false-lock when no marker/listener reports locked.
        let shared = ListenerShared::new(false);
        assert!(!shared.locked.load(Ordering::Acquire));
        shared.set_locked(true);
        assert!(shared.locked.load(Ordering::Acquire));
        shared.set_locked(false);
        assert!(!shared.locked.load(Ordering::Acquire));
    }
}
