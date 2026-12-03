//! Who is calling, may they do it, and a record of what happened.
//!
//! * `Authority` / `BusAuthority`: caller identity from the bus daemon and the decision of
//!   `org.freedesktop.PolicyKit1.Authority`. Every error on the way is a refusal.
//! * `AutomationGate`: refuses changes asked for from an automation session.
//! * `AuditLog`: one JSON object per line in `<state dir>/changes.log`.

use crate::error::{HelperError, Kind, Result};
use crate::store;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use zbus::blocking::Connection;
use zbus::zvariant::Value as ZValue;

/// The caller of one request, as the bus daemon knows it (never as the message claims it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    /// Unique bus name (`:1.42`).
    pub sender: String,
    pub uid: u32,
    pub pid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Authorized,
    Denied,
    Dismissed,
}

impl Verdict {
    pub fn into_result(self) -> Result<()> {
        match self {
            Verdict::Authorized => Ok(()),
            Verdict::Denied => {
                Err(HelperError::new(Kind::NotAuthorized, "permission was not given"))
            }
            Verdict::Dismissed => {
                Err(HelperError::new(Kind::Dismissed, "the password prompt was closed"))
            }
        }
    }
}

pub trait Authority: Send + Sync {
    fn identify(&self, sender: &str) -> std::result::Result<Caller, String>;
    /// `interactive` lets polkit show the password prompt. `Err` is treated as a refusal.
    fn check(&self, sender: &str, action: &str, interactive: bool)
        -> std::result::Result<Verdict, String>;
}

/// Ask, and turn every problem into a refusal.
pub fn authorize(auth: &dyn Authority, sender: &str, action: &str, interactive: bool) -> Result<()> {
    match auth.check(sender, action, interactive) {
        Ok(v) => v.into_result(),
        Err(e) => Err(HelperError::new(
            Kind::NotAuthorized,
            format!("permission could not be checked, so it was not given ({e})"),
        )),
    }
}

/// Identity for a request; unknown callers are refused.
pub fn identify(auth: &dyn Authority, sender: Option<&str>) -> Result<Caller> {
    let refuse = |why: String| HelperError::new(Kind::NotAuthorized, why);
    let sender = sender
        .filter(|s| s.starts_with(':'))
        .ok_or_else(|| refuse("the caller has no unique bus name".into()))?;
    auth.identify(sender)
        .map_err(|e| refuse(format!("the caller could not be identified ({e})")))
}

/// The answer of `CheckAuthorization`: (is_authorized, is_challenge, details).
pub fn decide(authorized: bool, _challenge: bool, details: &HashMap<String, String>) -> Verdict {
    if authorized {
        Verdict::Authorized
    } else if details.get("polkit.dismissed").is_some_and(|v| v == "true") {
        Verdict::Dismissed
    } else {
        Verdict::Denied
    }
}

/// The real thing, over the connection the helper already has.
pub struct BusAuthority {
    conn: Connection,
}

const POLKIT_BUS: &str = "org.freedesktop.PolicyKit1";
const POLKIT_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
const POLKIT_IFACE: &str = "org.freedesktop.PolicyKit1.Authority";
const ALLOW_INTERACTION: u32 = 1;

impl BusAuthority {
    pub fn new(conn: Connection) -> Self {
        Self { conn }
    }

    fn bus_u32(&self, method: &str, sender: &str) -> std::result::Result<u32, String> {
        self.conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                method,
                &(sender,),
            )
            .and_then(|m| m.body().deserialize::<u32>())
            .map_err(|e| e.to_string())
    }
}

impl Authority for BusAuthority {
    fn identify(&self, sender: &str) -> std::result::Result<Caller, String> {
        Ok(Caller {
            sender: sender.to_string(),
            uid: self.bus_u32("GetConnectionUnixUser", sender)?,
            pid: self.bus_u32("GetConnectionUnixProcessID", sender)?,
        })
    }

