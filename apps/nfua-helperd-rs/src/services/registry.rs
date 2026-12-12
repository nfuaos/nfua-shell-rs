//! One request pipeline for every service, the list of services, and the main loop with the
//! idle exit that D-Bus activation expects.

use super::{
    accounts, chargelimit, cleanup, devmgr, diskmgmt, firewall, gpu, hwsetup, install, locale, memory, restore,
    sharing, sysprop, Access, Bus, Event, Info, Reply, Service,
};
use crate::error::{HelperError, Kind};
use crate::polkit::{authorize_with_details, build_details, identify, AuditLog, Authority, AutomationGate, BusAuthority, Gate};
use crate::runner::{Runner, SystemRunner};
use crate::Config;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, MessageIterator};
use zbus::fdo::RequestNameFlags;
use zbus::message::{Flags, Message, Type};
use zbus::zvariant::Value as ZValue;

/// Seconds without a request after which the helper exits; the bus starts it again on demand.
pub const IDLE_EXIT: Duration = Duration::from_secs(60);
/// Requests handled at the same time, overall and per caller (each may wait for a prompt).
const MAX_CALLS: usize = 32;
const MAX_CALLS_PER_SENDER: usize = 4;
/// `Access::Probe` calls per service, all callers together, in `PROBE_WINDOW`.
const PROBE_MAX: usize = 20;
const PROBE_WINDOW: Duration = Duration::from_secs(10);

/// In the order of `docs/MIGRATION-MAP.md`.
pub const SERVICES: &[&Info] = &[
    &firewall::INFO,
    &sysprop::INFO,
    &devmgr::INFO,
    &install::INFO,
    &restore::INFO,
    &accounts::INFO,
    &sharing::INFO,
    &diskmgmt::INFO,
    &cleanup::INFO,
    &hwsetup::INFO,
    &gpu::INFO,
    &chargelimit::INFO,
    &locale::INFO,
    &memory::INFO,
];

/// Build one service by its key, or `all` of them.
pub fn create(which: &str, cfg: &Config, runner: Arc<dyn Runner>) -> Option<Vec<Arc<dyn Service>>> {
    let out: Vec<Arc<dyn Service>> = SERVICES
        .iter()
        .filter(|i| which == "all" || which == i.key)
        .filter_map(|i| {
            let (c, r) = (cfg.clone(), runner.clone());
            Some(match i.key {
                "firewall" => Arc::new(firewall::Firewall::new(c, r)) as Arc<dyn Service>,
                "sysprop" => Arc::new(sysprop::SysProp::new(c, r)),
                "devmgr" => Arc::new(devmgr::DevMgr::new(c, r)),
                "accounts" => Arc::new(accounts::Accounts::new(c, r)),
                "sharing" => Arc::new(sharing::Sharing::new(c, r)),
                "restore" => Arc::new(restore::Restore::new(c, r)),
                "cleanup" => Arc::new(cleanup::Cleanup::new(c, r)),
                "install" => Arc::new(install::Install::new(c, r)),
                "diskmgmt" => Arc::new(diskmgmt::DiskMgmt::new(c, r)),
                "hwsetup" => Arc::new(hwsetup::HwSetup::new(c, r)),
                "gpu" => Arc::new(gpu::Gpu::new(c, r)),
                "chargelimit" => Arc::new(chargelimit::ChargeLimit::new(c, r)),
                "locale" => Arc::new(locale::Locale::new(c, r)),
                "memory" => Arc::new(memory::Memory::new(c)),
                _ => return None,
            })
        })
        .collect();
    (!out.is_empty()).then_some(out)
}

