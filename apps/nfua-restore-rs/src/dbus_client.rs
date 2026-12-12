//! Native `zbus` client for the root helper `io.github.nfuaos.Restore1`.
//!
//! Mirrors `nfua_restore/client.py`: connects to `$NFUA_RESTORE_BUS_ADDRESS` (test private bus)
//! or the system D-Bus, subscribes to `Progress(token, phase, percent, text)` signals, and
//! maps remote errors to the exact NFUA Restore `WORDS` messages.

use std::env;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;

use serde_json::{json, Map, Value};
use zbus::blocking::connection::Builder as ConnBuilder;
use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::MatchRule;

use crate::names;

pub const BUS_NAME: &str = "io.github.nfuaos.Restore1";
pub const OBJ_PATH: &str = "/io/github/nfuaos/Restore1";
pub const IFACE: &str = "io.github.nfuaos.Restore1";
pub const ERR_PREFIX: &str = "io.github.nfuaos.Restore1.Error.";

pub const REFUSED_KINDS: &[&str] = &[
    "AutomationSession",
    "NotAuthorized",
    "Dismissed",
    "NotInstalled",
    "Busy",
    "ProtectionOff",
];

#[derive(Debug, Clone)]
pub struct ServiceError {
    pub kind: String,
    pub message: String,
}

impl ServiceError {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }

    pub fn is_refused(&self) -> bool {
        REFUSED_KINDS.contains(&self.kind.as_str())
    }

    pub fn words(&self) -> String {
        match self.kind.as_str() {
            "NotAuthorized" => "Permission was not given. Nothing was changed.".into(),
            "Dismissed" => "The password prompt was closed. Nothing was changed.".into(),
            "AutomationSession" => "Restore points cannot be changed from an automation session.".into(),
            "NotInstalled" => words_not_installed().into(),
            "ProtectionOff" => words_protection_off().into(),
            "NoSpace" => self.message.clone(),
            "Busy" => "Another restore point job is running. Try again when it has finished.".into(),
            "Cancelled" => "Cancelled. No restore point was kept.".into(),
            "NotFound" => self.message.clone(),
            "Damaged" => self.message.clone(),
            "Invalid" => format!("The request was not accepted: {}", self.message),
            "Failed" => format!("It did not finish: {}", self.message),
            _ => self.message.clone(),
        }
    }
}

pub fn words_not_installed() -> &'static str {
    "The system part of Restore points is not installed yet: re-run the NFUA OS system setup."
}

pub fn words_protection_off() -> &'static str {
    "System protection is off. Turn it on with Configure first."
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.words())
    }
}

impl std::error::Error for ServiceError {}

fn open_connection(address: Option<&str>) -> Result<Connection, ServiceError> {
    let addr = address
        .map(ToString::to_string)
        .or_else(|| env::var("NFUA_RESTORE_BUS_ADDRESS").ok().filter(|s| !s.is_empty()));
    let res = if let Some(a) = addr {
        ConnBuilder::address(a.as_str())
            .and_then(|b| b.build())
    } else {
        Connection::system()
    };
    res.map_err(|e| {
        ServiceError::new(
            "NotInstalled",
            format!("the system bus cannot be reached: {e}"),
        )
    })
}

fn map_zbus_error(err: zbus::Error) -> ServiceError {
    if let zbus::Error::MethodError(name, desc, _msg) = &err {
        let remote = name.as_str();
        let msg = desc.clone().unwrap_or_else(|| err.to_string());
        if let Some(kind) = remote.strip_prefix(ERR_PREFIX) {
            return ServiceError::new(kind, msg);
        }
        if remote.contains("ServiceUnknown") || msg.contains("was not provided by any .service") {
            return ServiceError::new("NotInstalled", msg);
        }
        return ServiceError::new("Failed", msg);
    }
    let msg = err.to_string();
    if msg.contains("ServiceUnknown") || msg.contains("was not provided by any .service") {
        ServiceError::new("NotInstalled", msg)
    } else {
        ServiceError::new("Failed", msg)
    }
}

