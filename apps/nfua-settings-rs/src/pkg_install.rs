//! Package installs through the system's own privileged path: the root helper
//! `io.github.nfuaos.Install1` (`nfua-helperd`) on the system bus.
//!
//! The helper checks the request, asks polkit for the administrator password, refuses automation
//! sessions on its own, makes a restore point and reports `Progress` signals for the job token.
//! The call and its signals share one connection: the message stream is opened before the match
//! rule and the call, and the reply is picked out by its serial, so no signal is missed and no
//! listener thread is left behind. A helper that stays silent for [`SILENCE_TIMEOUT`] ends the
//! wait, so a running install never stays busy forever. No terminal, no `pkexec`, no `sudo`.
//!
//! Call [`install_packages`] off the UI thread: it blocks while polkit shows its dialog.

use std::future::Future;
use std::pin::{pin, Pin};
use std::task::Poll;
use std::time::Duration;

use serde_json::{json, Value};
use zbus::blocking::Connection;
use zbus::export::futures_core::Stream;
use zbus::message::{Flags, Message, Type as MsgType};

pub const BUS_NAME: &str = "io.github.nfuaos.Install1";
pub const OBJ_PATH: &str = "/io/github/nfuaos/Install1";
pub const IFACE: &str = "io.github.nfuaos.Install1";
/// Error names on the wire: `io.github.nfuaos.Install1.Error.<Kind>`.
const ERR_PREFIX: &str = "io.github.nfuaos.Install1.Error.";
/// Longest time without any word from the helper (password dialog, download, install).
pub const SILENCE_TIMEOUT: Duration = Duration::from_secs(600);
/// Longest wait for the bus itself (adding or removing the signal match).
const BUS_TIMEOUT: Duration = Duration::from_secs(25);
/// What a helper that went silent reports.
pub const HELPER_SILENT: &str = "The package helper stopped answering.";

/// Runs `fut` to completion, or `None` once `limit` passed.
fn within<T>(fut: impl Future<Output = T>, limit: Duration) -> Option<T> {
    let mut fut = pin!(fut);
    let mut timer = async_io::Timer::after(limit);
    async_io::block_on(std::future::poll_fn(|cx| {
        if let Poll::Ready(r) = fut.as_mut().poll(cx) {
            return Poll::Ready(Some(r));
        }
        if Pin::new(&mut timer).poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        Poll::Pending
    }))
}

/// Why an install did not happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkgError {
    /// Helper error kind (`NotAuthorized`, `Dismissed`, `Busy`, ...), `Failed` for a job that ran
    /// and failed, `Bus` / `NoReply` / `NotInstalled` for transport problems.
    pub kind: String,
    pub message: String,
    /// Last lines of the package manager output.
    pub tail: Vec<String>,
}

impl PkgError {
    pub fn new(kind: &str, message: impl Into<String>) -> Self {
        Self { kind: kind.into(), message: message.into(), tail: Vec::new() }
    }

    /// The user closed the password dialog (or said no): nothing worth an error message.
    pub fn dismissed(&self) -> bool {
        matches!(self.kind.as_str(), "Dismissed" | "NotAuthorized" | "Cancelled")
    }

    /// The download failed the way stale package lists make it fail (404 on an old version).
    pub fn stale_lists(&self) -> bool {
        self.kind == "Failed"
            && self.tail.iter().chain(std::iter::once(&self.message)).any(|l| {
                l.contains("Failed to fetch")
                    || l.contains("Unable to fetch some archives")
                    || l.contains("404  Not Found")
                    || l.contains("Unable to locate package")
                    || l.contains("has no installation candidate")
            })
    }

    /// One line for a status banner: the message, plus the last package manager line.
    pub fn summary(&self) -> String {
        let last = self.tail.iter().rev().map(|l| l.trim()).find(|l| !l.is_empty());
        match last {
            Some(l) if l != self.message.trim() => format!("{} ({l})", self.message.trim()),
            _ => self.message.trim().to_string(),
        }
    }
}

/// Where a running install is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Stage {
    /// Waiting for the administrator password.
    Authorizing,
    /// The helper works out what will change.
    Checking,
    Refreshing,
    Downloading(f64),
    Installing(f64),
}