/// What goes back to the caller when a request is not carried out.
#[derive(Debug)]
pub enum CallError {
    /// A standard `org.freedesktop.DBus.Error.*` error.
    Bus(&'static str, String),
    /// `<interface>.Error.<Kind>`.
    Helper(&'static str, HelperError),
}

impl CallError {
    pub fn name(&self) -> String {
        match self {
            CallError::Bus(n, _) => format!("org.freedesktop.DBus.Error.{n}"),
            CallError::Helper(iface, e) => format!("{iface}.Error.{}", e.kind.name()),
        }
    }
    pub fn message(&self) -> &str {
        match self {
            CallError::Bus(_, m) => m,
            CallError::Helper(_, e) => &e.message,
        }
    }
}

/// A finished request, and the service whose `Changed` signal is due.
#[derive(Debug)]
pub struct Done {
    pub reply: Reply,
    pub changed: Option<(&'static Info, &'static str)>,
}

impl Done {
    fn text(s: String) -> Self {
        Self { reply: Reply::Text(s), changed: None }
    }
}

struct Entry {
    service: Arc<dyn Service>,
    audit: AuditLog,
    /// One change at a time per service. Not held while a password prompt is open.
    lock: Mutex<()>,
    /// Shared budget of the `Access::Probe` queries of this service.
    probe: super::RateLimit,
}

pub struct Dispatcher {
    entries: Vec<Entry>,
    authority: Arc<dyn Authority>,
    gate: Arc<dyn Gate>,
    proc_dir: PathBuf,
}

impl Dispatcher {
    pub fn new(
        cfg: &Config,
        services: Vec<Arc<dyn Service>>,
        authority: Arc<dyn Authority>,
        gate: Arc<dyn Gate>,
    ) -> Self {
        let entries = services
            .into_iter()
            .map(|service| Entry {
                audit: AuditLog::new(&cfg.state_dir(service.info().state_dir)),
                service,
                lock: Mutex::new(()),
                probe: super::RateLimit::new(PROBE_MAX, PROBE_WINDOW),
            })
            .collect();
        Self { entries, authority, gate, proc_dir: cfg.path("/proc") }
    }

    pub fn infos(&self) -> impl Iterator<Item = &'static Info> + '_ {
        self.entries.iter().map(|e| e.service.info())
    }

    pub fn busy(&self) -> bool {
        self.entries.iter().any(|e| e.service.busy())
    }

    /// Carry out one method call from start to end.
    pub fn handle(&self, msg: &Message) -> Result<Done, CallError> {
        let h = msg.header();
        let path = h.path().map(|p| p.as_str()).unwrap_or("/");
        let member = h.member().map(|m| m.as_str()).unwrap_or("");
        let iface = h.interface().map(|i| i.as_str());
        let entry = self.entries.iter().find(|e| e.service.info().path == path);

        match (iface, member) {
            (Some("org.freedesktop.DBus.Peer"), "Ping") => {
                return Ok(Done { reply: Reply::Empty, changed: None })
            }
            (Some("org.freedesktop.DBus.Introspectable"), "Introspect") => {
                return introspect(self.infos(), path)
                    .map(Done::text)
                    .ok_or_else(|| CallError::Bus("UnknownObject", format!("no object at {path}")))
            }
            _ => {}
        }
        let entry = entry
            .ok_or_else(|| CallError::Bus("UnknownObject", format!("no object at {path}")))?;
        let info = entry.service.info();
        if iface == Some("org.freedesktop.DBus.Properties") {
            return property(info, member, msg);
        }
        if iface.is_some_and(|i| i != info.iface) {
            return Err(CallError::Bus("UnknownInterface", format!("only {} is here", info.iface)));
        }
        let spec = info
            .find(member)
            .ok_or_else(|| CallError::Bus("UnknownMethod", format!("no method {member}")))?;
        let body = msg.body();
        let want: String = spec.input.iter().map(|(_, t)| *t).collect();
        let got = body.signature().to_string_no_parens();
        if want != got {
            return Err(CallError::Bus(
                "InvalidArgs",
                format!("{member} takes ({want}), not ({got})"),
            ));
        }
        let helper = |e| CallError::Helper(info.iface, e);
        let name = spec.alias_of.unwrap_or(spec.name);
        let prepared = entry.service.clone().prepare(name, &body).map_err(helper)?;
        let sender = h.sender().map(|s| s.as_str());
        let caller = identify(&*self.authority, sender).map_err(helper)?;

        let log = |event: &str, action: &str, detail: &str| {
            entry.audit.write(event, &caller, name, action, &prepared.request, detail)
        };
        let details = build_details(&self.proc_dir, &caller, &[("nfua.method", name)]);
        let ask = |action: &str| authorize_with_details(&*self.authority, &caller.sender, action, true, &details);
        // Both are refusals; they stand whether or not they can be recorded.
        let denied = |action: &str, e: HelperError| {
            let _ = log("denied", action, &e.to_string());
            helper(e)
        };
        let action = match prepared.access {
            Access::Open => {
                let reply = (prepared.run)(&caller).map_err(helper)?;
                return Ok(Done { reply, changed: None });
            }
            Access::Probe(action) => {
                // Polkit first, so callers that may not ask never use up the budget of those who may.
                if let Some(action) = action {
                    authorize_with_details(&*self.authority, &caller.sender, action, false, &details).map_err(helper)?;
                }
                entry.probe.check(name).map_err(helper)?;
                let reply = (prepared.run)(&caller).map_err(helper)?;
                return Ok(Done { reply, changed: None });
            }
            Access::Read(action) => {
                authorize_with_details(&*self.authority, &caller.sender, action, false, &details).map_err(helper)?;
                let _one = entry.lock.lock().unwrap_or_else(PoisonError::into_inner);
                let reply = (prepared.run)(&caller).map_err(helper)?;
                return Ok(Done { reply, changed: None });
            }
            Access::Watch(action) => {
                authorize_with_details(&*self.authority, &caller.sender, action, false, &details).map_err(helper)?;
                let reply = (prepared.run)(&caller).map_err(helper)?;
                return Ok(Done { reply, changed: None });
            }
            Access::ReadAsk(action) => {
                ask(action).map_err(|e| denied(action, e))?;
                log("read", action, "").map_err(|e| helper(unlogged(e)))?;
                let _one = entry.lock.lock().unwrap_or_else(PoisonError::into_inner);
                let reply = (prepared.run)(&caller).map_err(helper)?;
                return Ok(Done { reply, changed: None });
            }
            Access::Ask(action) => {
                self.gate.check(&caller).map_err(|e| denied(action, e))?;
                let yes = match ask(action) {
                    Ok(()) => true,
                    Err(e) if e.kind == Kind::NotAuthorized => false,
                    Err(e) => return Err(denied(action, e)),
                };
                let _ = log(if yes { "allowed" } else { "denied" }, action, "");
                return Ok(Done { reply: Reply::Bool(yes), changed: None });
            }
            Access::Stop => {
                self.gate.check(&caller).map_err(|e| denied("", e))?;
                let _ = log("stop", "", "");
                let reply = (prepared.run)(&caller).map_err(helper)?;
                return Ok(Done { reply, changed: None });
            }
            Access::Change(action) => {
                let service = &entry.service;
                self.gate.check(&caller).map_err(|e| denied(action, e))?;
                service.asking(name, &prepared.request, &caller, true);
                if let Err(e) = ask(action) {
                    service.asking(name, &prepared.request, &caller, false);
                    return Err(denied(action, e));
                }
                action
            }
            Access::Owner => "",
        };
        let _one = (!entry.service.locks_itself())
            .then(|| entry.lock.lock().unwrap_or_else(PoisonError::into_inner));
        // No record, no change.
        if let Err(e) = log("begin", action, "") {
            entry.service.asking(name, &prepared.request, &caller, false);
            return Err(helper(unlogged(e)));
        }
        let result = (prepared.run)(&caller);
        let (event, detail) = match &result {
            Ok(_) => ("done", String::new()),
            Err(e) => ("failed", e.to_string()),
        };
        let _ = entry.audit.write(event, &caller, name, action, &prepared.request, &detail);
        result
            .map(|reply| Done { reply, changed: info.sends_changed().then_some((info, name)) })
            .map_err(helper)
    }
}

fn unlogged(e: std::io::Error) -> HelperError {
    HelperError::failed(format!("the change log cannot be written, so nothing was changed: {e}"))
}

/// `org.freedesktop.DBus.Properties` over the fixed values of a service.
fn property(info: &'static Info, member: &str, msg: &Message) -> Result<Done, CallError> {
    let body = msg.body();
    let bad = || CallError::Bus("InvalidArgs", format!("wrong arguments for {member}"));
    let here = |iface: &str| {
        if iface == info.iface || iface.is_empty() {
            Ok(())
        } else {
            Err(CallError::Bus("UnknownInterface", format!("only {} is here", info.iface)))
        }
    };
    let reply = match member {
        "Get" => {
            let (iface, name): (String, String) = body.deserialize().map_err(|_| bad())?;
            here(&iface)?;
            let p = info.properties.iter().find(|p| p.0 == name);
            Reply::Property(p.ok_or_else(|| CallError::Bus("UnknownProperty", format!("no property {name}")))?.1)
        }
        "GetAll" => {
            let (iface,): (String,) = body.deserialize().map_err(|_| bad())?;
            here(&iface)?;
            Reply::Properties(info.properties)
        }
        "Set" => return Err(CallError::Bus("PropertyReadOnly", "nothing can be set here".into())),
        _ => return Err(CallError::Bus("UnknownMethod", format!("no method {member}"))),
    };
    Ok(Done { reply, changed: None })
}

/// Introspection data for an object, or for the folders above it.
pub fn introspect(mut infos: impl Iterator<Item = &'static Info>, path: &str) -> Option<String> {
    let mut xml = String::from("<node>\n");
    let all: Vec<&Info> = infos.by_ref().collect();
    if let Some(info) = all.iter().find(|i| i.path == path) {
        let _ = writeln!(xml, " <interface name=\"{}\">", info.iface);
        // The old contract of one service has arguments without names.
        let arg = |name: &str| if name.is_empty() { String::new() } else { format!(" name=\"{name}\"") };
        for m in info.methods {
            let _ = write!(xml, "  <method name=\"{}\">", m.name);
            for (dir, list) in [("in", m.input), ("out", m.output)] {
                for (name, ty) in list {
                    let _ = write!(xml, "<arg type=\"{ty}\"{} direction=\"{dir}\"/>", arg(name));
                }
            }
            xml.push_str("</method>\n");
        }
        for (signal, list) in info.signals {
            let _ = write!(xml, "  <signal name=\"{signal}\">");
            for (name, ty) in *list {
                let _ = write!(xml, "<arg type=\"{ty}\"{}/>", arg(name));
            }
            xml.push_str("</signal>\n");
        }
        for (name, _) in info.properties {
            let _ = writeln!(xml, "  <property name=\"{name}\" type=\"s\" access=\"read\"/>");
        }
        xml.push_str(" </interface>\n");
    } else {
        let prefix = format!("{}/", path.trim_end_matches('/'));
        let mut children: Vec<&str> = all
            .iter()
            .filter_map(|i| i.path.strip_prefix(&prefix))
            .filter_map(|r| r.split('/').next())
            .collect();
        children.sort_unstable();
        children.dedup();
        if children.is_empty() {
            return None;
        }
        for c in children {
            let _ = writeln!(xml, " <node name=\"{c}\"/>");
        }
    }
    xml.push_str("</node>\n");
    Some(xml)
}

fn answer(conn: &Connection, msg: &Message, result: Result<Done, CallError>) {
    let h = msg.header();
    let silent = h.primary().flags().contains(Flags::NoReplyExpected);
    // A caller that went away is not an error of the helper.
    let _ = match &result {
        Ok(d) => {
            let sent = match &d.reply {
                _ if silent => Ok(()),
                Reply::Empty => conn.reply(&h, &()),
                Reply::Text(s) => conn.reply(&h, s),
                Reply::Bool(b) => conn.reply(&h, b),
                Reply::U32(n) => conn.reply(&h, n),
                Reply::U64(n) => conn.reply(&h, n),
                Reply::Property(v) => conn.reply(&h, &ZValue::from(*v)),
                Reply::Properties(all) => {
                    let map: HashMap<&str, ZValue<'_>> = all.iter().map(|(k, v)| (*k, ZValue::from(*v))).collect();
                    conn.reply(&h, &map)
                }
            };
            if let Some((info, what)) = d.changed {
                let _ = conn.emit_signal(None::<&str>, info.path, info.iface, "Changed", &(what,));
            }
            sent
        }
        Err(_) if silent => Ok(()),
        Err(e) => conn.reply_error(&h, e.name(), &e.message()),
    };
}

/// The connection as a running job sees it.
struct Line(Connection);

impl Bus for Line {
    fn emit(&self, info: &'static Info, event: Event<'_>) {
        let cut = |s: &str, n: usize| s.chars().take(n).collect::<String>();
        let (c, to) = (&self.0, None::<&str>);
        // A client that went away is not an error of the job.
        let _ = match event {
            Event::Progress { token, phase, percent, text } => {
                c.emit_signal(to, info.path, info.iface, "Progress", &(token, phase, percent, cut(text, 300)))
            }
            Event::Output { token, line } => {
                c.emit_signal(to, info.path, info.iface, "Output", &(token, cut(line, 2000)))
            }
            Event::Step { token, phase, package, percent, text } => {
                c.emit_signal(to, info.path, info.iface, "Step", &(token, phase, package, percent, cut(text, 300)))
            }
            Event::Transfer { token, data } => {
                c.emit_signal(to, info.path, info.iface, "Transfer", &(token, cut(data, 8000)))
            }
            Event::Question { destination, token, qid, questions } => {
                let dest = destination.filter(|s| s.starts_with(':'));
                c.emit_signal(dest, info.path, info.iface, "Question", &(token, qid, questions))
            }
        };
    }

    fn has_name(&self, name: &str) -> bool {
        let bus = "org.freedesktop.DBus";
        self.0
            .call_method(Some(bus), "/org/freedesktop/DBus", Some(bus), "NameHasOwner", &(name,))
            .and_then(|m| m.body().deserialize::<bool>())
            .unwrap_or(false)
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

struct InFlight {
    running: Arc<Mutex<HashMap<String, usize>>>,
    sender: String,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut map = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(n) = map.get_mut(&self.sender) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                map.remove(&self.sender);
            }
        }
    }
}

/// Answer requests until nothing was asked for `idle`, or the connection ends.
/// `claim` is false on a direct (non-bus) connection, which has no names to own.
pub fn serve(conn: &Connection, disp: Arc<Dispatcher>, idle: Duration, claim: bool) -> Result<(), String> {
    // Listen before the names are ours: the first request may arrive right after.
    let messages = MessageIterator::from(conn);
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for m in messages.map_while(Result::ok) {
            if m.message_type() == Type::MethodCall && tx.send(m).is_err() {
                break;
            }
        }
    });
    if claim {
        for info in disp.infos() {
            conn.request_name_with_flags(info.iface, RequestNameFlags::DoNotQueue.into())
                .map_err(|e| format!("the bus name {} is not available: {e}", info.iface))?;
        }
    }
    let bus: Arc<dyn Bus> = Arc::new(Line(conn.clone()));
    for e in &disp.entries {
        e.service.connect(bus.clone());
        e.service.start();
    }
    let running: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
    let count = |m: &Mutex<HashMap<String, usize>>| {
        m.lock().unwrap_or_else(PoisonError::into_inner).values().sum::<usize>()
    };
    let mut last = Instant::now();
    let mut leaving = false;
    // Give the names back first, then answer what was already on its way.
    let release = || {
        if claim {
            for info in disp.infos() {
                let _ = conn.release_name(info.iface);
            }
        }
    };
    loop {
        // Checked on every turn, not only when the line is quiet: a steady stream of requests
        // must not keep a stop signal waiting.
        if STOP.load(Ordering::Relaxed) {
            if !leaving {
                release();
                leaving = true;
            }
            if count(&running) == 0 {
                break;
            }
        }
        let wait = if leaving { Duration::from_millis(200) } else { idle.min(Duration::from_millis(500)) };
        match rx.recv_timeout(wait) {
            Ok(msg) => {
                last = Instant::now();
                let sender = msg.header().sender().map(|s| s.to_string()).unwrap_or_default();
                {
                    let mut map = running.lock().unwrap_or_else(PoisonError::into_inner);
                    let total: usize = map.values().sum();
                    let own = map.entry(sender.clone()).or_default();
                    if total >= MAX_CALLS || *own >= MAX_CALLS_PER_SENDER {
                        if *own == 0 {
                            map.remove(&sender);
                        }
                        drop(map);
                        let e = CallError::Bus("LimitsExceeded", "too many open requests".into());
                        answer(conn, &msg, Err(e));
                        continue;
                    }
                    *own += 1;
                }
                let guard = InFlight { running: running.clone(), sender };
                let (w_conn, w_disp, w_msg) = (conn.clone(), disp.clone(), msg.clone());
                if std::thread::Builder::new()
                    .spawn(move || {
                        let _guard = guard;
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            w_disp.handle(&w_msg)
                        }))
                        .unwrap_or_else(|_| {
                            Err(CallError::Bus("Failed", "internal helper error".into()))
                        });
                        answer(&w_conn, &w_msg, result);
                    })
                    .is_err()
                {
                    let e = CallError::Bus("LimitsExceeded", "worker thread unavailable".into());
                    answer(conn, &msg, Err(e));
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if count(&running) > 0 || disp.busy() {
                    last = Instant::now();
                } else if leaving {
                    break;
                } else if last.elapsed() >= idle {
                    release();
                    leaving = true;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    // A change may still be writing (the connection ended under it): let it finish.
    while count(&running) > 0 {
        std::thread::sleep(Duration::from_millis(50));
    }
    for e in &disp.entries {
        e.service.stop();
    }
    Ok(())
}

/// Connect to the system bus and serve.
pub fn run_system(which: &str, cfg: Config) -> Result<(), String> {
    let services = create(which, &cfg, Arc::new(SystemRunner))
        .ok_or_else(|| format!("unknown service {which:?}"))?;
    // SAFETY: `on_signal` is an `extern "C"` handler that only stores to an atomic, which is
    // async-signal-safe.
    unsafe {
        let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
    let conn = Connection::system().map_err(|e| format!("no system bus: {e}"))?;
    let authority = Arc::new(BusAuthority::new(conn.clone()));
    let gate = Arc::new(AutomationGate::new(&cfg));
    let disp = Arc::new(Dispatcher::new(&cfg, services, authority, gate));
    serve(&conn, disp, IDLE_EXIT, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::polkit::Verdict;
    use crate::testing::{ok, temp_root, Bench, MockAuthority, MockRunner, OpenGate};
    use std::os::unix::net::UnixStream;

    /// The contract, copied from the introspection data of the helpers the clients were made for.
    const CONTRACT: &[(&str, &str, &str, &str)] = &[
        ("firewall", "GetState", "", "s"),
        ("firewall", "GetRuleset", "", "s"),
        ("firewall", "ExportPolicy", "", "s"),
        ("firewall", "AddRule", "a{sv}", "s"),
        ("firewall", "UpdateRule", "sa{sv}", "s"),
        ("firewall", "SetRulesEnabled", "asb", ""),
        ("firewall", "DeleteRules", "as", ""),
        ("firewall", "SetAllowedApp", "sbb", ""),
        ("firewall", "SetEnabled", "baa{sv}", ""),
        ("firewall", "SetBlockAll", "sb", ""),
        ("firewall", "SetNetworkCategory", "ss", ""),
        ("firewall", "SetLogging", "s", ""),
        ("firewall", "UpdateAppProfile", "ss", ""),
        ("firewall", "SetFileSharing", "b", ""),
        ("firewall", "GetFileSharing", "", "b"),
        ("firewall", "SetVpnKillSwitch", "ba{sv}", ""),
        ("firewall", "GetVpnKillSwitch", "", "s"),
        ("firewall", "RestoreDefaults", "", "s"),
        ("firewall", "ImportPolicy", "s", "s"),
        ("firewall", "GetAppGuard", "", "s"),
        ("firewall", "ListAppRules", "", "s"),
        ("firewall", "IdentifyProgram", "s", "s"),
        ("firewall", "MonitorOpen", "a{sv}", "s"),
        ("firewall", "MonitorPoll", "st", "s"),
        ("firewall", "MonitorClose", "s", ""),
        ("firewall", "SetAppVerdict", "ssa{sv}", "s"),
        ("firewall", "AddAppNetRule", "sa{sv}", "s"),
        ("firewall", "CloseConnections", "a(tts)", "u"),
        ("firewall", "SetAppGuardOptions", "a{sv}", "t"),
        ("firewall", "ConfirmGeneration", "t", ""),
        ("firewall", "UndoAppGuard", "", "t"),
        ("firewall", "ListAppGuardHistory", "", "s"),
        ("sysprop", "GetBootEntries", "", "s"),
        ("sysprop", "PreviewBootSettings", "a{sv}", "s"),
        ("sysprop", "SetBootSettings", "a{sv}", "s"),
        ("sysprop", "SetSystemEnvironment", "a{ss}asass", "s"),
        ("sysprop", "SetComputerName", "ss", "s"),
        ("sysprop", "TidyHosts", "", "b"),
        ("sysprop", "ProbeOtherSystems", "", "s"),
        ("sysprop", "ListBackups", "", "s"),
        ("sysprop", "RestoreBackup", "ss", "s"),
        ("sysprop", "GetMitigations", "", "s"),
        ("sysprop", "SetMitigations", "bs", "s"),
        ("devmgr", "GetState", "", "s"),
        ("devmgr", "SetDeviceEnabled", "sba{sv}", "s"),
        ("devmgr", "KeepChange", "s", ""),
        ("devmgr", "RevertNow", "s", ""),
        ("devmgr", "ApplyDriverSwitch", "sa{sv}", "s"),
        ("accounts", "GetDescriptions", "", "s"),
        ("accounts", "CreateGroup", "ss", ""),
        ("accounts", "DeleteGroup", "s", ""),
        ("accounts", "RenameGroup", "ss", ""),
        ("accounts", "SetMembers", "sasas", ""),
        ("accounts", "SetDescription", "sss", ""),
        ("accounts", "ExpirePassword", "sb", ""),
        ("accounts", "KeepFiles", "ss", "s"),
        ("sharing", "GetState", "", "s"),
        ("sharing", "GetSessions", "", "s"),
        ("sharing", "SetFileSharing", "b", ""),
        ("sharing", "SetDiscovery", "b", ""),
        ("sharing", "SetPasswordProtected", "b", ""),
        ("sharing", "SetPassword", "s", ""),
        ("restore", "GetInfo", "", "s"),
        ("restore", "Create", "s", "s"),
        ("restore", "Delete", "s", "s"),
        ("restore", "Pin", "s", "s"),
        ("restore", "Restore", "s", "s"),
        ("restore", "Configure", "s", "s"),
        ("restore", "CancelRestore", "s", "b"),
        ("restore", "Cancel", "s", "b"),
        ("cleanup", "GetInfo", "", "s"),
        ("cleanup", "Authorize", "", "b"),
        ("cleanup", "Clean", "ss", "s"),
        ("install", "GetInfo", "", "s"),
        ("install", "Run", "s", "s"),
        ("install", "Cancel", "s", "b"),
        ("install", "Undo", "s", "s"),
        ("install", "Clean", "s", "s"),
        ("install", "SetAuto", "s", "s"),
        ("install", "Language", "s", "s"),
        ("install", "InstallResolve", "s", "s"),
        ("install", "Answer", "sss", "b"),
        ("diskmgmt", "ProbeNtfs", "s", "s"),
        ("diskmgmt", "GetNtfsDriver", "", "s"),
        ("diskmgmt", "SetNtfsDriver", "ss", "s"),
        ("diskmgmt", "GetFstabAutomount", "s", "s"),
        ("diskmgmt", "SetFstabAutomount", "ssbs", "s"),
        ("hwsetup", "GetInfo", "", "s"),
        ("hwsetup", "SetRegdomain", "s", "s"),
        ("gpu", "GetInfo", "", "s"),
        ("gpu", "SetPowerLimit", "u", "s"),
        ("gpu", "SetClockPolicy", "suub", "s"),
        ("gpu", "ApplyPowerPlan", "s", "s"),
        ("gpu", "GetCpuClockInfo", "", "s"),
        ("gpu", "SetCpuClockPolicy", "suussbb", "s"),
        ("gpu", "ApplyCpuPowerPlan", "s", "s"),
        ("chargelimit", "GetInfo", "", "s"),
        ("chargelimit", "SetChargeLimit", "u", "s"),
        ("chargelimit", "GetLaptopInfo", "", "s"),
        ("chargelimit", "SetCpuPowerUnlock", "b", "s"),
        ("chargelimit", "SetFanProfile", "s", "s"),
        ("chargelimit", "SetIntelPsrFix", "b", "s"),
        ("chargelimit", "SetLaptopExtra", "sb", "s"),
        ("locale", "GetInfo", "", "s"),
        ("locale", "AddLocale", "s", "s"),
        ("memory", "GetInfo", "", "s"),
        ("memory", "ReclaimMemory", "", "s"),
    ];

    #[test]
    fn every_contract_method_is_declared_with_its_signature() {
        let sig = |l: &[(&str, &str)]| l.iter().map(|x| x.1).collect::<String>();
        for (key, name, input, output) in CONTRACT {
            let info = SERVICES.iter().find(|i| i.key == *key).unwrap();
            let m = info.find(name).unwrap_or_else(|| panic!("{key}.{name} is missing"));
            assert_eq!((sig(m.input).as_str(), sig(m.output).as_str()), (*input, *output), "{key}.{name}");
            assert!(m.alias_of.is_none());
        }
        // An alias behaves like its target, so its signature must be the same.
        for info in SERVICES {
            assert_eq!(info.path, format!("/{}", info.iface.replace('.', "/")));
            for m in info.methods {
                if let Some(t) = m.alias_of {
                    let t = info.find(t).unwrap();
                    assert_eq!((sig(m.input), sig(m.output)), (sig(t.input), sig(t.output)));
                }
            }
        }
    }

    fn all(r: &crate::testing::TempRoot, idle_runner: Arc<MockRunner>) -> Arc<Dispatcher> {
        let cfg = r.config();
        let services = create("all", &cfg, idle_runner).unwrap();
        assert_eq!(services.len(), 14);
        let auth = Arc::new(MockAuthority::answering(Ok(Verdict::Authorized)));
        Arc::new(Dispatcher::new(&cfg, services, auth, Arc::new(OpenGate)))
    }

    fn msg<B>(path: &str, iface: &str, member: &str, body: &B) -> Message
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        Message::method_call(path, member)
            .unwrap()
            .interface(iface)
            .unwrap()
            .sender(":1.5")
            .unwrap()
            .build(body)
            .unwrap()
    }

    #[test]
    fn malformed_requests_get_standard_errors() {
        let r = temp_root("reg-bad");
        let run = MockRunner::new(|_, _| ok(""));
        let d = all(&r, run.clone());
        let (p, i) = (firewall::INFO.path, firewall::INFO.iface);
        let name = |m: Message| d.handle(&m).unwrap_err().name();
        assert!(name(msg(p, i, "SetLogging", &(5u32,))).ends_with(".InvalidArgs"));
        assert!(name(msg(p, i, "SetLogging", &())).ends_with(".InvalidArgs"));
        assert!(name(msg(p, i, "SetLogging", &("low", "x"))).ends_with(".InvalidArgs"));
        assert!(name(msg(p, i, "DeleteRules", &("not a list",))).ends_with(".InvalidArgs"));
        assert!(name(msg(p, i, "Nothing", &())).ends_with(".UnknownMethod"));
        assert!(name(msg(p, "io.example.Other", "GetState", &())).ends_with(".UnknownInterface"));
        assert!(name(msg("/elsewhere", i, "GetState", &())).ends_with(".UnknownObject"));
        assert!(run.lines().is_empty());
    }

    #[test]
    fn requests_without_a_sender_are_refused() {
        let r = temp_root("reg-nosender");
        let run = MockRunner::new(|_, _| ok(""));
        let d = all(&r, run.clone());
        for m in ["GetState", "RestoreDefaults"] {
            let m = Message::method_call(firewall::INFO.path, m).unwrap().build(&()).unwrap();
            assert!(d.handle(&m).unwrap_err().name().ends_with("Firewall1.Error.NotAuthorized"));
        }
        assert!(run.lines().is_empty());
    }

    #[test]
    fn no_audit_log_means_no_change() {
        let r = temp_root("reg-nolog");
        // The state folder cannot be made: a file is in its place.
        r.write("/var/lib/nfua-firewall", "");
        let run = MockRunner::new(|_, _| ok(""));
        let svc = Arc::new(firewall::Firewall::new(r.config(), run.clone()));
        let b = Bench::new(&r.config(), svc);
        assert_eq!(b.error("SetLogging", &("low",)), "Failed");
        assert!(run.lines().is_empty());
    }

    #[test]
    fn introspection_matches_the_tables() {
        let x = introspect(SERVICES.iter().copied(), devmgr::INFO.path).unwrap();
        assert!(x.contains("<method name=\"KeepChange\"><arg type=\"s\" name=\"token\" direction=\"in\"/></method>"));
        assert!(x.contains("<signal name=\"Changed\">"));
        let x = introspect(SERVICES.iter().copied(), "/io/github/nfuaos").unwrap();
        assert!(x.contains("<node name=\"DevMgr1\"/>") && x.contains("<node name=\"SysProp1\"/>"));
        // Each service announces exactly the signals and properties of its old contract.
        let x = introspect(SERVICES.iter().copied(), accounts::INFO.path).unwrap();
        assert!(x.contains("<property name=\"Version\" type=\"s\" access=\"read\"/>"));
        assert!(x.contains("<method name=\"DeleteGroup\"><arg type=\"s\" direction=\"in\"/></method>"));
        assert!(x.contains("<signal name=\"Changed\"><arg type=\"s\"/></signal>"));
        let x = introspect(SERVICES.iter().copied(), restore::INFO.path).unwrap();
        assert!(x.contains("<signal name=\"Progress\"><arg type=\"s\" name=\"token\"/><arg type=\"s\" name=\"phase\"/><arg type=\"d\" name=\"percent\"/><arg type=\"s\" name=\"text\"/></signal>"));
        assert!(!x.contains("Changed"));
        assert!(!introspect(SERVICES.iter().copied(), cleanup::INFO.path).unwrap().contains("<signal"));
        let x = introspect(SERVICES.iter().copied(), install::INFO.path).unwrap();
        for signal in ["Question", "Progress", "Output", "Step"] {
            assert!(x.contains(&format!("<signal name=\"{signal}\">")), "{signal}");
        }
        for quiet in [&hwsetup::INFO, &gpu::INFO, &chargelimit::INFO, &locale::INFO, &memory::INFO] {
            assert!(!introspect(SERVICES.iter().copied(), quiet.path).unwrap().contains("<signal"));
        }
        assert!(introspect(SERVICES.iter().copied(), "/").unwrap().contains("<node name=\"io\"/>"));
        assert!(introspect(SERVICES.iter().copied(), "/other").is_none());
    }

    #[test]
    fn properties_are_read_only_texts() {
        let r = temp_root("reg-props");
        let d = all(&r, MockRunner::new(|_, _| ok("")));
        const P: &str = "org.freedesktop.DBus.Properties";
        let i = accounts::INFO.iface;
        let get = |m: Message| d.handle(&m).map(|d| d.reply).map_err(|e| e.name());
        assert_eq!(get(msg(accounts::INFO.path, P, "Get", &(i, "Version"))).unwrap(), Reply::Property("1"));
        assert_eq!(
            get(msg(accounts::INFO.path, P, "GetAll", &(i,))).unwrap(),
            Reply::Properties(accounts::INFO.properties)
        );
        assert!(get(msg(accounts::INFO.path, P, "Get", &(i, "Other"))).unwrap_err().ends_with(".UnknownProperty"));
        assert!(get(msg(accounts::INFO.path, P, "Get", &("io.example.X", "Version"))).is_err());
        assert!(get(msg(accounts::INFO.path, P, "Set", &(i, "Version", ZValue::from("2")))).is_err());
        assert!(get(msg(devmgr::INFO.path, P, "Get", &(devmgr::INFO.iface, "Version"))).is_err());
    }

    #[test]
    fn every_service_can_be_made_on_its_own() {
        let r = temp_root("reg-each");
        for i in SERVICES {
            let s = create(i.key, &r.config(), MockRunner::new(|_, _| ok(""))).unwrap();
            assert_eq!(s.len(), 1);
            assert_eq!(s[0].info().iface, i.iface);
        }
    }

    #[test]
    fn unknown_service_names_create_nothing() {
        let r = temp_root("reg-unknown");
        assert!(create("nothing", &r.config(), MockRunner::new(|_, _| ok(""))).is_none());
    }

    /// Tells the test that the loop is listening.
    struct Ready(Mutex<std::sync::mpsc::Sender<()>>);
    impl Service for Ready {
        fn info(&self) -> &'static Info {
            &devmgr::INFO
        }
        fn prepare(self: Arc<Self>, m: &str, _: &zbus::message::Body) -> crate::error::Result<super::super::Prepared> {
            Err(super::super::not_supported(m))
        }
        fn start(&self) {
            self.0.lock().unwrap().send(()).unwrap();
        }
    }

    /// The real loop and the real wire format over a private socket pair: no bus involved.
    #[test]
    fn serve_answers_signals_and_exits_when_idle() {
        let r = temp_root("reg-serve");
        let (tx, ready) = channel();
        let cfg = r.config();
        let mut services = create("firewall", &cfg, MockRunner::new(|_, _| ok(""))).unwrap();
        for more in ["accounts", "restore"] {
            services.extend(create(more, &cfg, MockRunner::new(|_, _| ok(""))).unwrap());
        }
        services.push(Arc::new(Ready(Mutex::new(tx))));
        let auth = Arc::new(MockAuthority::answering(Ok(Verdict::Authorized)));
        let d = Arc::new(Dispatcher::new(&cfg, services, auth, Arc::new(OpenGate)));
        let (a, b) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let guid = zbus::Guid::generate();
            let conn = zbus::blocking::connection::Builder::async_io_unix_stream(a)
                .server(guid)
                .unwrap()
                .p2p()
                .build()
                .unwrap();
            let t = Instant::now();
            serve(&conn, d, Duration::from_secs(2), false).unwrap();
            t.elapsed()
        });
        let conn = zbus::blocking::connection::Builder::async_io_unix_stream(b).p2p().build().unwrap();
        let mut inbox = MessageIterator::from(&conn);
        let (p, i) = (firewall::INFO.path, firewall::INFO.iface);
        ready.recv().unwrap();
        conn.send(&msg(p, i, "SetLogging", &("low",))).unwrap();
        let (mut replied, mut signalled) = (false, false);
        while !(replied && signalled) {
            let m = inbox.next().unwrap().unwrap();
            match m.message_type() {
                Type::MethodReturn => replied = true,
                Type::Signal => {
                    assert_eq!(m.header().member().unwrap().as_str(), "Changed");
                    assert_eq!(m.body().deserialize::<String>().unwrap(), "SetLogging");
                    signalled = true;
                }
                other => panic!("{other:?}: {m:?}"),
            }
        }
        conn.send(&msg(p, i, "SetLogging", &("loud",))).unwrap();
        let m = inbox.next().unwrap().unwrap();
        assert_eq!(
            m.header().error_name().unwrap().as_str(),
            "io.github.nfuaos.Firewall1.Error.Invalid"
        );
        // Property answers and progress signals have the shapes the old clients unpack.
        const P: &str = "org.freedesktop.DBus.Properties";
        let ai = accounts::INFO.iface;
        for (member, want) in [("Get", "v"), ("GetAll", "a{sv}")] {
            let m = if member == "Get" {
                msg(accounts::INFO.path, P, member, &(ai, "Version"))
            } else {
                msg(accounts::INFO.path, P, member, &(ai,))
            };
            conn.send(&m).unwrap();
            let m = inbox.next().unwrap().unwrap();
            assert_eq!((m.message_type(), m.body().signature().to_string().as_str()), (Type::MethodReturn, want));
        }
        let ask = r#"{"token": "t", "description": "x"}"#;
        conn.send(&msg(restore::INFO.path, restore::INFO.iface, "Create", &(ask,))).unwrap();
        let m = inbox.next().unwrap().unwrap();
        assert_eq!(m.header().member().unwrap().as_str(), "Progress");
        assert_eq!(m.body().signature().to_string_no_parens(), "ssds");
        let m = inbox.next().unwrap().unwrap();
        assert_eq!(
            m.header().error_name().unwrap().as_str(),
            "io.github.nfuaos.Restore1.Error.ProtectionOff"
        );
        let ran = server.join().unwrap();
        assert!(ran >= Duration::from_secs(2) && ran < Duration::from_secs(60), "{ran:?}");
    }

    #[test]
    fn dispatcher_forwards_caller_details_to_polkit_authority() {
        let r = temp_root("reg-details");
        // MockAuthority identifies ":1.5" as uid=1000, pid=50.
        r.write(
            "/proc/50/stat",
            "50 (app) S 1 50 50 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 424242 0 0\n",
        );
        let run = MockRunner::new(|_, _| ok(""));
        let svc = Arc::new(firewall::Firewall::new(r.config(), run));
        let b = Bench::new(&r.config(), svc);
        b.call("SetLogging", &("low",)).unwrap();
        let det = b.auth.last_details.lock().unwrap().clone().expect("details passed to check_with_details");
        assert_eq!(det.get("nfua.caller.uid").map(String::as_str), Some("1000"));
        assert_eq!(det.get("nfua.caller.pid").map(String::as_str), Some("50"));
        assert_eq!(det.get("nfua.caller.start_time").map(String::as_str), Some("424242"));
        assert_eq!(det.get("nfua.method").map(String::as_str), Some("SetLogging"));
    }

    /// The open getters that make root read hardware or run programs: a flood from any caller is
    /// cut short with `Busy` before anything runs, and the GPU query (nvidia-smi) needs polkit.
    #[test]
    fn root_probes_are_rate_limited_and_the_gpu_query_needs_polkit() {
        let r = temp_root("reg-probe");
        let make = |key: &str, run: &Arc<MockRunner>| create(key, &r.config(), run.clone()).unwrap().remove(0);
        for (key, method) in [
            ("gpu", "GetCpuClockInfo"),
            ("chargelimit", "GetInfo"),
            ("cleanup", "GetInfo"),
            ("install", "GetInfo"),
            ("hwsetup", "GetInfo"),
            ("restore", "GetInfo"),
        ] {
            let run = MockRunner::new(|_, _| ok(""));
            let b = Bench::new(&r.config(), make(key, &run));
            let mut answered = 0;
            for _ in 0..PROBE_MAX + 15 {
                match b.call(method, &()) {
                    Ok(_) => answered += 1,
                    Err(e) => assert!(e.name().ends_with(".Error.Busy"), "{key}.{method}: {e:?}"),
                }
            }
            assert_eq!(answered, PROBE_MAX, "{key}.{method}");
            assert!(b.auth.asked.lock().unwrap().is_empty(), "{key}.{method} needs no polkit");
        }
        // Gpu1.GetInfo runs nvidia-smi as root: a caller polkit refuses never starts it.
        for answer in [Ok(Verdict::Denied), Err("polkit is gone".to_string())] {
            let run = MockRunner::new(|_, _| ok(""));
            let b = Bench::with(&r.config(), make("gpu", &run), answer, Arc::new(OpenGate));
            assert_eq!(b.error("GetInfo", &()), "NotAuthorized");
            assert!(run.lines().is_empty(), "nothing ran: {:?}", run.lines());
            assert_eq!(b.auth.asked.lock().unwrap()[0], ("io.github.nfuaos.gpu.apply-power-plan".to_string(), false));
        }
        // Refused callers never use up the budget of the active session.
        let run = MockRunner::new(|_, _| ok(""));
        let gpu = make("gpu", &run);
        let auth = Arc::new(MockAuthority::answering(Ok(Verdict::Authorized)));
        let d = Dispatcher::new(&r.config(), vec![gpu], auth, Arc::new(OpenGate));
        assert!(d.entries[0].probe.check("x").is_ok());
    }

    /// Every service has a D-Bus activation file that names its bus name, the helper command and
    /// a hardened systemd unit; the units run that same command.
    #[test]
    fn shipped_activation_files_point_at_the_hardened_units() {
        macro_rules! bus_file {
            ($iface:literal) => {
                ($iface, include_str!(concat!("../../data/dbus/io.github.nfuaos.", $iface, ".service")))
            };
        }
        let files: &[(&str, &str)] = &[
            bus_file!("Accounts1"),
            bus_file!("ChargeLimit1"),
            bus_file!("Cleanup1"),
            bus_file!("DevMgr1"),
            bus_file!("DiskMgmt1"),
            bus_file!("Firewall1"),
            bus_file!("Gpu1"),
            bus_file!("HwSetup1"),
            bus_file!("Install1"),
            bus_file!("Locale1"),
            bus_file!("Restore1"),
            bus_file!("Sharing1"),
            bus_file!("SysProp1"),
            ("Memory1", include_str!("../../data/memory/io.github.nfuaos.Memory1.service")),
        ];
        let system = include_str!("../../data/systemd/nfua-helperd@.service");
        let pkg = include_str!("../../data/systemd/nfua-helperd-pkg@.service");
        let exec = "ExecStart=/usr/libexec/nfua/nfua-helperd --service %i\n";
        assert!(system.contains(exec) && pkg.contains(exec));
        let line = |text: &str, key: &str| -> Option<String> {
            text.lines().find_map(|l| l.strip_prefix(key).map(str::to_string))
        };
        // The narrow unit: an explicit capability list without the kernel-wide powers.
        let caps = line(system, "CapabilityBoundingSet=").unwrap();
        assert!(!caps.starts_with('~'));
        for never in ["CAP_SYS_MODULE", "CAP_SYS_RAWIO", "CAP_SYS_BOOT", "CAP_SYS_TIME", "CAP_MKNOD", "CAP_NET_RAW", "CAP_MAC_ADMIN"] {
            assert!(!caps.split(' ').any(|c| c == never), "{never}");
        }
        for want in ["NoNewPrivileges=yes", "MemoryDenyWriteExecute=yes", "LockPersonality=yes", "RestrictNamespaces=yes", "LimitCORE=0"] {
            assert!(system.lines().any(|l| l == want), "{want}");
        }
        let pkg_caps = line(pkg, "CapabilityBoundingSet=").unwrap();
        assert!(pkg_caps.starts_with('~') && pkg_caps.contains("CAP_SYS_BOOT"));
        assert!(!pkg.lines().any(|l| l.starts_with("NoNewPrivileges=yes")), "package scripts may run setuid programs");

        assert_eq!(files.len(), SERVICES.len());
        let root = temp_root("reg-units");
        for info in SERVICES {
            let (_, text) = files
                .iter()
                .find(|(i, _)| format!("io.github.nfuaos.{i}") == info.iface)
                .unwrap_or_else(|| panic!("no activation file for {}", info.iface));
            assert_eq!(line(text, "Name=").as_deref(), Some(info.iface));
            assert_eq!(line(text, "Exec=").unwrap(), format!("/usr/libexec/nfua/nfua-helperd --service {}", info.key));
            assert_eq!(line(text, "User=").as_deref(), Some("root"));
            let template = if ["install", "cleanup", "restore"].contains(&info.key) { "nfua-helperd-pkg" } else { "nfua-helperd" };
            assert_eq!(line(text, "SystemdService=").unwrap(), format!("{template}@{}.service", info.key), "{}", info.iface);
            assert!(create(info.key, &root.config(), MockRunner::new(|_, _| ok(""))).is_some());
        }
    }

    #[test]
    fn worker_panic_returns_error_and_releases_in_flight_slot() {
        struct PanicSvc(Mutex<Option<std::sync::mpsc::Sender<()>>>);
        impl Service for PanicSvc {
            fn info(&self) -> &'static Info {
                &locale::INFO
            }
            fn prepare(
                self: Arc<Self>,
                _m: &str,
                _: &zbus::message::Body,
            ) -> crate::error::Result<super::super::Prepared> {
                panic!("boom in worker");
            }
            fn start(&self) {
                if let Some(tx) = self.0.lock().unwrap().take() {
                    let _ = tx.send(());
                }
            }
        }
        let r = temp_root("reg-panic");
        let (tx, ready) = channel();
        let cfg = r.config();
        let auth = Arc::new(MockAuthority::answering(Ok(Verdict::Authorized)));
        let d = Arc::new(Dispatcher::new(
            &cfg,
            vec![Arc::new(PanicSvc(Mutex::new(Some(tx))))],
            auth,
            Arc::new(OpenGate),
        ));
        let (a, b) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || {
            let guid = zbus::Guid::generate();
            let conn = zbus::blocking::connection::Builder::async_io_unix_stream(a)
                .server(guid)
                .unwrap()
                .p2p()
                .build()
                .unwrap();
            serve(&conn, d, Duration::from_millis(200), false).unwrap();
        });
        let conn = zbus::blocking::connection::Builder::async_io_unix_stream(b).p2p().build().unwrap();
        let mut inbox = MessageIterator::from(&conn);
        ready.recv().unwrap();
        conn.send(&msg(locale::INFO.path, locale::INFO.iface, "GetInfo", &())).unwrap();
        let m = inbox.next().unwrap().unwrap();
        assert_eq!(m.message_type(), Type::Error);
        assert_eq!(m.header().error_name().unwrap().as_str(), "org.freedesktop.DBus.Error.Failed");
        // Drop client so server finishes its shutdown drain; if the slot leaked this would hang.
        drop(inbox);
        drop(conn);
        server.join().unwrap();
    }
}
