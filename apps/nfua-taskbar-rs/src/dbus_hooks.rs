//! Session D-Bus service (`io.github.nfuaos.Taskbar` + `Hooks` + `org.gtk.Actions`)
//! and Lockscreen / Suspend grab-release watcher (`lockwatch.py` parity).
//!
//! Exports on the session bus:
//! - Bus name: `$NFUA_TASKBAR_APP_ID` or `"io.github.nfuaos.Taskbar"`
//! - Object path: `/{app_id with '.' -> '/'}` (default `"/io/github/nfuaos/Taskbar"`)
//! - Interface `"io.github.nfuaos.Taskbar.Hooks"`:
//!   - `Status() -> s`
//!   - `Get(s key) -> (bs)`
//!   - `Set(s key, s value_json) -> (bs)`
//!   - `SetMany(s json_object) -> (bs)`
//!   - `LogoState(s name, s word, u seconds) -> (bs)`
//!   - `ReleaseGrabs(s why) -> as`
//! - Interface `"org.gtk.Actions"`:
//!   - `Activate(s action_name, av params, a{sv} platform_data)`
//!
//! Also watches:
//! - System bus (or `$NFUA_TASKBAR_LOGIND_BUS`):
//!   - `org.freedesktop.login1.Manager.PrepareForSleep(b)` (fires when `true`)
//!   - `org.freedesktop.login1.Session.Lock` (filtered to this session's path when known)
//! - Session bus:
//!   - `io.github.nfuaos.LockScreen.Locking()`
//!
//! On any lock/sleep signal, immediately wakes the main loop to dismiss all popups/flyouts,
//! cancel active drags, release X11 keyboard/pointer grabs, and sync X11.

use std::collections::HashMap;
use std::env;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value as JsonValue};
use zbus::blocking::connection::Builder as ConnBuilder;
use zbus::blocking::{Connection, MessageIterator};
use zbus::interface;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

pub const DEFAULT_APP_ID: &str = "io.github.nfuaos.Taskbar";
#[allow(dead_code)]
pub const HOOKS_IFACE: &str = "io.github.nfuaos.Taskbar.Hooks";
#[allow(dead_code)]
pub const DEFAULT_OBJECT_PATH: &str = "/io/github/nfuaos/Taskbar";
pub const LOGIND_DEST: &str = "org.freedesktop.login1";
pub const LOGIND_MANAGER_PATH: &str = "/org/freedesktop/login1";
pub const LOCKSCREEN_IFACE: &str = "io.github.nfuaos.LockScreen";
pub const LOCKSCREEN_SIGNAL: &str = "Locking";

