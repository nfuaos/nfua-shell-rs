//! Native `zbus` `org.freedesktop.PolicyKit1.AuthenticationAgent` service & registration.
//!
//! - Exports `org.freedesktop.PolicyKit1.AuthenticationAgent` at
//!   `/org/nfua/PolicyKit1/AuthenticationAgent`.
//! - Registers with `org.freedesktop.PolicyKit1.Authority` (`unix-session` with automatic
//!   fallback to `unix-process`), watches `NameOwnerChanged` to re-register on polkitd restart,
//!   and unregisters cleanly on shutdown.
//! - Keeps `BeginAuthentication` D-Bus calls pending asynchronously until the user authenticates,
//!   cancels, or polkitd sends `CancelAuthentication(cookie)`.
//! - Rejects unauthorized D-Bus senders when an Authority owner is known (P2 #2 security parity).
//! - NEVER registers on the host system polkit authority in test/automation mode!

use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread;

use nfua_common_rs::i18n;
use nfua_common_rs::paths;
use zbus::blocking::connection::Builder as BusBuilder;
use zbus::blocking::Connection as BlockingConnection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{interface, DBusError};

use crate::classify::RawIdentity;
use crate::secret::is_test_mode;

pub const OBJECT_PATH: &str = "/org/nfua/PolicyKit1/AuthenticationAgent";
pub const BUS_AUTHORITY: &str = "org.freedesktop.PolicyKit1";
pub const PATH_AUTHORITY: &str = "/org/freedesktop/PolicyKit1/Authority";
pub const IFACE_AUTHORITY: &str = "org.freedesktop.PolicyKit1.Authority";

#[derive(Debug, DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
pub enum PolkitError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Cancelled(String),
    Failed(String),
}

// ---------------------------------------------------------------------------
// Zero-dependency async oneshot channel for pending BeginAuthentication calls
// ---------------------------------------------------------------------------

type AuthReplyResult = Result<(), (bool, String)>; // Err((is_cancelled, message))

struct OneshotInner {
    value: Option<AuthReplyResult>,
    waker: Option<Waker>,
}

#[derive(Clone)]
pub struct ReplyHandle {
    inner: Arc<Mutex<OneshotInner>>,
}

impl ReplyHandle {
    pub fn complete_ok(&self) {
        self.resolve(Ok(()));
    }

    pub fn cancel(&self, reason: &str) {
        self.resolve(Err((true, reason.to_string())));
    }

    #[allow(dead_code)]
    pub fn fail(&self, reason: &str) {
        self.resolve(Err((false, reason.to_string())));
    }

    fn resolve(&self, res: AuthReplyResult) {
        if let Ok(mut g) = self.inner.lock() {
            if g.value.is_none() {
                g.value = Some(res);
                if let Some(w) = g.waker.take() {
                    w.wake();
                }
            }
        }
    }
}

struct OneshotFuture {
    inner: Arc<Mutex<OneshotInner>>,
}