    fn check(
        &self,
        sender: &str,
        action: &str,
        interactive: bool,
    ) -> std::result::Result<Verdict, String> {
        // The subject is the bus name, not a pid: a pid can be reused, a unique name never is.
        let subject: (&str, HashMap<&str, ZValue<'_>>) =
            ("system-bus-name", HashMap::from([("name", ZValue::from(sender))]));
        let details: HashMap<&str, &str> = HashMap::new();
        let flags = if interactive { ALLOW_INTERACTION } else { 0 };
        let reply = self
            .conn
            .call_method(
                Some(POLKIT_BUS),
                POLKIT_PATH,
                Some(POLKIT_IFACE),
                "CheckAuthorization",
                &(subject, action, details, flags, ""),
            )
            .map_err(|e| e.to_string())?;
        let body = reply.body();
        let (ok, challenge, details): (bool, bool, HashMap<String, String>) =
            body.deserialize().map_err(|e| e.to_string())?;
        Ok(decide(ok, challenge, &details))
    }
}

/// Refuses changes when the caller, or a parent of it, carries an automation marker variable.
/// Which variables count is data (`automation.txt`, `prefix NAME` lines), never spelled in code.
pub trait Gate: Send + Sync {
    /// `Err` = refuse the change.
    fn check(&self, caller: &Caller) -> Result<()>;
}

pub struct AutomationGate {
    pub proc_dir: PathBuf,
    pub marker_files: Vec<PathBuf>,
}

/// Used when no list is installed, so a missing data file alone never refuses every change.
const BUILT_IN: &str = include_str!("../data/automation.txt");

/// The `prefix NAME` lines of a marker list.
fn parse_markers(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.split('#').next().unwrap_or("").trim().strip_prefix("prefix "))
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

const OWN_MARKER: &str = "NFUA_AUTOMATION";
const MAX_DEPTH: usize = 128;

impl AutomationGate {
    pub fn new(cfg: &crate::Config) -> Self {
        Self {
            proc_dir: cfg.path("/proc"),
            marker_files: vec![
                cfg.path("/usr/share/nfua/automation.txt"),
                cfg.path("/usr/lib/python3/dist-packages/nfua_common/data/automation.txt"),
            ],
        }
    }

    /// The installed list wins; one without any marker in it does not count as a list.
    fn prefixes(&self) -> Vec<String> {
        self.marker_files
            .iter()
            .filter_map(|f| fs::read_to_string(f).ok())
            .map(|text| parse_markers(&text))
            .find(|found| !found.is_empty())
            .unwrap_or_else(|| parse_markers(BUILT_IN))
    }

    fn parent(&self, pid: u32) -> Option<u32> {
        let stat = fs::read_to_string(self.proc_dir.join(pid.to_string()).join("stat")).ok()?;
        stat.get(stat.rfind(')')? + 1..)?.split_whitespace().nth(1)?.parse().ok()
    }
}

impl Gate for AutomationGate {
    fn check(&self, caller: &Caller) -> Result<()> {
        let refuse = |why: &str| Err(HelperError::new(Kind::AutomationSession, why));
        let prefixes = self.prefixes();
        if prefixes.is_empty() {
            return refuse("the list of automation markers (automation.txt) is missing, so changes are refused");
        }
        let mut pid = caller.pid;
        for _ in 0..MAX_DEPTH {
            if pid <= 1 {
                return if caller.pid == 0 { refuse("the calling process is unknown") } else { Ok(()) };
            }
            let Ok(env) = fs::read(self.proc_dir.join(pid.to_string()).join("environ")) else {
                return refuse("the calling process could not be checked");
            };
            // The name alone counts, as in the old helpers: an empty value is a marker too.
            let marked = env.split(|b| *b == 0).any(|entry| {
                let name = entry.split(|b| *b == b'=').next().unwrap_or(entry);
                name == OWN_MARKER.as_bytes() || prefixes.iter().any(|p| name.starts_with(p.as_bytes()))
            });
            if marked {
                return refuse("changes are refused for a program started from an automation session");
            }
            match self.parent(pid) {
                Some(p) => pid = p,
                None => return refuse("the calling process could not be checked"),
            }
        }
        refuse("the chain of calling processes is too long to check")
    }
}

/// Append-only JSON log of every change that was asked for.
pub struct AuditLog {
    path: PathBuf,
}

const ROTATE_BYTES: u64 = 4 * 1024 * 1024;

impl AuditLog {
    pub fn new(state_dir: &Path) -> Self {
        Self { path: state_dir.join("changes.log") }
    }