/// Resolve the D-Bus bus name, object path, and Hooks interface name for the taskbar,
/// matching `nfua-tray-rs` (`traycore.rs:882-920`) and Python `wire.py`.
pub fn taskbar_dbus_names() -> (String, String, String) {
    let app_id = env::var("NFUA_TASKBAR_APP_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_APP_ID.to_string());
    let path = format!("/{}", app_id.replace('.', "/"));
    let hooks = format!("{app_id}.Hooks");
    (app_id, path, hooks)
}

#[derive(Debug)]
pub enum HooksRequest {
    Status {
        reply: mpsc::SyncSender<String>,
    },
    Get {
        key: String,
        reply: mpsc::SyncSender<(bool, String)>,
    },
    Set {
        key: String,
        value_json: String,
        reply: mpsc::SyncSender<(bool, String)>,
    },
    SetMany {
        json_obj: String,
        reply: mpsc::SyncSender<(bool, String)>,
    },
    LogoState {
        name: String,
        word: String,
        seconds: u32,
        reply: mpsc::SyncSender<(bool, String)>,
    },
    ReleaseGrabs {
        why: String,
        reply: Option<mpsc::SyncSender<Vec<String>>>,
    },
    ActivateAction {
        action: String,
        param: Option<String>,
    },
}

#[derive(Debug, Clone, Default)]
pub struct LockWatchStatus {
    pub logind_connected: bool,
    pub session_path: Option<String>,
    pub lock_screen_signal: bool,
    pub error: Option<String>,
    pub released: Vec<(String, Vec<String>)>,
}

impl LockWatchStatus {
    pub fn record_release(&mut self, why: String, closed: Vec<String>) {
        self.released.push((why, closed));
        if self.released.len() > 20 {
            let drain = self.released.len() - 20;
            self.released.drain(..drain);
        }
    }

    pub fn to_json(&self) -> JsonValue {
        let recent: Vec<JsonValue> = self
            .released
            .iter()
            .rev()
            .take(5)
            .rev()
            .map(|(w, c)| json!({"why": w, "closed": c}))
            .collect();
        json!({
            "logind": self.logind_connected,
            "session_path": self.session_path,
            "error": self.error,
            "lock_screen_signal": self.lock_screen_signal,
            "released": recent,
        })
    }
}

#[derive(Clone)]
struct DispatchPipe {
    tx: mpsc::Sender<HooksRequest>,
    wake_wr: RawFd,
}

impl DispatchPipe {
    fn send(&self, req: HooksRequest) {
        if self.tx.send(req).is_ok() {
            let b: u8 = 1;
            unsafe {
                let _ = libc::write(self.wake_wr, &b as *const u8 as *const libc::c_void, 1);
            }
        }
    }
}

/// D-Bus `io.github.nfuaos.Taskbar.Hooks` object served on `/io/github/nfuaos/Taskbar`.
pub struct TaskbarHooksIface {
    pipe: DispatchPipe,
}

#[interface(name = "io.github.nfuaos.Taskbar.Hooks")]
impl TaskbarHooksIface {
    #[zbus(name = "Status")]
    fn status(&self) -> String {
        let (tx, rx) = mpsc::sync_channel(1);
        self.pipe.send(HooksRequest::Status { reply: tx });
        rx.recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| "{}".to_string())
    }

    #[zbus(name = "Get")]
    fn get(&self, key: String) -> (bool, String) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.pipe.send(HooksRequest::Get { key, reply: tx });
        rx.recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| (false, "taskbar did not answer".to_string()))
    }

    #[zbus(name = "Set")]
    fn set(&self, key: String, value_json: String) -> (bool, String) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.pipe.send(HooksRequest::Set {
            key,
            value_json,
            reply: tx,
        });
        rx.recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| (false, "taskbar did not answer".to_string()))
    }

    #[zbus(name = "SetMany")]
    fn set_many(&self, json_obj: String) -> (bool, String) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.pipe.send(HooksRequest::SetMany {
            json_obj,
            reply: tx,
        });
        rx.recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| (false, "taskbar did not answer".to_string()))
    }

    #[zbus(name = "LogoState")]
    fn logo_state(&self, name: String, word: String, seconds: u32) -> (bool, String) {
        let (tx, rx) = mpsc::sync_channel(1);
        self.pipe.send(HooksRequest::LogoState {
            name,
            word,
            seconds,
            reply: tx,
        });
        rx.recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| (false, "taskbar did not answer".to_string()))
    }

    #[zbus(name = "ReleaseGrabs")]
    fn release_grabs(&self, why: String) -> Vec<String> {
        let clean: String = why
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(80)
            .collect();
        let why_label = if clean.is_empty() {
            "ReleaseGrabs".to_string()
        } else {
            clean
        };
        let (tx, rx) = mpsc::sync_channel(1);
        self.pipe.send(HooksRequest::ReleaseGrabs {
            why: why_label,
            reply: Some(tx),
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap_or_default()
    }
}

/// Companion `org.gtk.Actions` interface on `/io/github/nfuaos/Taskbar` so `nfua-tray-rs`
/// (`tray-set`, `items-set`, `set`) and CLI actions (`pin`, `unpin`, `winx`, `mixer`,
/// `reload`, `refresh`, `quit`, `restart`) work directly over D-Bus too.
pub struct GtkActionsIface {
    pipe: DispatchPipe,
}

#[interface(name = "org.gtk.Actions")]
impl GtkActionsIface {
    #[zbus(name = "Activate")]
    fn activate(
        &self,
        action_name: String,
        params: Vec<OwnedValue>,
        _platform_data: HashMap<String, OwnedValue>,
    ) {
        let param = params
            .first()
            .and_then(|v| <&str>::try_from(v).ok().map(String::from));
        self.pipe.send(HooksRequest::ActivateAction {
            action: action_name,
            param,
        });
    }
}

pub struct TaskbarDbusBridge {
    wake_rd: RawFd,
    wake_wr: RawFd,
    rx: mpsc::Receiver<HooksRequest>,
    stop: Arc<AtomicBool>,
    pub lockwatch_status: Arc<Mutex<LockWatchStatus>>,
    pub bus_owned: Arc<AtomicBool>,
}

impl TaskbarDbusBridge {
    /// Start the background session D-Bus service (`io.github.nfuaos.Taskbar`) and
    /// lockwatch signal listeners (`org.freedesktop.login1` + `io.github.nfuaos.LockScreen`).
    pub fn start() -> Self {
        let mut fds = [0 as libc::c_int; 2];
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

        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let lockwatch_status = Arc::new(Mutex::new(LockWatchStatus::default()));
        let bus_owned = Arc::new(AtomicBool::new(false));

        let pipe = DispatchPipe { tx, wake_wr };

        // Thread 1: Export io.github.nfuaos.Taskbar (Hooks + org.gtk.Actions) and watch
        // session bus io.github.nfuaos.LockScreen.Locking()
        {
            let pipe_s = pipe.clone();
            let stop_s = Arc::clone(&stop);
            let lw_s = Arc::clone(&lockwatch_status);
            let owned_s = Arc::clone(&bus_owned);
            let _ = thread::Builder::new()
                .name("taskbar-dbus-hooks".into())
                .spawn(move || {
                    run_session_bus_thread(pipe_s, stop_s, lw_s, owned_s);
                });
        }

        // Thread 2: Watch system bus (or NFUA_TASKBAR_LOGIND_BUS) for logind
        // PrepareForSleep(true) and Session.Lock
        {
            let pipe_l = pipe;
            let stop_l = Arc::clone(&stop);
            let lw_l = Arc::clone(&lockwatch_status);
            let _ = thread::Builder::new()
                .name("taskbar-lockwatch".into())
                .spawn(move || {
                    run_logind_watch_thread(pipe_l, stop_l, lw_l);
                });
        }

        Self {
            wake_rd,
            wake_wr,
            rx,
            stop,
            lockwatch_status,
            bus_owned,
        }
    }

    pub fn wake_fd(&self) -> RawFd {
        self.wake_rd
    }

    pub fn drain_requests(&self) -> Vec<HooksRequest> {
        if self.wake_rd >= 0 {
            let mut buf = [0u8; 64];
            loop {
                let n = unsafe {
                    libc::read(
                        self.wake_rd,
                        buf.as_mut_ptr() as *mut libc::c_void,
                        buf.len(),
                    )
                };
                if n <= 0 {
                    break;
                }
            }
        }
        let mut out = Vec::new();
        while let Ok(req) = self.rx.try_recv() {
            out.push(req);
        }
        out
    }

    pub fn record_release(&self, why: &str, closed: &[String]) {
        if let Ok(mut st) = self.lockwatch_status.lock() {
            st.record_release(why.to_string(), closed.to_vec());
        }
    }

    pub fn lockwatch_json(&self) -> JsonValue {
        let mut v = self
            .lockwatch_status
            .lock()
            .map(|st| st.to_json())
            .unwrap_or_else(|_| json!({}));
        if let Some(m) = v.as_object_mut() {
            m.insert("bus_owned".into(), json!(self.bus_owned.load(Ordering::SeqCst)));
        }
        v
    }
}

impl Drop for TaskbarDbusBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if self.wake_rd >= 0 {
            unsafe {
                libc::close(self.wake_rd);
            }
            self.wake_rd = -1;
        }
        if self.wake_wr >= 0 {
            unsafe {
                libc::close(self.wake_wr);
            }
            self.wake_wr = -1;
        }
    }
}