/// True when `io.github.nfuaos.Restore1` is running or activatable on the bus.
pub fn installed(address: Option<&str>) -> bool {
    let Ok(conn) = open_connection(address) else {
        return false;
    };
    let Ok(proxy) = Proxy::new(
        &conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    ) else {
        return false;
    };
    if let Ok(names_list) = proxy.call::<_, _, Vec<String>>("ListActivatableNames", &()) {
        if names_list.iter().any(|n| n == BUS_NAME) {
            return true;
        }
    }
    proxy
        .call::<_, _, bool>("NameHasOwner", &(BUS_NAME,))
        .unwrap_or(false)
}

pub fn helper_state_json() -> Value {
    if !installed(None) {
        return json!({ "installed": false });
    }
    match RestoreClient::connect(None).and_then(|c| c.get_info()) {
        Ok(mut m) => {
            m.insert("installed".into(), json!(true));
            Value::Object(m)
        }
        Err(e) => json!({ "installed": true, "error": e.words() }),
    }
}

pub struct RestoreClient {
    address: Option<String>,
    conn: Connection,
}

impl RestoreClient {
    pub fn connect(address: Option<&str>) -> Result<Self, ServiceError> {
        let conn = open_connection(address)?;
        Ok(Self {
            address: address.map(ToString::to_string),
            conn,
        })
    }