impl Stage {
    /// From a helper `Progress` signal (`phase`, `percent`).
    pub fn from_helper(phase: &str, percent: f64) -> Self {
        let p = if percent.is_finite() { percent.clamp(0.0, 100.0) } else { 0.0 };
        match phase {
            "authorize" => Self::Authorizing,
            "download" => Self::Downloading(p),
            "install" | "done" => Self::Installing(p),
            "refresh" => Self::Refreshing,
            _ => Self::Checking,
        }
    }
}

/// The package operations the install flow needs (the helper, or a fake in tests).
pub trait PkgOps {
    /// Install `packages` in one job; `progress` gets the helper's (`phase`, `percent`) updates.
    fn install(&self, packages: &[&str], note: &str, progress: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError>;
    /// Refresh the package lists.
    fn refresh(&self, progress: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError>;
}

/// Install `packages`; when the download fails on stale package lists, refresh them once and try
/// again. `stage` sees every step.
pub fn install_packages(
    pkg: &dyn PkgOps,
    packages: &[&str],
    note: &str,
    stage: &mut dyn FnMut(Stage),
) -> Result<(), PkgError> {
    if packages.is_empty() {
        return Err(PkgError::new("Invalid", "No package to install."));
    }
    stage(Stage::Authorizing);
    let mut fwd = |phase: &str, pct: f64| stage(Stage::from_helper(phase, pct));
    match pkg.install(packages, note, &mut fwd) {
        Ok(()) => Ok(()),
        Err(e) if e.stale_lists() => {
            fwd("refresh", 0.0);
            pkg.refresh(&mut |_, _| fwd("refresh", 0.0))?;
            pkg.install(packages, note, &mut fwd)
        }
        Err(e) => Err(e),
    }
}

/// 32 hex digits from the kernel's random pool (the helper wants 16..64 hex digits).
pub fn new_token() -> String {
    let mut buf = [0u8; 16];
    // SAFETY: getrandom fills at most `buf.len()` bytes of a valid buffer.
    let n = unsafe { libc::getrandom(buf.as_mut_ptr().cast(), buf.len(), 0) };
    if n != buf.len() as isize {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        buf = (t ^ (u128::from(std::process::id()) << 64)).to_le_bytes();
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// The `Run` request for one operation (`install` with packages and a restore point, or `refresh`).
pub fn run_request(token: &str, op: &str, packages: &[&str], note: &str) -> Value {
    let mut v = json!({ "token": token, "op": op });
    if !packages.is_empty() {
        v["packages"] = json!(packages);
        v["restore"] = json!({ "type": "Install" });
        // The helper takes one line of at most 300 characters.
        let note: String = note.chars().filter(|c| !c.is_control()).take(300).collect();
        if !note.trim().is_empty() {
            v["note"] = json!(note);
        }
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

/// `io.github.nfuaos.Install1` on one bus connection.
pub struct HelperPkg {
    conn: Connection,
}

impl HelperPkg {
    pub fn new(conn: Connection) -> Self {
        Self { conn }
    }

    /// The system bus.
    pub fn system() -> Result<Self, PkgError> {
        Connection::system().map(Self::new).map_err(|e| PkgError::new("Bus", e.to_string()))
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
        let dbus = |method: &'static str, rule: &str| -> Result<(), PkgError> {
            let body = (rule,);
            let call = self.conn.inner().call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                method,
                &body,
            );
            match within(call, BUS_TIMEOUT) {
                Some(r) => r.map(drop).map_err(bus),
                None => Err(PkgError::new("NoReply", HELPER_SILENT)),
            }
        };
        // 1. Listen first: every message this connection receives (signals routed by the match
        //    rule below, and the method reply).
        let mut incoming = pin!(zbus::MessageStream::from(self.conn.inner()));
        // 2. Ask the bus for this job's Progress signals only (arg0 = our token).
        let rule = format!(
            "type='signal',sender='{BUS_NAME}',path='{OBJ_PATH}',interface='{IFACE}',member='Progress',arg0='{token}'"
        );
        dbus("AddMatch", &rule)?;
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
    fn install(&self, packages: &[&str], note: &str, progress: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError> {
        let token = new_token();
        self.run(&run_request(&token, "install", packages, note), &token, progress)
    }

    fn refresh(&self, progress: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError> {
        let token = new_token();
        self.run(&run_request(&token, "refresh", &[], ""), &token, progress)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use zbus::blocking::MessageIterator;

    #[test]
    fn tokens_requests_and_results() {
        let t = new_token();
        assert_eq!(t.len(), 32);
        assert!(t.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_ne!(t, new_token());

        let r = run_request(&t, "install", &["orca", "espeak-ng"], "Screen reader\n(from Settings)");
        assert_eq!(r["op"], "install");
        assert_eq!(r["packages"], json!(["orca", "espeak-ng"]));
        assert_eq!(r["restore"], json!({"type": "Install"}));
        assert_eq!(r["note"], "Screen reader(from Settings)", "one line for the helper");
        // Only keys the helper's check_request knows.
        for k in r.as_object().unwrap().keys() {
            assert!(["token", "op", "packages", "note", "restore"].contains(&k.as_str()), "{k}");
        }
        assert_eq!(run_request(&t, "refresh", &[], "ignored"), json!({"token": t, "op": "refresh"}));
        let long = "x".repeat(400);
        assert_eq!(run_request(&t, "install", &["a"], &long)["note"].as_str().unwrap().len(), 300);

        assert!(parse_result(r#"{"ok":true,"rc":0,"tail":[]}"#).is_ok());
        let e = parse_result(r#"{"ok":false,"rc":100,"cancelled":false,"tail":["E: Failed to fetch x  404  Not Found"],"note":""}"#)
            .unwrap_err();
        assert_eq!(e.kind, "Failed");
        assert!(e.stale_lists());
        assert!(e.message.contains("100"));
        assert!(e.summary().contains("404"), "{}", e.summary());
        assert_eq!(parse_result(r#"{"ok":false,"cancelled":true}"#).unwrap_err().kind, "Cancelled");
        assert_eq!(parse_result("nonsense").unwrap_err().kind, "Failed");

        let e = error_from_reply("io.github.nfuaos.Install1.Error.Dismissed", "Authorization was dismissed");
        assert!(e.dismissed());
        assert_eq!(error_from_reply("io.github.nfuaos.Install1.Error.Busy", "another job").kind, "Busy");
        assert!(!error_from_reply("io.github.nfuaos.Install1.Error.Busy", "another job").dismissed());
        assert_eq!(error_from_reply("org.freedesktop.DBus.Error.ServiceUnknown", "").kind, "NotInstalled");
        assert!(error_from_reply("org.freedesktop.DBus.Error.AccessDenied", "").dismissed());

        assert_eq!(Stage::from_helper("download", 140.0), Stage::Downloading(100.0));
        assert_eq!(Stage::from_helper("install", f64::NAN), Stage::Installing(0.0));
        assert_eq!(Stage::from_helper("authorize", 0.0), Stage::Authorizing);
        assert_eq!(Stage::from_helper("resolve", 0.0), Stage::Checking);
    }

    /// Scripted [`PkgOps`]: answers installs from a queue and records every call.
    struct Script {
        installs: RefCell<Vec<Result<(), PkgError>>>,
        calls: RefCell<Vec<String>>,
    }
    impl PkgOps for Script {
        fn install(&self, packages: &[&str], note: &str, p: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError> {
            self.calls.borrow_mut().push(format!("install {} [{note}]", packages.join(" ")));
            p("download", 40.0);
            self.installs.borrow_mut().remove(0)
        }
        fn refresh(&self, p: &mut dyn FnMut(&str, f64)) -> Result<(), PkgError> {
            self.calls.borrow_mut().push("refresh".into());
            p("refresh", 0.0);
            Ok(())
        }
    }

    #[test]
    fn stale_lists_refresh_once_and_other_errors_pass_through() {
        let stale = PkgError { kind: "Failed".into(), message: "x".into(), tail: vec!["E: Unable to fetch some archives".into()] };
        let s = Script { installs: RefCell::new(vec![Err(stale.clone()), Ok(())]), calls: RefCell::default() };
        let mut stages = Vec::new();
        install_packages(&s, &["orca", "espeak-ng"], "why", &mut |st| stages.push(st)).unwrap();
        assert_eq!(*s.calls.borrow(), ["install orca espeak-ng [why]", "refresh", "install orca espeak-ng [why]"]);
        assert_eq!(stages[0], Stage::Authorizing);
        assert!(stages.contains(&Stage::Refreshing) && stages.contains(&Stage::Downloading(40.0)));

        // Still stale after the refresh: the second error is the answer, no loop.
        let s = Script { installs: RefCell::new(vec![Err(stale.clone()), Err(stale.clone())]), calls: RefCell::default() };
        assert_eq!(install_packages(&s, &["orca"], "", &mut |_| {}).unwrap_err(), stale);
        assert_eq!(s.calls.borrow().len(), 3);

        // A closed password dialog is never retried.
        let s = Script {
            installs: RefCell::new(vec![Err(error_from_reply("io.github.nfuaos.Install1.Error.Dismissed", "no"))]),
            calls: RefCell::default(),
        };
        assert!(install_packages(&s, &["orca"], "", &mut |_| {}).unwrap_err().dismissed());
        assert_eq!(s.calls.borrow().len(), 1);

        let s = Script { installs: RefCell::default(), calls: RefCell::default() };
        assert_eq!(install_packages(&s, &[], "", &mut |_| {}).unwrap_err().kind, "Invalid");
        assert!(s.calls.borrow().is_empty());
    }

    /// A private `dbus-daemon` (its own socket in a temp dir, never the real buses), reaped by its
    /// own Child handle.
    struct PrivateBus {
        child: Child,
        addr: String,
        dir: std::path::PathBuf,
    }
    impl PrivateBus {
        fn start() -> Option<Self> {
            let dir = std::env::temp_dir().join(format!("nfua-settings-bus-{}-{}", std::process::id(), new_token()));
            std::fs::create_dir_all(&dir).ok()?;
            let mut child = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
                .arg(format!("--address=unix:path={}", dir.join("bus").display()))
                .env("XDG_RUNTIME_DIR", &dir)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let mut line = String::new();
            BufReader::new(child.stdout.take()?).read_line(&mut line).ok()?;
            Some(Self { child, addr: line.trim().to_string(), dir })
        }
        fn connect(&self) -> Connection {
            zbus::blocking::connection::Builder::address(self.addr.as_str()).unwrap().build().unwrap()
        }
    }
    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Stand-in `Install1`: checks the call, emits Progress for its token (plus one for a foreign
    /// token), then answers with `reply`.
    fn fake_helper(
        bus: &PrivateBus,
        reply: Result<&'static str, (&'static str, &'static str)>,
    ) -> std::thread::JoinHandle<Value> {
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
                for (t, phase, pct) in
                    [("0000000000000000", "download", 99.0), (tok.as_str(), "download", 50.0), (tok.as_str(), "install", 80.0)]
                {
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
        pkg.install(&["orca", "espeak-ng"], "Screen reader", &mut |p, pct| seen.borrow_mut().push((p.to_string(), pct)))
            .unwrap();
        let req = server.join().unwrap();
        assert_eq!(req["op"], "install");
        assert_eq!(req["packages"], json!(["orca", "espeak-ng"]));
        assert_eq!(req["restore"], json!({"type": "Install"}));
        assert_eq!(*seen.borrow(), [("download".to_string(), 50.0), ("install".to_string(), 80.0)]);

        // Password dialog closed: a typed error.
        let server = fake_helper(&bus, Err(("io.github.nfuaos.Install1.Error.Dismissed", "Authorization was dismissed")));
        let e = HelperPkg::new(bus.connect()).install(&["orca"], "", &mut |_, _| {}).unwrap_err();
        server.join().unwrap();
        assert!(e.dismissed(), "{e:?}");

        // Job ran and failed on stale lists: the whole flow refreshes and retries.
        let server = fake_helper(&bus, Ok(r#"{"ok":false,"rc":100,"tail":["E: Unable to fetch some archives"],"note":""}"#));
        let e = HelperPkg::new(bus.connect()).install(&["orca"], "", &mut |_, _| {}).unwrap_err();
        assert_eq!(server.join().unwrap()["op"], "install");
        assert!(e.stale_lists());

        // Nobody owns the name: NotInstalled (auto-start is impossible on this bus).
        let e = HelperPkg::new(bus.connect()).install(&["orca"], "", &mut |_, _| {}).unwrap_err();
        assert_eq!(e.kind, "NotInstalled", "{e:?}");

        // A helper that takes the call and never answers: the wait ends, the job is not busy forever.
        let silent = bus.connect();
        silent.request_name(BUS_NAME).unwrap();
        let t = new_token();
        let t0 = std::time::Instant::now();
        let e = HelperPkg::new(bus.connect())
            .run_bounded(&run_request(&t, "refresh", &[], ""), &t, &mut |_, _| {}, Duration::from_millis(300))
            .unwrap_err();
        assert_eq!((e.kind.as_str(), e.message.as_str()), ("NoReply", HELPER_SILENT));
        assert!(t0.elapsed() < Duration::from_secs(5));
        drop(silent);
    }
}