fn run_session_bus_thread(
    pipe: DispatchPipe,
    stop: Arc<AtomicBool>,
    lw: Arc<Mutex<LockWatchStatus>>,
    bus_owned: Arc<AtomicBool>,
) {
    let (app_id, obj_path, _hooks_iface) = taskbar_dbus_names();
    let hooks_obj = TaskbarHooksIface { pipe: pipe.clone() };
    let actions_obj = GtkActionsIface { pipe: pipe.clone() };

    let conn = match ConnBuilder::session()
        .and_then(|b| b.serve_at(obj_path.as_str(), hooks_obj))
        .and_then(|b| b.serve_at(obj_path.as_str(), actions_obj))
        .and_then(|b| b.build())
    {
        Ok(c) => c,
        Err(_) => return,
    };

    if conn.request_name(app_id.as_str()).is_ok() {
        bus_owned.store(true, Ordering::SeqCst);
    }

    // Subscribe to io.github.nfuaos.LockScreen.Locking() on a separate signal connection
    // so MessageIterator doesn't interfere with object server method dispatch.
    if let Ok(sig_conn) = Connection::session() {
        let rule = format!("type='signal',interface='{LOCKSCREEN_IFACE}',member='{LOCKSCREEN_SIGNAL}'");
        if sig_conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "AddMatch",
                &(rule.as_str(),),
            )
            .is_ok()
        {
            if let Ok(mut st) = lw.lock() {
                st.lock_screen_signal = true;
            }
            let iter = MessageIterator::from(&sig_conn);
            for msg_res in iter {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(msg) = msg_res else {
                    break;
                };
                let hdr = msg.header();
                if hdr.interface().map(|i| i.as_str()) == Some(LOCKSCREEN_IFACE)
                    && hdr.member().map(|m| m.as_str()) == Some(LOCKSCREEN_SIGNAL)
                {
                    pipe.send(HooksRequest::ReleaseGrabs {
                        why: "lock screen".into(),
                        reply: None,
                    });
                }
            }
            return;
        }
    }

    // Keep the service connection alive until shutdown
    while !stop.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(250));
    }
    drop(conn);
}