    fn proxy(&self) -> Result<Proxy<'_>, ServiceError> {
        Proxy::new(&self.conn, BUS_NAME, OBJ_PATH, IFACE).map_err(map_zbus_error)
    }

    pub fn get_info(&self) -> Result<Map<String, Value>, ServiceError> {
        let p = self.proxy()?;
        let s: String = p.call("GetInfo", &()).map_err(map_zbus_error)?;
        parse_json_obj(&s)
    }

    pub fn cancel(&self, token: &str) -> Result<bool, ServiceError> {
        let p = self.proxy()?;
        p.call("Cancel", &(token,)).map_err(map_zbus_error)
    }

    pub fn cancel_restore(&self) -> Result<bool, ServiceError> {
        let p = self.proxy()?;
        let tok = names::new_token();
        p.call("CancelRestore", &(tok.as_str(),))
            .map_err(map_zbus_error)
    }

    pub fn pin(&self, pid: &str, pinned: bool) -> Result<Map<String, Value>, ServiceError> {
        let p = self.proxy()?;
        let payload = json!({
            "token": names::new_token(),
            "id": pid,
            "pinned": pinned,
        })
        .to_string();
        let s: String = p.call("Pin", &(payload.as_str(),)).map_err(map_zbus_error)?;
        parse_json_obj(&s)
    }

    pub fn configure(&self, settings: &Map<String, Value>) -> Result<Map<String, Value>, ServiceError> {
        let p = self.proxy()?;
        let payload = json!({
            "token": names::new_token(),
            "settings": Value::Object(settings.clone()),
        })
        .to_string();
        let s: String = p
            .call("Configure", &(payload.as_str(),))
            .map_err(map_zbus_error)?;
        parse_json_obj(&s)
    }

    pub fn create<F>(
        &self,
        description: &str,
        ptype: &str,
        token: Option<&str>,
        on_progress: Option<F>,
    ) -> Result<Map<String, Value>, ServiceError>
    where
        F: FnMut(&str, f64, &str) + Send + 'static,
    {
        let tok = token.map(ToString::to_string).unwrap_or_else(names::new_token);
        let req = json!({
            "description": description,
            "type": ptype,
            "token": tok,
        });
        self.job("Create", req, on_progress)
    }

    pub fn delete<F>(
        &self,
        ids: &[String],
        on_progress: Option<F>,
    ) -> Result<Map<String, Value>, ServiceError>
    where
        F: FnMut(&str, f64, &str) + Send + 'static,
    {
        let req = json!({
            "ids": ids,
            "token": names::new_token(),
        });
        self.job("Delete", req, on_progress)
    }

    /// `now = true`: the helper makes the snapshot the system right away (btrfs, one restart);
    /// otherwise the restore runs at the next start.
    pub fn restore_when<F>(
        &self,
        pid: &str,
        now: bool,
        on_progress: Option<F>,
    ) -> Result<Map<String, Value>, ServiceError>
    where
        F: FnMut(&str, f64, &str) + Send + 'static,
    {
        let mut req = json!({
            "id": pid,
            "token": names::new_token(),
        });
        if now {
            req["when"] = json!("now");
        }
        self.job("Restore", req, on_progress)
    }

    /// The full record of a snapshot: whether the boot menu can start it, and what changed.
    pub fn describe(&self, pid: &str) -> Result<Map<String, Value>, ServiceError> {
        let p = self.proxy()?;
        let payload = json!({ "id": pid }).to_string();
        let s: String = p.call("Describe", &(payload.as_str(),)).map_err(map_zbus_error)?;
        parse_json_obj(&s)
    }

    /// Start a snapshot once at the next start (`"current"` = back to the current system).
    pub fn boot_once(&self, pid: &str) -> Result<Map<String, Value>, ServiceError> {
        let p = self.proxy()?;
        let payload = json!({ "id": pid, "token": names::new_token() }).to_string();
        let s: String = p.call("BootOnce", &(payload.as_str(),)).map_err(map_zbus_error)?;
        parse_json_obj(&s)
    }

    /// The helper can restore a btrfs snapshot at once (one restart instead of two).
    pub fn instant_restore(&self) -> bool {
        self.get_info().is_ok_and(|i| instant_from_info(&i))
    }

    fn job<F>(
        &self,
        method: &str,
        mut req: Value,
        on_progress: Option<F>,
    ) -> Result<Map<String, Value>, ServiceError>
    where
        F: FnMut(&str, f64, &str) + Send + 'static,
    {
        let token = req
            .get("token")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                let t = names::new_token();
                if let Some(m) = req.as_object_mut() {
                    m.insert("token".into(), json!(t));
                }
                t
            });

        let stop = Arc::new(AtomicBool::new(false));
        let mut listener: Option<(Connection, thread::JoinHandle<()>)> = None;

        if let Some(mut cb) = on_progress {
            let stop_c = Arc::clone(&stop);
            let tok_c = token.clone();
            // Subscribe before the call starts (no early Progress signal is lost) and keep a
            // handle on the signal connection: closing it is what ends the listener thread.
            // Without that, `MessageIterator` blocks until some later Progress signal arrives,
            // so every finished job left one thread and one bus connection behind.
            let sub = open_connection(self.address.as_deref()).ok().and_then(|sig_conn| {
                let rule = MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .interface(IFACE)
                    .ok()
                    .and_then(|b| b.member("Progress").ok())
                    .and_then(|b| b.path(OBJ_PATH).ok())
                    .map(|b| b.build())?;
                let iter = MessageIterator::for_match_rule(rule, &sig_conn, Some(64)).ok()?;
                Some((sig_conn, iter))
            });
            if let Some((sig_conn, iter)) = sub {
                let spawned = thread::Builder::new()
                    .name("nfua-restore-progress".into())
                    .spawn(move || {
                        for msg in iter {
                            if stop_c.load(Ordering::Relaxed) {
                                break;
                            }
                            if let Ok(m) = msg {
                                if let Ok((t, phase, pct, text)) =
                                    m.body().deserialize::<(String, String, f64, String)>()
                                {
                                    if t == tok_c {
                                        cb(&phase, pct, &text);
                                    }
                                }
                            }
                        }
                    });
                if let Ok(h) = spawned {
                    listener = Some((sig_conn, h));
                }
            }
        }

        let res = open_connection(self.address.as_deref()).and_then(|call_conn| {
            let proxy = Proxy::new(&call_conn, BUS_NAME, OBJ_PATH, IFACE).map_err(map_zbus_error)?;
            let payload = req.to_string();
            proxy
                .call::<_, _, String>(method, &(payload.as_str(),))
                .map_err(map_zbus_error)
        });

        stop.store(true, Ordering::Relaxed);
        if let Some((sig_conn, handle)) = listener {
            // Shutting the socket down ends the iterator, so the join returns promptly.
            let _ = sig_conn.close();
            let _ = handle.join();
        }

        let s = res?;
        parse_json_obj(&s)
    }
}

