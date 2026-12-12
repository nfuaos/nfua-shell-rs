//! "Enable SSH access (port 22)" on the Remote tab: the package helper client and the job.
//!
//! * [`HelperPkg`]: the root package helper `io.github.nfuaos.Install1` (`nfua-helperd`) over the
//!   system bus. It checks the request, asks polkit for the administrator password, refuses
//!   automation sessions on its own, installs with a restore point, and reports `Progress`
//!   signals. The call and its signals share one connection: the message stream is opened before
//!   the match rule and the call, and the reply is picked out by its serial, so nothing is missed
//!   and no listener thread is left behind. A helper that stays silent for [`SILENCE_TIMEOUT`]
//!   ends the wait.
//! * [`SshAccessJob`]: runs [`crate::remote_ssh::enable_access`] / `disable_access` on a
//!   worker thread and wakes the main `poll(2)` loop through a pipe on every progress step and
//!   at the end.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use std::future::Future;
use std::pin::{pin, Pin};
use std::task::Poll;
use std::time::Duration;

use serde_json::{json, Value};
use zbus::blocking::Connection;
use zbus::export::futures_core::Stream;
use zbus::message::{Flags, Message, Type as MsgType};

use crate::remote_ssh::{AccessAction, AccessOutcome, AccessStage, PkgError, PkgOps};

pub const BUS_NAME: &str = "io.github.nfuaos.Install1";
pub const OBJ_PATH: &str = "/io/github/nfuaos/Install1";
pub const IFACE: &str = "io.github.nfuaos.Install1";
/// Error names on the wire: `io.github.nfuaos.Install1.Error.<Kind>`.
const ERR_PREFIX: &str = "io.github.nfuaos.Install1.Error.";
/// Longest time without any word from the helper (password dialog, download, install).
pub const SILENCE_TIMEOUT: Duration = Duration::from_secs(600);
/// What a helper that went silent reports.
pub const HELPER_SILENT: &str = "The package helper stopped answering.";