    /// `event`: `denied`, `begin`, `done` or `failed`. `request` holds names, never secret values.
    pub fn write(
        &self,
        event: &str,
        caller: &Caller,
        method: &str,
        action: &str,
        request: &Value,
        detail: &str,
    ) -> std::io::Result<()> {
        if let Some(d) = self.path.parent() {
            store::ensure_dir(d, 0o755)?;
        }
        if fs::symlink_metadata(&self.path).map(|m| m.len() > ROTATE_BYTES).unwrap_or(false) {
            fs::rename(&self.path, self.path.with_extension("log.1"))?;
        }
        // One write call per line: serde escapes control characters, so no entry can fake another.
        let mut line = json!({
            "time": store::unix_now(), "event": event, "method": method, "action": action,
            "uid": caller.uid, "pid": caller.pid, "sender": caller.sender,
            "request": request, "detail": detail,
        })
        .to_string();
        line.push('\n');
        let mut f = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path)?;
        f.write_all(line.as_bytes())?;
        f.sync_data()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{caller, temp_root, MockAuthority};

    #[test]
    fn polkit_answers_map_to_verdicts() {
        let none = HashMap::new();
        let dismissed = HashMap::from([("polkit.dismissed".to_string(), "true".to_string())]);
        assert_eq!(decide(true, false, &none), Verdict::Authorized);
        assert_eq!(decide(false, false, &none), Verdict::Denied);
        // A challenge that was not met is not a permission.
        assert_eq!(decide(false, true, &none), Verdict::Denied);
        assert_eq!(decide(false, true, &dismissed), Verdict::Dismissed);
    }

    #[test]
    fn every_polkit_problem_is_a_refusal() {
        let a = MockAuthority::answering(Err("no such service".into()));
        assert_eq!(authorize(&a, ":1.5", "x", true).unwrap_err().kind, Kind::NotAuthorized);
        let a = MockAuthority::answering(Ok(Verdict::Denied));
        assert_eq!(authorize(&a, ":1.5", "x", true).unwrap_err().kind, Kind::NotAuthorized);
        let a = MockAuthority::answering(Ok(Verdict::Dismissed));
        assert_eq!(authorize(&a, ":1.5", "x", true).unwrap_err().kind, Kind::Dismissed);
        let a = MockAuthority::answering(Ok(Verdict::Authorized));
        assert!(authorize(&a, ":1.5", "x", true).is_ok());
    }

    #[test]
    fn callers_without_identity_are_refused() {
        let a = MockAuthority::answering(Ok(Verdict::Authorized));
        assert!(identify(&a, None).is_err());
        assert!(identify(&a, Some("org.example.Name")).is_err());
        assert!(identify(&a, Some(":1.unknown")).is_err());
        assert_eq!(identify(&a, Some(":1.5")).unwrap().uid, 1000);
    }

    fn gate_root(env: &[(u32, &str, u32)], markers: &str) -> (crate::testing::TempRoot, AutomationGate) {
        let r = temp_root("gate");
        for (pid, env, ppid) in env {
            r.write(&format!("/proc/{pid}/environ"), env);
            r.write(&format!("/proc/{pid}/stat"), &format!("{pid} (a ) b) S {ppid} 1 1"));
        }
        if !markers.is_empty() {
            r.write("/usr/share/nfua/automation.txt", markers);
        }
        let g = AutomationGate::new(&r.config());
        (r, g)
    }