fn parse_json_obj(s: &str) -> Result<Map<String, Value>, ServiceError> {
    let val: Value = serde_json::from_str(s)
        .map_err(|e| ServiceError::new("Failed", format!("invalid JSON from helper: {e}")))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| ServiceError::new("Failed", "helper response was not a JSON object"))
}

/// `GetInfo` says: btrfs engine and the `instant-restore` feature.
pub fn instant_from_info(info: &Map<String, Value>) -> bool {
    info.get("engine").and_then(Value::as_str) == Some("btrfs")
        && info
            .get("features")
            .and_then(Value::as_array)
            .is_some_and(|f| f.iter().any(|x| x == "instant-restore"))
}

#[cfg(test)]
mod tests {

    #[test]
    fn instant_restore_is_feature_detected() {
        let info = |v: serde_json::Value| v.as_object().unwrap().clone();
        assert!(instant_from_info(&info(json!({"engine": "btrfs", "features": ["instant-restore", "boot-once"]}))));
        assert!(!instant_from_info(&info(json!({"engine": "rsync", "features": ["instant-restore"]}))));
        assert!(!instant_from_info(&info(json!({"engine": "btrfs", "version": "1.0"}))), "older helpers schedule as before");
    }

    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    /// Private `dbus-daemon` on a temp socket, killed by its own pid on drop.
    struct PrivateBus {
        child: Child,
        dir: std::path::PathBuf,
        address: String,
    }

    impl PrivateBus {
        fn start() -> Option<Self> {
            let dir = env::temp_dir().join(format!("nfua-restore-bus-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).ok()?;
            let conf = dir.join("bus.conf");
            std::fs::write(
                &conf,
                format!(
                    "<busconfig><type>session</type><listen>unix:dir={}</listen>\
                     <policy context=\"default\"><allow send_destination=\"*\"/>\
                     <allow receive_sender=\"*\"/><allow own=\"*\"/></policy></busconfig>",
                    dir.display()
                ),
            )
            .ok()?;
            let mut child = Command::new("dbus-daemon")
                .arg(format!("--config-file={}", conf.display()))
                .args(["--nofork", "--print-address=1", "--nopidfile"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let mut line = String::new();
            let ok = child
                .stdout
                .take()
                .map(|o| BufReader::new(o).read_line(&mut line).is_ok())
                .unwrap_or(false);
            let address = line.trim().to_string();
            let bus = Self { child, dir, address };
            (ok && !bus.address.is_empty()).then_some(bus)
        }
    }

    impl Drop for PrivateBus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn progress_threads() -> usize {
        std::fs::read_dir("/proc/self/task")
            .map(|rd| {
                rd.flatten()
                    .filter(|e| {
                        std::fs::read_to_string(e.path().join("comm"))
                            .is_ok_and(|c| c.trim_end() == "nfua-restore-pr")
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    #[test]
    fn test_job_progress_listener_never_outlives_the_call() {
        let Some(bus) = PrivateBus::start() else {
            eprintln!("dbus-daemon not available: skipped");
            return;
        };
        let client = RestoreClient::connect(Some(&bus.address)).expect("private bus");
        for _ in 0..3 {
            let t0 = Instant::now();
            // No helper owns the name: the call fails at once with NotInstalled.
            let res = client.delete(&["missing-id".to_string()], Some(|_: &str, _: f64, _: &str| {}));
            let err = res.expect_err("no helper on the private bus");
            assert_eq!(err.kind, "NotInstalled", "{err:?}");
            assert!(t0.elapsed() < Duration::from_secs(10), "job must not hang on the listener");
        }
        assert_eq!(progress_threads(), 0, "every Progress listener thread is joined");
    }
}