fn connect_logind_bus() -> Result<Connection, String> {
    if let Ok(addr) = env::var("NFUA_TASKBAR_LOGIND_BUS") {
        if !addr.trim().is_empty() {
            return ConnBuilder::address(addr.as_str())
                .and_then(|b| b.build())
                .map_err(|e| format!("{e}"));
        }
    }
    Connection::system().map_err(|e| format!("{e}"))
}

fn resolve_logind_session_path(conn: &Connection) -> Option<String> {
    if let Ok(sid) = env::var("XDG_SESSION_ID") {
        if !sid.trim().is_empty() {
            if let Ok(rep) = conn.call_method(
                Some(LOGIND_DEST),
                LOGIND_MANAGER_PATH,
                Some("org.freedesktop.login1.Manager"),
                "GetSession",
                &(sid.as_str(),),
            ) {
                if let Ok(p) = rep.body().deserialize::<OwnedObjectPath>() {
                    return Some(p.as_str().to_string());
                }
            }
        }
    }
    let pid = std::process::id();
    conn.call_method(
        Some(LOGIND_DEST),
        LOGIND_MANAGER_PATH,
        Some("org.freedesktop.login1.Manager"),
        "GetSessionByPID",
        &(pid,),
    )
    .ok()
    .and_then(|rep| rep.body().deserialize::<OwnedObjectPath>().ok())
    .map(|p| p.as_str().to_string())
}

fn run_logind_watch_thread(
    pipe: DispatchPipe,
    stop: Arc<AtomicBool>,
    lw: Arc<Mutex<LockWatchStatus>>,
) {
    let conn = match connect_logind_bus() {
        Ok(c) => c,
        Err(e) => {
            if let Ok(mut st) = lw.lock() {
                st.error = Some(format!("logind not reachable: {e}"));
            }
            return;
        }
    };

    let session_path = resolve_logind_session_path(&conn);
    if let Ok(mut st) = lw.lock() {
        st.logind_connected = true;
        st.session_path = session_path.clone();
    }

    let sleep_rule = format!(
        "type='signal',sender='{LOGIND_DEST}',interface='{LOGIND_DEST}.Manager',\
         member='PrepareForSleep',path='{LOGIND_MANAGER_PATH}'"
    );
    let _ = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "AddMatch",
        &(sleep_rule.as_str(),),
    );

    let lock_rule = if let Some(ref sp) = session_path {
        format!(
            "type='signal',sender='{LOGIND_DEST}',interface='{LOGIND_DEST}.Session',\
             member='Lock',path='{sp}'"
        )
    } else {
        format!(
            "type='signal',sender='{LOGIND_DEST}',interface='{LOGIND_DEST}.Session',member='Lock'"
        )
    };
    let _ = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "AddMatch",
        &(lock_rule.as_str(),),
    );

    let iter = MessageIterator::from(&conn);
    for msg_res in iter {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(msg) = msg_res else {
            break;
        };
        let hdr = msg.header();
        let iface = hdr.interface().map(|i| i.as_str());
        let member = hdr.member().map(|m| m.as_str());
        let path = hdr.path().map(|p| p.as_str());

        if iface == Some("org.freedesktop.login1.Manager") && member == Some("PrepareForSleep") {
            let going_to_sleep = msg.body().deserialize::<bool>().unwrap_or(false);
            if going_to_sleep {
                pipe.send(HooksRequest::ReleaseGrabs {
                    why: "sleep".into(),
                    reply: None,
                });
            }
        } else if iface == Some("org.freedesktop.login1.Session") && member == Some("Lock") {
            let matches_session = match (&session_path, path) {
                (Some(expected), Some(actual)) => expected == actual,
                (None, _) => true,
                _ => false,
            };
            if matches_session {
                pipe.send(HooksRequest::ReleaseGrabs {
                    why: "logind Lock".into(),
                    reply: None,
                });
            }
        }
    }
}

/// Introspection / contract descriptors exposed for unit tests verifying exact parity
/// with `nfua-tray-rs` (`traycore.rs:882-920`) and `nfua-taskbar/wire.py`.
#[cfg(test)]
pub fn hooks_method_signatures() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        ("Status", "", "s"),
        ("Get", "s", "(bs)"),
        ("Set", "ss", "(bs)"),
        ("SetMany", "s", "(bs)"),
        ("LogoState", "ssu", "(bs)"),
        ("ReleaseGrabs", "s", "as"),
    ]
}