impl Future for OneshotFuture {
    type Output = AuthReplyResult;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let Ok(mut g) = self.inner.lock() else {
            return Poll::Ready(Err((false, "Internal synchronization error".into())));
        };
        if let Some(val) = g.value.take() {
            Poll::Ready(val)
        } else {
            g.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

fn new_reply_pair() -> (ReplyHandle, OneshotFuture) {
    let inner = Arc::new(Mutex::new(OneshotInner {
        value: None,
        waker: None,
    }));
    (
        ReplyHandle {
            inner: Arc::clone(&inner),
        },
        OneshotFuture { inner },
    )
}

// ---------------------------------------------------------------------------
// AuthRequest & shared queue
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct AuthRequest {
    pub action_id: String,
    pub message: String,
    pub details: HashMap<String, String>,
    pub cookie: String,
    pub identities: Vec<RawIdentity>,
    pub reply: Option<ReplyHandle>,
    /// [`AgentQueue::owner_gen`] when the request was accepted: a request of a previous polkitd
    /// instance is never shown or completed.
    pub owner_gen: u64,
}

impl AuthRequest {
    pub fn complete_ok(&self) {
        if let Some(ref r) = self.reply {
            r.complete_ok();
        }
    }

    pub fn cancel(&self, reason: &str) {
        if let Some(ref r) = self.reply {
            r.cancel(reason);
        }
    }
}

pub const MAX_PENDING_REQUESTS: usize = 16;

pub struct AgentQueue {
    pub pending: VecDeque<AuthRequest>,
    pub cancelled: Vec<String>,
    pub authority_owner: Option<String>,
    pub allow_direct_test_calls: bool,
    pub registered: bool,
    pub last_error: String,
    pub wake_fd: i32,
    /// Bumped whenever the authority's bus owner changes or goes away.
    pub owner_gen: u64,
}

impl AgentQueue {
    pub fn new(wake_fd: i32, allow_direct_test_calls: bool) -> Self {
        Self {
            pending: VecDeque::new(),
            cancelled: Vec::new(),
            authority_owner: None,
            allow_direct_test_calls,
            registered: false,
            last_error: String::new(),
            wake_fd,
            owner_gen: 0,
        }
    }

    /// Whether `req` is still wanted: not cancelled by polkitd and accepted under the current
    /// authority owner. Requests without a D-Bus reply (preview / mock) always are.
    pub fn is_live(&self, req: &AuthRequest) -> bool {
        req.reply.is_none()
            || (req.owner_gen == self.owner_gen && !self.cancelled.contains(&req.cookie))
    }

    /// The authority went away or changed hands: forget the owner, cancel everything queued,
    /// and move to a new generation so the open dialog is ended too.
    pub fn invalidate_owner(&mut self, reason: &str) {
        self.owner_gen = self.owner_gen.wrapping_add(1);
        self.authority_owner = None;
        self.registered = false;
        self.cancel_all(reason);
        self.wake();
    }

    /// Only the authority (or, in tests without one, anybody) may call the agent.
    fn sender_allowed(&self, sender: Option<&str>) -> bool {
        match self.authority_owner {
            Some(ref owner) => sender == Some(owner.as_str()),
            None => self.allow_direct_test_calls,
        }
    }

    pub fn wake(&self) {
        if self.wake_fd >= 0 {
            let b = [1u8];
            // SAFETY: Single-byte write to non-blocking wake pipe.
            unsafe {
                let _ = libc::write(self.wake_fd, b.as_ptr().cast::<libc::c_void>(), 1);
            }
        }
    }

    pub fn try_enqueue(&mut self, mut req: AuthRequest) -> Result<(), &'static str> {
        if self.pending.len() >= MAX_PENDING_REQUESTS {
            return Err("Too many pending authentication requests");
        }
        req.owner_gen = self.owner_gen;
        self.pending.push_back(req);
        Ok(())
    }

    pub fn cancel_all(&mut self, reason: &str) {
        while let Some(req) = self.pending.pop_front() {
            req.cancel(reason);
        }
    }
}

fn parse_raw_identities(raw: Vec<(String, HashMap<String, OwnedValue>)>) -> Vec<RawIdentity> {
    let mut out = Vec::new();
    for (kind, props) in raw {
        if kind == "unix-user" {
            if let Some(v) = props.get("uid") {
                if let Some(uid) = value_as_u32(v) {
                    out.push(RawIdentity::UnixUser(uid));
                }
            }
        } else if kind == "unix-group" {
            if let Some(v) = props.get("gid") {
                if let Some(gid) = value_as_u32(v) {
                    out.push(RawIdentity::UnixGroup(gid));
                }
            }
        }
    }
    out
}

fn value_as_u32(v: &OwnedValue) -> Option<u32> {
    if let Ok(u) = u32::try_from(v) {
        return Some(u);
    }
    if let Ok(i) = i32::try_from(v) {
        return u32::try_from(i).ok();
    }
    if let Ok(u) = u64::try_from(v) {
        return u32::try_from(u).ok();
    }
    None
}

// ---------------------------------------------------------------------------
// D-Bus Interface Implementation
// ---------------------------------------------------------------------------

struct PolkitAgentIface {
    q: Arc<Mutex<AgentQueue>>,
}

/// Sender check, done under the same queue lock as the change it guards so an owner change in
/// between can never let a request of the old owner in under the new generation.
fn check_sender(g: &AgentQueue, hdr: &zbus::message::Header<'_>) -> Result<(), PolkitError> {
    let sender = hdr.sender().map(|s| s.as_str().to_string());
    if g.sender_allowed(sender.as_deref()) {
        Ok(())
    } else {
        Err(PolkitError::Failed(
            i18n::tr("Unauthorized D-Bus sender for PolicyKit AuthenticationAgent").into(),
        ))
    }
}

#[interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl PolkitAgentIface {
    #[allow(clippy::too_many_arguments)]
    async fn begin_authentication(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        action_id: String,
        message: String,
        _icon_name: String,
        details: HashMap<String, String>,
        cookie: String,
        identities: Vec<(String, HashMap<String, OwnedValue>)>,
    ) -> Result<(), PolkitError> {
        let (tx, fut) = new_reply_pair();
        let parsed_idents = parse_raw_identities(identities);
        {
            let Ok(mut g) = self.q.lock() else {
                return Err(PolkitError::Failed(i18n::tr("Agent queue unavailable").into()));
            };
            check_sender(&g, &hdr)?;
            if let Err(msg) = g.try_enqueue(AuthRequest {
                action_id,
                message,
                details,
                cookie,
                identities: parsed_idents,
                reply: Some(tx),
                owner_gen: 0,
            }) {
                return Err(PolkitError::Failed(i18n::tr(msg).into()));
            }
            g.wake();
        }
        match fut.await {
            Ok(()) => Ok(()),
            Err((true, msg)) => Err(PolkitError::Cancelled(msg)),
            Err((false, msg)) => Err(PolkitError::Failed(msg)),
        }
    }