/// 32 hex digits from the kernel's random pool (the helper wants 16..64 hex digits).
pub fn new_token() -> String {
    let mut buf = [0u8; 16];
    // SAFETY: getrandom fills at most `buf.len()` bytes of a valid buffer.
    let n = unsafe { libc::getrandom(buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n != buf.len() as isize {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        buf = (t ^ (u128::from(std::process::id()) << 64)).to_le_bytes();
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// The `Run` request for one operation (`install` with packages, or `refresh`).
pub fn run_request(token: &str, op: &str, packages: &[&str]) -> Value {
    let mut v = json!({ "token": token, "op": op });
    if !packages.is_empty() {
        v["packages"] = json!(packages);
        v["note"] = json!("OpenSSH server (from System Properties)");
        v["restore"] = json!({ "type": "Install" });
    }
    v
}

/// The helper's job result (`{"ok": .., "tail": [..], "note": ..}`) as an outcome.
pub fn parse_result(text: &str) -> Result<(), PkgError> {
    let v: Value = serde_json::from_str(text)
        .map_err(|_| PkgError::new("Failed", "The package helper gave an unreadable answer."))?;
    if v.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    let tail: Vec<String> = v
        .get("tail")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|l| l.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    if v.get("cancelled").and_then(Value::as_bool) == Some(true) {
        return Err(PkgError { kind: "Cancelled".into(), message: "The installation was cancelled.".into(), tail });
    }
    let note = v.get("note").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let message = match (note, v.get("rc").and_then(Value::as_i64)) {
        (Some(n), _) => n.to_string(),
        (None, Some(rc)) => format!("The package manager stopped with exit code {rc}."),
        (None, None) => "The package manager failed.".to_string(),
    };
    Err(PkgError { kind: "Failed".into(), message, tail })
}

/// A D-Bus error reply as a [`PkgError`] (`kind` from `...Install1.Error.<Kind>`).
pub fn error_from_reply(name: &str, detail: &str) -> PkgError {
    let kind = if let Some(k) = name.strip_prefix(ERR_PREFIX) {
        k
    } else {
        match name {
            "org.freedesktop.DBus.Error.ServiceUnknown" | "org.freedesktop.DBus.Error.NameHasNoOwner" => "NotInstalled",
            "org.freedesktop.DBus.Error.AccessDenied" | "org.freedesktop.DBus.Error.InteractiveAuthorizationRequired" => {
                "NotAuthorized"
            }
            "org.freedesktop.DBus.Error.NoReply" => "NoReply",
            _ => "Bus",
        }
    };
    let message = if kind == "NotInstalled" {
        "The package helper (nfua-helperd) is not installed, so packages cannot be installed from here.".to_string()
    } else if detail.trim().is_empty() {
        name.to_string()
    } else {
        detail.trim().to_string()
    };
    PkgError::new(kind, message)
}

/// `io.github.nfuaos.Install1` on a bus connection.
pub struct HelperPkg {
    conn: Connection,
}

impl HelperPkg {
    pub fn new(conn: Connection) -> Self {
        Self { conn }
    }

    /// The system bus (or the stand-in bus of the test harness).
    pub fn system() -> Result<Self, PkgError> {
        crate::sysbus::system_connection().map(Self::new).map_err(|e| PkgError::new("Bus", e.message))
    }

    fn run(&self, request: &Value, token: &str, progress: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError> {
        self.run_bounded(request, token, progress, SILENCE_TIMEOUT)
    }

    fn run_bounded(
        &self,
        request: &Value,
        token: &str,
        progress: &mut dyn FnMut(&str, f64),
        silence: Duration,
    ) -> Result<(), PkgError> {
        let bus = |e: zbus::Error| PkgError::new("Bus", e.to_string());
        let dbus = |method: &'static str, rule: &str| {
            crate::sysbus::bounded(
                self.conn.inner().call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    method,
                    &(rule,),
                ),
                crate::sysbus::QUERY_TIMEOUT,
            )
        };
        // 1. Listen first: every message this connection receives (signals routed by the match
        //    rule below, and the method reply).
        let mut incoming = pin!(zbus::MessageStream::from(self.conn.inner()));
        // 2. Ask the bus for this job's Progress signals only (arg0 = our token).
        let rule = format!(
            "type='signal',sender='{BUS_NAME}',path='{OBJ_PATH}',interface='{IFACE}',member='Progress',arg0='{token}'"
        );
        dbus("AddMatch", &rule).map_err(bus)?;
        // 3. The call itself; polkit may show the password dialog.
        let call = Message::method_call(OBJ_PATH, "Run")
            .and_then(|b| b.destination(BUS_NAME))
            .and_then(|b| b.interface(IFACE))
            .and_then(|b| b.with_flags(Flags::AllowInteractiveAuth))
            .and_then(|b| b.build(&(request.to_string(),)))
            .map_err(bus)?;
        let serial = call.primary_header().serial_num();
        self.conn.send(&call).map_err(bus)?;
        // 4. Wait for the reply; every message of this job restarts the silence timer.
        let mut timer = async_io::Timer::after(silence);
        let result = loop {
            let next = async_io::block_on(std::future::poll_fn(|cx| {
                if let Poll::Ready(m) = incoming.as_mut().poll_next(cx) {
                    return Poll::Ready(Some(m));
                }
                if Pin::new(&mut timer).poll(cx).is_ready() {
                    return Poll::Ready(None);
                }
                Poll::Pending
            }));
            let msg = match next {
                None => break Err(PkgError::new("NoReply", HELPER_SILENT)),
                Some(None) => break Err(PkgError::new("NoReply", "The system bus connection closed.")),
                Some(Some(Err(e))) => break Err(bus(e)),
                Some(Some(Ok(m))) => m,
            };
            let hdr = msg.header();
            match msg.message_type() {
                MsgType::Signal if hdr.member().is_some_and(|m| m.as_str() == "Progress") => {
                    if let Ok((tok, phase, pct, _text)) = msg.body().deserialize::<(String, String, f64, String)>() {
                        if tok == token {
                            timer.set_after(silence);
                            progress(&phase, pct);
                        }
                    }
                }
                MsgType::MethodReturn if hdr.reply_serial() == Some(serial) => {
                    break match msg.body().deserialize::<String>() {
                        Ok(text) => parse_result(&text),
                        Err(e) => Err(PkgError::new("Bus", e.to_string())),
                    };
                }
                MsgType::Error if hdr.reply_serial() == Some(serial) => {
                    let name = hdr.error_name().map(|n| n.as_str().to_string()).unwrap_or_default();
                    let detail = msg.body().deserialize::<String>().unwrap_or_default();
                    break Err(error_from_reply(&name, &detail));
                }
                _ => {}
            }
        };
        let _ = dbus("RemoveMatch", &rule);
        result
    }
}

impl PkgOps for HelperPkg {
    fn install(&self, pkg: &str, progress: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError> {
        let token = new_token();
        self.run(&run_request(&token, "install", &[pkg]), &token, progress)
    }

    fn refresh(&self, progress: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError> {
        let token = new_token();
        self.run(&run_request(&token, "refresh", &[]), &token, progress)
    }
}

// ---------------------------------------------------------------------------
// Background job
// ---------------------------------------------------------------------------

/// What the worker runs: the flow, with a stage callback.
pub type AccessWork = Box<dyn FnOnce(&mut dyn FnMut(AccessStage)) -> Result<AccessOutcome, PkgError> + Send>;

#[derive(Debug, Clone, Default)]
struct Shared {
    stage: Option<AccessStage>,
    result: Option<Result<AccessOutcome, PkgError>>,
}

/// "Enable SSH access" or "Disable SSH access" running on a worker thread.
pub struct SshAccessJob {
    action: AccessAction,
    shared: Arc<Mutex<Shared>>,
    wake_r: OwnedFd,
    worker: Option<JoinHandle<()>>,
}

pub(crate) fn pipe_cloexec() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` has room for both ends.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both descriptors are fresh and owned from here on.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

pub(crate) fn poke(fd: RawFd) {
    // SAFETY: writes one byte from a valid buffer; a full pipe (EAGAIN) already means "wake".
    unsafe {
        libc::write(fd, [1u8].as_ptr().cast(), 1);
    }
}

impl SshAccessJob {
    /// Run `work` on a worker thread. `work` builds its D-Bus clients on that thread (the
    /// connections live there). Under the read-only `gate` the worker refuses before `work` runs.
    pub fn start(gate: Option<String>, action: AccessAction, work: AccessWork) -> std::io::Result<Self> {
        let (wake_r, wake_w) = pipe_cloexec()?;
        let shared = Arc::new(Mutex::new(Shared::default()));
        let sh = Arc::clone(&shared);
        let worker = std::thread::Builder::new().name("sysprop-ssh-access".into()).spawn(move || {
            let set = |f: &dyn Fn(&mut Shared)| {
                if let Ok(mut g) = sh.lock() {
                    f(&mut g);
                }
                poke(wake_w.as_raw_fd());
            };
            let result = match gate.as_deref() {
                Some(g) => Err(PkgError::new("AutomationSession", g)),
                None => work(&mut |st| set(&|g| g.stage = Some(st))),
            };
            set(&|g| g.result = Some(result.clone()));
            drop(wake_w);
        })?;
        Ok(Self { action, shared, wake_r, worker: Some(worker) })
    }

    pub fn action(&self) -> AccessAction {
        self.action
    }

    /// For the main loop's `poll(2)` set.
    pub fn wake_fd(&self) -> RawFd {
        self.wake_r.as_raw_fd()
    }

    /// Empty the wake pipe (call when `wake_fd` is readable).
    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        // SAFETY: reads into a valid buffer from our non-blocking pipe end.
        while unsafe { libc::read(self.wake_r.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
    }

    pub fn stage(&self) -> Option<AccessStage> {
        self.shared.lock().ok().and_then(|g| g.stage)
    }

    /// The final result once the worker finished (the worker is joined then).
    pub fn take_result(&mut self) -> Option<Result<AccessOutcome, PkgError>> {
        let r = self.shared.lock().ok().and_then(|mut g| g.result.take())?;
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        Some(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_bus::PrivateBus;
    use std::cell::RefCell;
    use zbus::blocking::MessageIterator;
    use std::time::{Duration, Instant};

    #[test]
    fn tokens_requests_and_results() {
        let t = new_token();
        assert_eq!(t.len(), 32);
        assert!(t.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_ne!(t, new_token());

        let r = run_request(&t, "install", &["openssh-server"]);
        assert_eq!(r["op"], "install");
        assert_eq!(r["packages"], json!(["openssh-server"]));
        assert_eq!(r["restore"], json!({"type": "Install"}));
        // Only keys the helper's check_request knows.
        let keys: Vec<&str> = r.as_object().unwrap().keys().map(String::as_str).collect();
        for k in keys {
            assert!(["token", "op", "packages", "note", "restore"].contains(&k), "{k}");
        }
        assert_eq!(run_request(&t, "refresh", &[]), json!({"token": t, "op": "refresh"}));

        assert!(parse_result(r#"{"ok":true,"rc":0,"tail":[]}"#).is_ok());
        let e = parse_result(r#"{"ok":false,"rc":100,"cancelled":false,"tail":["E: Failed to fetch x  404  Not Found"],"note":""}"#)
            .unwrap_err();
        assert_eq!(e.kind, "Failed");
        assert!(e.stale_lists());
        assert!(e.message.contains("100"));
        assert_eq!(parse_result(r#"{"ok":false,"cancelled":true}"#).unwrap_err().kind, "Cancelled");
        assert_eq!(parse_result("nonsense").unwrap_err().kind, "Failed");

        let e = error_from_reply("io.github.nfuaos.Install1.Error.Dismissed", "Authorization was dismissed");
        assert!(e.dismissed());
        assert_eq!(error_from_reply("io.github.nfuaos.Install1.Error.Busy", "another job").kind, "Busy");
        assert_eq!(error_from_reply("org.freedesktop.DBus.Error.ServiceUnknown", "").kind, "NotInstalled");
    }

    /// Stand-in `Install1`: checks the request, emits Progress for its token (plus one for a
    /// foreign token), then answers with `reply`.
    fn fake_helper(bus: &PrivateBus, reply: Result<&'static str, (&'static str, &'static str)>) -> std::thread::JoinHandle<Value> {
        let conn = bus.connect();
        conn.request_name(BUS_NAME).unwrap();
        std::thread::spawn(move || {
            let mut it = MessageIterator::from(&conn);
            loop {
                let msg = it.next().unwrap().unwrap();
                let hdr = msg.header();
                if msg.message_type() != MsgType::MethodCall || hdr.member().map(|m| m.as_str()) != Some("Run") {
                    continue;
                }
                assert!(msg.primary_header().flags().contains(Flags::AllowInteractiveAuth), "polkit may prompt");
                let req: Value = serde_json::from_str(&msg.body().deserialize::<String>().unwrap()).unwrap();
                let tok = req["token"].as_str().unwrap().to_string();
                for (t, phase, pct) in [("0000000000000000", "download", 99.0), (tok.as_str(), "download", 50.0), (tok.as_str(), "install", 80.0)] {
                    conn.emit_signal(None::<&str>, OBJ_PATH, IFACE, "Progress", &(t, phase, pct, "text")).unwrap();
                }
                match reply {
                    Ok(body) => conn.reply(&hdr, &(body.to_string(),)).unwrap(),
                    Err((name, detail)) => {
                        let en = zbus::names::ErrorName::try_from(name).unwrap();
                        conn.reply_error(&hdr, en, &(detail,)).unwrap()
                    }
                }
                return req;
            }
        })
    }

    #[test]
    fn helper_client_end_to_end_on_a_private_bus() {
        let Some(bus) = PrivateBus::start() else {
            eprintln!("dbus-daemon not available: skipped");
            return;
        };
        // Success, with this job's progress only.
        let server = fake_helper(&bus, Ok(r#"{"ok":true,"rc":0,"tail":[]}"#));
        let pkg = HelperPkg::new(bus.connect());
        let seen = RefCell::new(Vec::new());
        pkg.install("openssh-server", &mut |p, pct| seen.borrow_mut().push((p.to_string(), pct))).unwrap();
        let req = server.join().unwrap();
        assert_eq!(req["op"], "install");
        assert_eq!(req["packages"], json!(["openssh-server"]));
        assert_eq!(*seen.borrow(), [("download".to_string(), 50.0), ("install".to_string(), 80.0)]);

        // Password dialog closed: a typed error.
        let server = fake_helper(&bus, Err(("io.github.nfuaos.Install1.Error.Dismissed", "Authorization was dismissed")));
        let pkg = HelperPkg::new(bus.connect());
        let e = pkg.install("openssh-server", &mut |_, _| {}).unwrap_err();
        server.join().unwrap();
        assert!(e.dismissed(), "{e:?}");

        // Job ran and failed: tail comes through.
        let server = fake_helper(&bus, Ok(r#"{"ok":false,"rc":100,"tail":["E: Unable to fetch some archives"],"note":""}"#));
        let e = HelperPkg::new(bus.connect()).refresh(&mut |_, _| {}).unwrap_err();
        assert_eq!(server.join().unwrap()["op"], "refresh");
        assert!(e.stale_lists());

        // Nobody owns the name: NotInstalled (auto-start is impossible on this bus).
        let e = HelperPkg::new(bus.connect()).install("openssh-server", &mut |_, _| {}).unwrap_err();
        assert_eq!(e.kind, "NotInstalled", "{e:?}");

        // A helper that takes the call and never answers: the wait ends instead of hanging.
        let silent = bus.connect();
        silent.request_name(BUS_NAME).unwrap();
        let t = new_token();
        let t0 = Instant::now();
        let e = HelperPkg::new(bus.connect())
            .run_bounded(&run_request(&t, "refresh", &[]), &t, &mut |_, _| {}, Duration::from_millis(300))
            .unwrap_err();
        assert_eq!((e.kind.as_str(), e.message.as_str()), ("NoReply", HELPER_SILENT));
        assert!(t0.elapsed() < Duration::from_secs(5));
        drop(silent);
    }

    #[test]
    fn job_wakes_the_main_loop_and_reports_the_result() {
        use crate::remote_ssh::{AccessAction, AccessOutcome, AccessStage};
        use crate::ssh_firewall::FwStep;

        fn wait(job: &mut SshAccessJob) -> Option<Result<AccessOutcome, PkgError>> {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let mut pfd = libc::pollfd { fd: job.wake_fd(), events: libc::POLLIN, revents: 0 };
                // SAFETY: one valid pollfd.
                unsafe { libc::poll(&mut pfd, 1, 1000) };
                job.drain();
                if let Some(r) = job.take_result() {
                    return Some(r);
                }
            }
            None
        }

        let done = AccessOutcome {
            action: AccessAction::Enable,
            installed: true,
            units_changed: true,
            firewall: FwStep::Added("r1".into()),
            blocked_here: false,
        };
        let out = done.clone();
        let mut job = SshAccessJob::start(
            None,
            AccessAction::Enable,
            Box::new(move |stage| {
                stage(AccessStage::Downloading(10.0));
                stage(AccessStage::OpeningPort);
                Ok(out)
            }),
        )
        .unwrap();
        assert_eq!(job.action(), AccessAction::Enable);
        assert_eq!(wait(&mut job), Some(Ok(done)));
        assert_eq!(job.stage(), Some(AccessStage::OpeningPort));

        // Gate: refused on the worker before the work (and its D-Bus clients) runs.
        let mut job = SshAccessJob::start(
            Some("Started from an automation session".into()),
            AccessAction::Disable,
            Box::new(|_| panic!("no clients may be built under the gate")),
        )
        .unwrap();
        assert_eq!(wait(&mut job).unwrap().unwrap_err().kind, "AutomationSession");
        assert_eq!(job.stage(), None);
    }
}