    #[test]
    fn automation_gate_checks_the_whole_parent_chain() {
        let c = caller(50);
        let m = "# markers\nprefix DEMOBOT_ # example\n";
        let (_r, g) = gate_root(&[(50, "HOME=/h\0", 40), (40, "A=1\0", 1)], m);
        assert!(g.check(&c).is_ok());
        let (_r, g) = gate_root(&[(50, "HOME=/h\0", 40), (40, "DEMOBOT_X=1\0", 1)], m);
        assert_eq!(g.check(&c).unwrap_err().kind, Kind::AutomationSession);
        let (_r, g) = gate_root(&[(50, "NFUA_AUTOMATION=1\0", 1)], m);
        assert!(g.check(&c).is_err());
        // The variable counts, not its value: empty, "0" and no value at all are refused too.
        for env in ["DEMOBOT_X=\0", "A=1\0DEMOBOT_X\0", "NFUA_AUTOMATION=\0", "NFUA_AUTOMATION=0\0"] {
            for chain in [vec![(50, env, 1)], vec![(50, "A=1\0", 40), (40, env, 1)]] {
                let (_r, g) = gate_root(&chain, m);
                assert_eq!(g.check(&c).unwrap_err().kind, Kind::AutomationSession, "{env:?}");
            }
        }
        // A marker name inside another name or a value is not one.
        let (_r, g) = gate_root(&[(50, "X=DEMOBOT_X=1\0NOT_DEMOBOT_X=1\0", 1)], m);
        assert!(g.check(&c).is_ok());
    }

    #[test]
    fn automation_gate_fails_closed() {
        let c = caller(50);
        // An unreadable process, a broken parent chain, no pid.
        let (_r, g) = gate_root(&[], "prefix DEMOBOT_\n");
        assert!(g.check(&c).is_err());
        let (_r, g) = gate_root(&[(50, "A=1\0", 49)], "prefix DEMOBOT_\n");
        assert!(g.check(&c).is_err());
        let (_r, g) = gate_root(&[], "prefix DEMOBOT_\n");
        assert!(g.check(&caller(0)).is_err());
    }

    #[test]
    fn built_in_markers_are_used_only_without_an_installed_list() {
        let c = caller(50);
        let built_in = parse_markers(BUILT_IN);
        assert!(!built_in.is_empty());
        let marked = format!("{}X=1\0", built_in[0]);
        // No list, or one without any marker: the built-in one decides, in both directions.
        for list in ["", "# nothing\n"] {
            let (_r, g) = gate_root(&[(50, "A=1\0", 1)], list);
            assert!(g.check(&c).is_ok(), "{list:?}");
            let (_r, g) = gate_root(&[(50, "A=1\0", 40), (40, &marked, 1)], list);
            assert_eq!(g.check(&c).unwrap_err().kind, Kind::AutomationSession, "{list:?}");
        }
        // An installed list replaces it.
        let (_r, g) = gate_root(&[(50, "DEMOBOT_X=1\0", 1)], "prefix DEMOBOT_\n");
        assert!(g.check(&c).is_err());
        let (_r, g) = gate_root(&[(50, &marked, 1)], "prefix DEMOBOT_\n");
        assert!(g.check(&c).is_ok());
    }

    #[test]
    fn audit_lines_are_json_and_cannot_be_forged() {
        let r = temp_root("audit");
        let dir = r.path("/var/lib/nfua-x");
        let log = AuditLog::new(&dir);
        let c = caller(7);
        log.write("begin", &c, "M", "a.b", &json!({"name": "x\n{\"event\":\"done\"}"}), "").unwrap();
        log.write("done", &c, "M", "a.b", &json!({}), "ok").unwrap();
        let text = fs::read_to_string(dir.join("changes.log")).unwrap();
        let rows: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["event"], "begin");
        assert_eq!(rows[1]["uid"], 1000);
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir.join("changes.log")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn audit_log_does_not_follow_a_link() {
        let r = temp_root("auditlink");
        r.write("/victim", "keep");
        let dir = r.path("/var/lib/nfua-x");
        fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(r.path("/victim"), dir.join("changes.log")).unwrap();
        let log = AuditLog::new(&dir);
        assert!(log.write("begin", &caller(7), "M", "a", &json!({}), "").is_err());
        assert_eq!(r.read("/victim"), "keep");
    }