    fn cancel_authentication(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        cookie: String,
    ) -> Result<(), PolkitError> {
        let Ok(mut g) = self.q.lock() else {
            return Err(PolkitError::Failed(
                i18n::tr("Agent queue lock poisoned").into(),
            ));
        };
        check_sender(&g, &hdr)?;
        // Cancel immediately if still queued (never popped by UI yet)
        let mut removed = None;
        let mut kept = VecDeque::with_capacity(g.pending.len());
        while let Some(item) = g.pending.pop_front() {
            if removed.is_none() && item.cookie == cookie {
                removed = Some(item);
            } else {
                kept.push_back(item);
            }
        }
        g.pending = kept;
        if let Some(req) = removed {
            req.cancel(i18n::tr("Authentication canceled by PolicyKit daemon"));
        }
        g.cancelled.push(cookie);
        g.wake();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Polkit Subject Builder + Authority Registration
// ---------------------------------------------------------------------------

pub fn proc_start_time(pid: u32) -> u64 {
    let Ok(raw) = fs::read(format!("/proc/{pid}/stat")) else {
        return 0;
    };
    let Some(pos) = raw.iter().rposition(|&b| b == b')') else {
        return 0;
    };
    let after = &raw[pos.saturating_add(2).min(raw.len())..];
    let text = String::from_utf8_lossy(after);
    text.split_whitespace()
        .nth(19)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

fn resolve_session_id(conn: &BlockingConnection) -> Option<String> {
    if is_test_mode() && env::var("NFUA_POLKIT_FORCE_PROCESS_SUBJECT").as_deref() == Ok("1") {
        return None;
    }
    if let Ok(sid) = env::var("XDG_SESSION_ID") {
        let trimmed = sid.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let pid = std::process::id();
    let rep = conn
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "GetSessionByPID",
            &(pid,),
        )
        .ok()?;
    let sess_path: OwnedObjectPath = rep.body().deserialize().ok()?;
    let prop = conn
        .call_method(
            Some("org.freedesktop.login1"),
            sess_path.as_str(),
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.login1.Session", "Id"),
        )
        .ok()?;
    let val: OwnedValue = prop.body().deserialize().ok()?;
    if let Ok(s) = String::try_from(val) {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    None
}

fn agent_locale() -> String {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(val) = env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "en_US.UTF-8".into()
}

#[derive(Clone)]
enum SubjectSpec {
    UnixSession(String),
    UnixProcess { pid: u32, start_time: u64, uid: i32 },
}

impl SubjectSpec {
    fn to_dbus_tuple(&self) -> (&str, HashMap<&str, Value<'_>>) {
        let mut map: HashMap<&str, Value<'_>> = HashMap::new();
        match self {
            SubjectSpec::UnixSession(sid) => {
                map.insert("session-id", Value::from(sid.as_str()));
                ("unix-session", map)
            }
            SubjectSpec::UnixProcess {
                pid,
                start_time,
                uid,
            } => {
                map.insert("pid", Value::from(*pid));
                map.insert("start-time", Value::from(*start_time));
                map.insert("uid", Value::from(*uid));
                ("unix-process", map)
            }
        }
    }
}

fn query_authority_owner(conn: &BlockingConnection) -> Option<String> {
    let rep = conn
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &(BUS_AUTHORITY,),
        )
        .ok()?;
    let owner: String = rep.body().deserialize().ok()?;
    let trimmed = owner.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn register_with_authority(
    conn: &BlockingConnection,
    queue: &Arc<Mutex<AgentQueue>>,
) -> Option<SubjectSpec> {
    let owner = query_authority_owner(conn);
    if let Ok(mut g) = queue.lock() {
        g.authority_owner = owner.clone();
    }
    if owner.is_none() {
        if let Ok(mut g) = queue.lock() {
            g.registered = false;
            g.last_error = "PolicyKit authority not present on bus".into();
        }
        return None;
    }

    let locale = agent_locale();
    let pid = std::process::id();
    let proc_subject = SubjectSpec::UnixProcess {
        pid,
        start_time: proc_start_time(pid),
        // SAFETY: `getuid()` is always safe.
        uid: unsafe { libc::getuid() as i32 },
    };
    let primary_subject = match resolve_session_id(conn) {
        Some(sid) => SubjectSpec::UnixSession(sid),
        None => proc_subject.clone(),
    };

    let try_reg = |spec: &SubjectSpec| -> Result<(), String> {
        let tup = spec.to_dbus_tuple();
        conn.call_method(
            Some(BUS_AUTHORITY),
            PATH_AUTHORITY,
            Some(IFACE_AUTHORITY),
            "RegisterAuthenticationAgent",
            &(tup, locale.as_str(), OBJECT_PATH),
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    };

    match try_reg(&primary_subject) {
        Ok(()) => {
            if let Ok(mut g) = queue.lock() {
                g.registered = true;
                g.last_error.clear();
            }
            Some(primary_subject)
        }
        Err(first_err) => {
            if matches!(primary_subject, SubjectSpec::UnixSession(_)) {
                match try_reg(&proc_subject) {
                    Ok(()) => {
                        if let Ok(mut g) = queue.lock() {
                            g.registered = true;
                            g.last_error.clear();
                        }
                        return Some(proc_subject);
                    }
                    Err(e2) => {
                        if let Ok(mut g) = queue.lock() {
                            g.registered = false;
                            g.last_error = e2;
                        }
                        return None;
                    }
                }
            }
            if let Ok(mut g) = queue.lock() {
                g.registered = false;
                g.last_error = first_err;
            }
            None
        }
    }
}

fn unregister_from_authority(conn: &BlockingConnection, subject: &SubjectSpec) {
    let tup = subject.to_dbus_tuple();
    let _ = conn.call_method(
        Some(BUS_AUTHORITY),
        PATH_AUTHORITY,
        Some(IFACE_AUTHORITY),
        "UnregisterAuthenticationAgent",
        &(tup, OBJECT_PATH),
    );
}

/// A `NameOwnerChanged` for the authority resets everything unless it only announces the owner
/// we already registered with (the signal can trail our own lookup at startup).
fn owner_change_needs_reset(queue: &Arc<Mutex<AgentQueue>>, new_owner: &str) -> bool {
    queue.lock().map_or(true, |g| {
        new_owner.is_empty() || g.authority_owner.as_deref() != Some(new_owner)
    })
}

/// True when `addr` refers to the real host system D-Bus socket or well-known system bus
/// transport and must be refused in `NFUA_POLKIT_BUS_ADDRESS` test mode.
pub fn is_real_system_bus_address(addr: &str) -> bool {
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "system" | "systemd:" | "kernel:") {
        return true;
    }
    if lower.contains("/run/dbus/system_bus_socket") || lower.contains("/var/run/dbus/system_bus_socket") {
        return true;
    }
    for part in trimmed.split(';') {
        for kv in part.split(',') {
            if let Some(val) = kv.strip_prefix("unix:path=").or_else(|| kv.strip_prefix("path=")) {
                let p = std::path::Path::new(val);
                if p == std::path::Path::new("/run/dbus/system_bus_socket")
                    || p == std::path::Path::new("/var/run/dbus/system_bus_socket")
                {
                    return true;
                }
                if let Ok(canon) = std::fs::canonicalize(p) {
                    if canon == std::path::Path::new("/run/dbus/system_bus_socket") {
                        return true;
                    }
                }
            }
        }
    }
    if let Ok(sys_addr) = env::var("DBUS_SYSTEM_BUS_ADDRESS") {
        let sys_t = sys_addr.trim();
        if !sys_t.is_empty() && trimmed == sys_t {
            return true;
        }
    }
    false
}

/// Spawn the background D-Bus AuthenticationAgent thread.
///
/// Safety rule: NEVER touches the host system bus in test or automation mode!
pub fn spawn_dbus_thread(
    queue: Arc<Mutex<AgentQueue>>,
    dbus_ready: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    let test_mode = is_test_mode();
    let bus_override = if test_mode {
        env::var("NFUA_POLKIT_BUS_ADDRESS")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    if let Some(ref addr) = bus_override {
        if is_real_system_bus_address(addr) {
            if let Ok(mut g) = queue.lock() {
                g.last_error =
                    "Refusing real system bus address in NFUA_POLKIT_BUS_ADDRESS test mode".into();
                g.wake();
            }
            return thread::spawn(|| {});
        }
    }
    let use_session_bus = bus_override.is_none()
        && (test_mode
            || env::var("NFUA_POLKIT_USE_SESSION_BUS").as_deref() == Ok("1")
            || paths::in_automation());

    thread::spawn(move || {
        let builder_res = if let Some(ref addr) = bus_override {
            BusBuilder::address(addr.as_str())
        } else if use_session_bus {
            BusBuilder::session()
        } else {
            BusBuilder::system()
        };

        let Ok(builder) = builder_res else {
            if let Ok(mut g) = queue.lock() {
                g.last_error = "Failed to initialize D-Bus connection builder".into();
            }
            return;
        };

        let iface = PolkitAgentIface {
            q: Arc::clone(&queue),
        };
        let Ok(builder) = builder.serve_at(OBJECT_PATH, iface) else {
            if let Ok(mut g) = queue.lock() {
                g.last_error = "Failed to export PolicyKit1 AuthenticationAgent object".into();
            }
            return;
        };

        let conn = match builder.build() {
            Ok(c) => c,
            Err(e) => {
                if let Ok(mut g) = queue.lock() {
                    g.last_error = e.to_string();
                }
                return;
            }
        };

        if use_session_bus || bus_override.is_some() {
            let _ = conn.request_name("io.github.nfuaos.PolkitAgentTest");
        }

        // Subscribe to the authority's `NameOwnerChanged` BEFORE looking up its owner and
        // registering: a polkitd restart in between is then still seen.
        let owner_watch = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")
            .and_then(|b| b.interface("org.freedesktop.DBus"))
            .and_then(|b| b.member("NameOwnerChanged"))
            .and_then(|b| b.arg(0, BUS_AUTHORITY))
            .map(|b| b.build())
            .ok()
            .and_then(|rule| {
                zbus::blocking::MessageIterator::for_match_rule(rule, &conn, None).ok()
            });
        if owner_watch.is_none() {
            if let Ok(mut g) = queue.lock() {
                g.last_error = "Failed to watch the PolicyKit authority on the bus".into();
            }
        }

        let mut active_subject = register_with_authority(&conn, &queue);
        dbus_ready.store(true, Ordering::SeqCst);
        if let Ok(g) = queue.lock() {
            g.wake();
        }

        let stop_sig = Arc::clone(&stop);
        let q_sig = Arc::clone(&queue);
        let conn_sig = conn.clone();
        let subj_slot = Arc::new(Mutex::new(active_subject.clone()));
        let subj_sig = Arc::clone(&subj_slot);

        let _sig_thread = thread::spawn(move || {
            let Some(iter) = owner_watch else {
                return;
            };
            for msg_res in iter {
                if stop_sig.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(msg) = msg_res else {
                    break;
                };
                let Ok((_name, _old_owner, new_owner)) =
                    msg.body().deserialize::<(String, String, String)>()
                else {
                    continue;
                };
                let new_owner = new_owner.trim();
                if !owner_change_needs_reset(&q_sig, new_owner) {
                    continue;
                }
                if let Ok(mut g) = q_sig.lock() {
                    g.invalidate_owner(i18n::tr("PolicyKit daemon disconnected"));
                    if new_owner.is_empty() {
                        g.last_error = i18n::tr("PolicyKit daemon disconnected").into();
                    }
                }
                let new_sub = if new_owner.is_empty() {
                    None
                } else {
                    register_with_authority(&conn_sig, &q_sig)
                };
                if let Ok(mut s) = subj_sig.lock() {
                    *s = new_sub;
                }
                if let Ok(g) = q_sig.lock() {
                    g.wake();
                }
            }
        });

        // Sleep until the daemon asks us to stop (it unparks this thread): zero idle wakeups.
        while !stop.load(Ordering::SeqCst) {
            thread::park();
        }

        if let Ok(s) = subj_slot.lock() {
            if s.is_some() {
                active_subject = s.clone();
            }
        }
        if let Some(ref subj) = active_subject {
            unregister_from_authority(&conn, subj);
        }
        if let Ok(mut g) = queue.lock() {
            g.registered = false;
            g.cancel_all(i18n::tr("Authentication agent shutting down"));
        }
        drop(conn);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_proc_start_time_nonzero() {
        let st = proc_start_time(std::process::id());
        assert!(st > 0);
    }

    #[test]
    fn test_agent_queue_cancel_all() {
        let mut q = AgentQueue::new(-1, true);
        let (tx, _fut) = new_reply_pair();
        q.pending.push_back(AuthRequest {
            action_id: "io.github.nfuaos.test".into(),
            message: "Test".into(),
            details: HashMap::new(),
            cookie: "c1".into(),
            identities: vec![],
            reply: Some(tx),
            owner_gen: 0,
        });
        assert_eq!(q.pending.len(), 1);
        q.cancel_all("shutdown");
        assert!(q.pending.is_empty());
    }

    #[test]
    fn test_agent_queue_pending_cap() {
        let mut q = AgentQueue::new(-1, true);
        for i in 0..MAX_PENDING_REQUESTS {
            let (tx, _fut) = new_reply_pair();
            assert!(q
                .try_enqueue(AuthRequest {
                    action_id: "io.github.nfuaos.test".into(),
                    message: "Test".into(),
                    details: HashMap::new(),
                    cookie: format!("c{i}"),
                    identities: vec![],
                    reply: Some(tx),
                    owner_gen: 0,
                })
                .is_ok());
        }
        let (tx, _fut) = new_reply_pair();
        assert!(q
            .try_enqueue(AuthRequest {
                action_id: "io.github.nfuaos.test".into(),
                message: "Overflow".into(),
                details: HashMap::new(),
                cookie: "overflow".into(),
                identities: vec![],
                reply: Some(tx),
                owner_gen: 0,
            })
            .is_err());
        assert_eq!(q.pending.len(), MAX_PENDING_REQUESTS);
    }

    fn req(cookie: &str) -> (AuthRequest, OneshotFuture) {
        let (tx, fut) = new_reply_pair();
        (
            AuthRequest {
                action_id: "io.github.nfuaos.test".into(),
                message: "Test".into(),
                details: HashMap::new(),
                cookie: cookie.into(),
                identities: vec![],
                reply: Some(tx),
                owner_gen: 99,
            },
            fut,
        )
    }

    fn reply_of(fut: &OneshotFuture) -> Option<AuthReplyResult> {
        fut.inner.lock().unwrap().value.clone()
    }

    #[test]
    fn test_owner_change_invalidates_queued_and_active_requests() {
        let mut fds = [-1i32; 2];
        // SAFETY: Fresh non-blocking pipe for this test.
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) },
            0
        );
        let mut q = AgentQueue::new(fds[1], false);
        q.authority_owner = Some(":1.5".into());
        q.registered = true;

        let (queued, queued_fut) = req("queued");
        q.try_enqueue(queued).unwrap();
        // The UI already took this one.
        let (active, active_fut) = req("active");
        q.try_enqueue(active).unwrap();
        let active = q.pending.pop_back().unwrap();
        assert_eq!(
            active.owner_gen, q.owner_gen,
            "stamped on accept, not by the caller"
        );
        assert!(q.is_live(&active));

        q.invalidate_owner("gone");
        assert!(q.pending.is_empty());
        assert!(matches!(reply_of(&queued_fut), Some(Err((true, _)))));
        assert!(
            reply_of(&active_fut).is_none(),
            "the loop cancels the open one"
        );
        assert!(
            !q.is_live(&active),
            "a request of the old owner is never completed"
        );
        assert_eq!(q.authority_owner, None);
        assert!(!q.registered);
        // The UI loop was woken.
        let mut b = [0u8; 8];
        // SAFETY: Reading from our own pipe into a stack buffer.
        assert!(unsafe { libc::read(fds[0], b.as_mut_ptr().cast(), b.len()) } > 0);
        // Without an owner, nobody may call in (outside test mode).
        assert!(!q.sender_allowed(Some(":1.5")));
        q.authority_owner = Some(":1.9".into());
        assert!(q.sender_allowed(Some(":1.9")));
        assert!(!q.sender_allowed(Some(":1.5")));
        assert!(!q.sender_allowed(None));

        // A cancel by cookie makes the request dead until the loop drains it.
        let (fresh, _f) = req("fresh");
        q.try_enqueue(fresh).unwrap();
        let fresh = q.pending.pop_front().unwrap();
        assert!(q.is_live(&fresh));
        q.cancelled.push("fresh".into());
        assert!(!q.is_live(&fresh));
        // Preview / mock requests have no reply and are always live.
        let mock = AuthRequest {
            reply: None,
            ..fresh
        };
        assert!(q.is_live(&mock));
        // SAFETY: Closing our own pipe.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn test_owner_signal_for_our_own_owner_is_not_a_reset() {
        let q = Arc::new(Mutex::new(AgentQueue::new(-1, false)));
        q.lock().unwrap().authority_owner = Some(":1.5".into());
        assert!(!owner_change_needs_reset(&q, ":1.5"));
        assert!(owner_change_needs_reset(&q, ":1.7"));
        assert!(owner_change_needs_reset(&q, ""));
        q.lock().unwrap().authority_owner = None;
        assert!(owner_change_needs_reset(&q, ":1.5"));
    }

    #[test]
    fn test_refuses_real_system_bus_address_in_override() {
        assert!(is_real_system_bus_address("unix:path=/run/dbus/system_bus_socket"));
        assert!(is_real_system_bus_address("unix:path=/var/run/dbus/system_bus_socket"));
        assert!(is_real_system_bus_address("system"));
        assert!(!is_real_system_bus_address("unix:path=/tmp/nfua-test-bus-123/bus"));
    }
}