    /// `BusAuthority` against a stand-in on a private socket pair: the exact wire format that
    /// polkit and the bus daemon expect, and refusal when the answer is an error or nonsense.
    #[test]
    fn real_client_speaks_the_polkit_wire_format() {
        use std::os::unix::net::UnixStream;
        use zbus::blocking::{connection::Builder, MessageIterator};
        let (a, b) = UnixStream::pair().unwrap();
        let (tx, ready) = std::sync::mpsc::channel();
        let polkit = std::thread::spawn(move || {
            let conn = Builder::async_io_unix_stream(a)
                .server(zbus::Guid::from_static_str("0123456789abcdef0123456789abcdef").unwrap())
                .unwrap()
                .p2p()
                .build()
                .unwrap();
            let inbox = MessageIterator::from(&conn);
            tx.send(()).unwrap();
            let mut checks = 0;
            for m in inbox.map_while(std::result::Result::ok) {
                let h = m.header();
                match h.member().unwrap().as_str() {
                    "GetConnectionUnixUser" => conn.reply(&h, &1000u32).unwrap(),
                    "GetConnectionUnixProcessID" => conn.reply(&h, &77u32).unwrap(),
                    "CheckAuthorization" => {
                        assert_eq!(m.body().signature().to_string_no_parens(), "(sa{sv})sa{ss}us");
                        assert_eq!(h.interface().unwrap().as_str(), POLKIT_IFACE);
                        assert_eq!(h.path().unwrap().as_str(), POLKIT_PATH);
                        type Check = (
                            (String, HashMap<String, zbus::zvariant::OwnedValue>),
                            String,
                            HashMap<String, String>,
                            u32,
                            String,
                        );
                        let body = m.body();
                        let ((kind, subject), action, _, flags, _): Check = body.deserialize().unwrap();
                        assert_eq!(kind, "system-bus-name");
                        assert_eq!(subject["name"].downcast_ref::<&str>().unwrap(), ":1.9");
                        checks += 1;
                        let none = HashMap::<&str, &str>::new();
                        let closed = HashMap::from([("polkit.dismissed", "true")]);
                        match action.as_str() {
                            "yes" => {
                                assert_eq!(flags, 1);
                                conn.reply(&h, &((true, false, none),)).unwrap();
                            }
                            "no" => {
                                assert_eq!(flags, 0);
                                conn.reply(&h, &((false, true, none),)).unwrap();
                            }
                            "closed" => conn.reply(&h, &((false, false, closed),)).unwrap(),
                            "nonsense" => conn.reply(&h, &"yes").unwrap(),
                            _ => conn
                                .reply_error(&h, "org.freedesktop.PolicyKit1.Error.Failed", &"no such action")
                                .unwrap(),
                        }
                    }
                    other => panic!("{other}"),
                }
                if checks == 5 {
                    break;
                }
            }
            // Keep the connection until the last answer was read.
            conn.closed();
        });
        let conn = Builder::async_io_unix_stream(b).p2p().build().unwrap();
        ready.recv().unwrap();
        let auth = BusAuthority::new(conn.clone());
        assert_eq!(auth.identify(":1.9").unwrap(), Caller { sender: ":1.9".into(), uid: 1000, pid: 77 });
        assert!(authorize(&auth, ":1.9", "yes", true).is_ok());
        assert_eq!(authorize(&auth, ":1.9", "no", false).unwrap_err().kind, Kind::NotAuthorized);
        assert_eq!(authorize(&auth, ":1.9", "closed", true).unwrap_err().kind, Kind::Dismissed);
        assert_eq!(authorize(&auth, ":1.9", "nonsense", true).unwrap_err().kind, Kind::NotAuthorized);
        assert_eq!(authorize(&auth, ":1.9", "unknown", true).unwrap_err().kind, Kind::NotAuthorized);
        conn.close().unwrap();
        // Nobody answers any more: still a refusal.
        assert_eq!(authorize(&auth, ":1.9", "yes", true).unwrap_err().kind, Kind::NotAuthorized);
        drop(auth);
        polkit.join().unwrap();
    }
}
