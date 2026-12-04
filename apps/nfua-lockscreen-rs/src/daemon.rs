//! Resident fail-closed lock screen daemon (`--daemon`) & `--status` metadata builder.
//!
//! 1:1 contract parity with `nfua-lockscreen/lockscreen/main.py`
//! and `nfua-lockscreend-rs`.

use crate::idle_inhibit::IdleInhibitor;
use crate::locker;
use crate::settings::{self, APP, VERSION};
use crate::x11_util::{self, SignalPipe, XGrabProbe, XssIdleProbe};
use nfua_common_rs::cli;
use nfua_common_rs::config;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, InstanceLock, LineServer};
use nfua_common_rs::lockwatch;
use nfua_common_rs::paths;
use serde_json::{json, Map, Value};
use std::env;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::connection::Builder as ConnBuilder;
use zbus::blocking::Connection;
use zbus::interface;
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedObjectPath};

const SLEEP_WHY: &str = "Lock the screen before the PC sleeps";
const SLEEP_WAIT_DEFAULT: f64 = 4.5;
const SLEEP_WAIT_MAX: f64 = 8.0;
const DBUS_NAME: &str = "io.github.nfuaos.LockScreen";
const DBUS_PATH: &str = "/io/github/nfuaos/LockScreen";

pub fn daemon_pid() -> Option<u32> {
    ipc::lock_pid(APP)
}

pub fn locker_pid() -> Option<u32> {
    ipc::lock_pid(&format!("{APP}-locker"))
}

pub fn ui_state_status() -> Value {
    let p = settings::ui_state_path();
    let Ok(txt) = fs::read_to_string(&p) else {
        return Value::Null;
    };
    let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&txt) else {
        return Value::Null;
    };
    obj.remove("rects");
    let alive = obj
        .get("pid")
        .and_then(Value::as_u64)
        .map(|pid| pid > 0 && x11_util::proc_alive(pid as u32))
        .unwrap_or(false);
    if alive {
        Value::Object(obj)
    } else {
        Value::Null
    }
}

/// Extra fields merged into `--status` JSON (1:1 with `lockscreen/main.py:status_extra`).
pub fn status_extra_map() -> Map<String, Value> {
    let st = settings::read_state();
    let lp = locker_pid();
    let installed = fs::read_to_string(settings::install_state_file())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("installed").cloned())
        .unwrap_or(Value::Null);
    let rdir = settings::runtime_dir();
    let core = locker::core_info_json(&rdir.join("auth_nfua"), &rdir.join("saver_nfua"));

    let mut m = Map::new();
    m.insert("version".into(), json!(VERSION));
    m.insert("core".into(), core);
    m.insert("locked".into(), json!(lp.is_some()));
    m.insert("locker_pid".into(), json!(lp));
    m.insert(
        "last_lock".into(),
        st.get("last_lock").cloned().unwrap_or(Value::Null),
    );
    m.insert(
        "last_unlock".into(),
        st.get("last_unlock").cloned().unwrap_or(Value::Null),
    );
    m.insert(
        "last_unlock_by".into(),
        st.get("last_unlock_by").cloned().unwrap_or(Value::Null),
    );
    m.insert(
        "last_error".into(),
        st.get("last_error").cloned().unwrap_or(Value::Null),
    );
    m.insert("ui".into(), ui_state_status());
    m.insert("installed".into(), installed);
    m.insert("packaged".into(), json!(settings::is_packaged_path(None)));
    m.insert("lock_before_sleep".into(), json!(settings::wakeup_password()));
    m.insert(
        "lock_before_sleep_from".into(),
        json!(settings::power_config_path().to_string_lossy()),
    );
    m.insert(
        "config_file".into(),
        json!(settings::config_path().to_string_lossy()),
    );
    m
}

pub fn lock_marker_is_up_in(dir: &Path, lp: Option<u32>) -> bool {
    let uid = paths::effective_uid();
    if let Some(pid) = lp {
        if x11_util::proc_alive(pid) && dir.join(format!("locked-{pid}")).exists() {
            return true;
        }
    }
    if lockwatch::dir_has_live_marker(dir, uid) {
        return true;
    }
    let legacy = dir.join("locked");
    if let Ok(txt) = fs::read_to_string(&legacy) {
        if let Ok(pid) = txt.trim().parse::<u32>() {
            return x11_util::proc_alive(pid);
        }
    }
    false
}

/// Strictly match a logind session signal path against our own resolved session path (fail-closed).
pub fn is_our_session_signal(expected_path: Option<&str>, sig_path: &str) -> bool {
    match expected_path {
        Some(exp) if !exp.is_empty() => exp == sig_path,
        _ => false,
    }
}

enum ProbeSlot {
    Uninit,
    Available(XGrabProbe),
    Unavailable,
}

struct LockCoordinator {
    started: Instant,
    session_path: Mutex<Option<String>>,
    sleep_fd: Mutex<Option<ZOwnedFd>>,
    sleep_wait: Mutex<f64>,
    probe: Mutex<ProbeSlot>,
    sleeping: AtomicBool,
    sleep_missed: AtomicBool,
    idle_inhibited: AtomicBool,
    lock_triggers: AtomicU64,
    unlock_triggers: AtomicU64,
    last_reason: Mutex<String>,
    last_error: Mutex<Option<String>>,
}

impl LockCoordinator {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            session_path: Mutex::new(None),
            sleep_fd: Mutex::new(None),
            sleep_wait: Mutex::new(SLEEP_WAIT_DEFAULT),
            probe: Mutex::new(ProbeSlot::Uninit),
            sleeping: AtomicBool::new(false),
            sleep_missed: AtomicBool::new(false),
            idle_inhibited: AtomicBool::new(false),
            lock_triggers: AtomicU64::new(0),
            unlock_triggers: AtomicU64::new(0),
            last_reason: Mutex::new(String::new()),
            last_error: Mutex::new(None),
        }
    }

    fn record_error(&self, msg: &str) {
        let stamped = format!("{} {msg}", settings::now_text());
        *self
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(stamped.clone());
        let mut patch = Map::new();
        patch.insert("last_error".into(), json!(stamped));
        settings::write_state_patch(patch);
    }

    fn lock_verified(&self) -> bool {
        let lp = locker_pid();
        if !lock_marker_is_up_in(&settings::runtime_dir(), lp) {
            return false;
        }
        let st = settings::read_state();
        if let Some(xpid) = st.get("xsecurelock_pid").and_then(Value::as_u64) {
            if xpid == 0 || !x11_util::proc_alive(xpid as u32) {
                return false;
            }
        }
        let test_mode = settings::lock_env_var("TEST_LOCK").as_deref() == Some("1");
        let want_probe = !test_mode || settings::lock_env_var("PROBE_GRABS").as_deref() == Some("1");
        if want_probe {
            let mut slot = self.probe.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*slot, ProbeSlot::Uninit) {
                *slot = match XGrabProbe::open(None) {
                    Some(p) => ProbeSlot::Available(p),
                    None => ProbeSlot::Unavailable,
                };
            }
            if let ProbeSlot::Available(ref probe) = *slot {
                let (kbd, ptr) = probe.held();
                return kbd && ptr;
            }
        }
        true
    }

    fn ui_ready(&self) -> bool {
        let st = settings::read_state();
        let Some(xpid) = st.get("xsecurelock_pid").and_then(Value::as_u64) else {
            return settings::lock_env_var("TEST_LOCK").as_deref() == Some("1");
        };
        let ui_st = config::read(&settings::ui_state_path());
        let Some(upid) = ui_st.get("pid").and_then(Value::as_u64) else {
            return false;
        };
        let upid32 = upid as u32;
        if !x11_util::proc_alive(upid32) {
            return false;
        }
        let cmd_ok = x11_util::proc_cmdline_bytes(upid32)
            .map(|b| {
                let s = String::from_utf8_lossy(&b);
                s.contains("lockui.py") || s.contains("nfua-lockscreen")
            })
            .unwrap_or(false);
        cmd_ok
            && x11_util::proc_descends(upid32, xpid as u32, 6)
            && settings::ui_socket_path(None).exists()
    }

    fn end_ineffective_lock(&self) -> bool {
        let lp = locker_pid();
        if !lock_marker_is_up_in(&settings::runtime_dir(), lp) || self.lock_verified() {
            return false;
        }
        let st = settings::read_state();
        let Some(xpid) = st.get("xsecurelock_pid").and_then(Value::as_u64) else {
            return false;
        };
        let xpid32 = xpid as u32;
        if xpid32 <= 1 || !x11_util::proc_argv_basename_is(xpid32, "xsecurelock", 2) {
            return false;
        }
        unsafe { libc::kill(xpid32 as libc::pid_t, libc::SIGTERM) == 0 }
    }

    fn trigger_lock(&self, reason: &str, must: bool) -> bool {
        self.lock_triggers.fetch_add(1, Ordering::Relaxed);
        *self
            .last_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = reason.to_string();
        if must {
            locker::ask_until_locked();
        }
        let mut patch = Map::new();
        patch.insert("last_lock".into(), json!(settings::now_text()));
        patch.insert("last_lock_reason".into(), json!(reason));
        settings::write_state_patch(patch);

        let sp = self
            .session_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if paths::in_test() {
            if let Some(cmd_str) = settings::lock_env_var("LOCKER_CMD") {
                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", &cmd_str])
                    .env("NFUA_LOCKSCREEN_LOCK_REASON", reason)
                    .env("NFUA_LOCKSCREEN_MUST_LOCK", if must { "1" } else { "0" })
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Some(ref s) = sp {
                    cmd.env("NFUA_LOCKSCREEN_SESSION_PATH", s);
                }
                return paths::spawn_reaped(&mut cmd).is_ok();
            }
        }

        if settings::in_hidden_test() {
            self.record_error("test mode without NFUA_LOCKSCREEN_LOCKER_CMD");
            return false;
        }

        if locker_pid().is_some() {
            return true;
        }

        let mut cmd = paths::self_command(APP);
        cmd.arg("--run-locker")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(ref s) = sp {
            cmd.env("NFUA_LOCKSCREEN_SESSION_PATH", s);
        }
        paths::spawn_reaped(&mut cmd).is_ok()
    }

    fn trigger_unlock(&self, reason: &str) {
        self.unlock_triggers.fetch_add(1, Ordering::Relaxed);
        if let Some(pid) = locker_pid() {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGUSR2);
            }
        }
        let mut patch = Map::new();
        patch.insert("last_unlock".into(), json!(settings::now_text()));
        patch.insert("last_unlock_by".into(), json!(reason));
        settings::write_state_patch(patch);
    }

    fn take_sleep_inhibitor(&self, bus: &Connection) {
        let mut guard = self.sleep_fd.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return;
        }
        match bus.call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &("sleep", APP, SLEEP_WHY, "delay"),
        ) {
            Ok(reply) => {
                if let Ok(fd) = reply.body().deserialize::<ZOwnedFd>() {
                    *guard = Some(fd);
                }
            }
            Err(e) => {
                drop(guard);
                self.record_error(&format!("sleep delay inhibitor unavailable: {e}"));
            }
        }
    }

    fn release_sleep_inhibitor(&self) {
        let mut g = self.sleep_fd.lock().unwrap_or_else(|e| e.into_inner());
        *g = None;
    }

    fn handle_prepare_sleep(&self, going: bool, bus: &Connection) {
        self.sleeping.store(going, Ordering::SeqCst);
        if !going {
            self.release_sleep_inhibitor();
            if self.sleep_missed.swap(false, Ordering::SeqCst) && settings::wakeup_password() {
                self.end_ineffective_lock();
                self.trigger_lock("after waking (lock was not up before sleep)", true);
            }
            self.take_sleep_inhibitor(bus);
            return;
        }
        self.sleep_missed.store(false, Ordering::SeqCst);
        if !settings::wakeup_password() {
            self.release_sleep_inhibitor();
            return;
        }
        if self.lock_verified() {
            self.release_sleep_inhibitor();
            return;
        }
        self.trigger_lock("before sleep", true);
        let has_fd = self
            .sleep_fd
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if !has_fd {
            self.sleep_missed
                .store(!self.lock_verified(), Ordering::SeqCst);
            return;
        }
        let budget = *self.sleep_wait.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + Duration::from_secs_f64(budget);
        while Instant::now() < deadline {
            if self.lock_verified() && self.ui_ready() {
                self.release_sleep_inhibitor();
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        if self.lock_verified() {
            self.release_sleep_inhibitor();
            return;
        }
        self.sleep_missed.store(true, Ordering::SeqCst);
        let msg = format!(
            "NOT LOCKED before sleep after {budget:.1}s; until-locked remains armed and will retry on wake"
        );
        self.record_error(&msg);
        x11_util::notify_desktop(
            "The PC went to sleep NOT locked: another program held the keyboard or mouse. It locks as soon as it can.",
        );
        self.release_sleep_inhibitor();
    }

    fn status_map(&self) -> Map<String, Value> {
        let mut m = status_extra_map();
        m.insert(
            "locked".into(),
            json!(self.lock_verified() || locker_pid().is_some()),
        );
        m.insert(
            "sleep_inhibitor_held".into(),
            json!(self
                .sleep_fd
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some()),
        );
        m.insert(
            "sleep_missed".into(),
            json!(self.sleep_missed.load(Ordering::SeqCst)),
        );
        m.insert(
            "idle_inhibited".into(),
            json!(self.idle_inhibited.load(Ordering::Relaxed)),
        );
        m.insert(
            "session_path".into(),
            json!(self
                .session_path
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()),
        );
        m.insert(
            "lock_triggers".into(),
            json!(self.lock_triggers.load(Ordering::Relaxed)),
        );
        m.insert(
            "unlock_triggers".into(),
            json!(self.unlock_triggers.load(Ordering::Relaxed)),
        );
        m.insert(
            "last_lock_reason".into(),
            json!(self
                .last_reason
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()),
        );
        if let Some(ref e) = *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) {
            m.insert("last_error".into(), json!(e));
        }
        m.insert("uptime_s".into(), json!(self.started.elapsed().as_secs()));
        m
    }
}

struct LockScreenIface {
    coord: Arc<LockCoordinator>,
}

#[interface(name = "io.github.nfuaos.LockScreen")]
impl LockScreenIface {
    fn lock(&self) -> bool {
        self.coord.trigger_lock("dbus Lock", false)
    }

    fn get_locked(&self) -> bool {
        self.coord.lock_verified()
    }
}

fn connect_logind_bus() -> Option<Connection> {
    if settings::lock_env_var("NO_LOGIND").is_some() {
        return None;
    }
    if let Some(addr) = settings::lock_env_var("LOGIND_BUS") {
        return ConnBuilder::address(addr.as_str())
            .and_then(|b| b.build())
            .ok();
    }
    if settings::in_hidden_test() {
        return None;
    }
    Connection::system().ok()
}

fn spawn_logind_listener(coord: Arc<LockCoordinator>) -> Option<Connection> {
    let Some(bus) = connect_logind_bus() else {
        coord.record_error("logind bus not reachable");
        return None;
    };

    let mut session_path: Option<OwnedObjectPath> = env::var("XDG_SESSION_ID")
        .ok()
        .filter(|s| !s.is_empty())
        .and_then(|sid| {
            bus.call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "GetSession",
                &(sid,),
            )
            .ok()
            .and_then(|m| m.body().deserialize::<OwnedObjectPath>().ok())
        });
    if session_path.is_none() {
        session_path = bus
            .call_method(
                Some("org.freedesktop.login1"),
                "/org/freedesktop/login1",
                Some("org.freedesktop.login1.Manager"),
                "GetSessionByPID",
                &(std::process::id(),),
            )
            .ok()
            .and_then(|m| m.body().deserialize::<OwnedObjectPath>().ok());
    }
    if let Some(ref sp) = session_path {
        *coord
            .session_path
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(sp.to_string());
    }

    if let Ok(rep) = bus.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &("org.freedesktop.login1.Manager", "InhibitDelayMaxUSec"),
    ) {
        if let Ok(val) = rep.body().deserialize::<zbus::zvariant::OwnedValue>() {
            if let Ok(usec) = u64::try_from(&val) {
                let budget = ((usec as f64 / 1e6) - 0.5).clamp(0.5, SLEEP_WAIT_MAX);
                *coord.sleep_wait.lock().unwrap_or_else(|e| e.into_inner()) = budget;
            }
        }
    }

    coord.take_sleep_inhibitor(&bus);

    let b_ret = bus.clone();
    thread::spawn(move || {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .build();
        let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, &bus, None) else {
            return;
        };
        for item in iter {
            let Ok(msg) = item else { break };
            let hdr = msg.header();
            let member = hdr.member().map(|m| m.as_str()).unwrap_or("");
            let iface = hdr.interface().map(|i| i.as_str()).unwrap_or("");
            let path = hdr.path().map(|p| p.as_str()).unwrap_or("");
            match (iface, member) {
                ("org.freedesktop.DBus", "NameOwnerChanged") => {
                    if let Ok((name, _old, new_owner)) =
                        msg.body().deserialize::<(String, String, String)>()
                    {
                        if name == "org.freedesktop.login1" && !new_owner.is_empty() {
                            coord.release_sleep_inhibitor();
                            if !coord.sleeping.load(Ordering::SeqCst) {
                                coord.take_sleep_inhibitor(&bus);
                            }
                        }
                    }
                }
                ("org.freedesktop.login1.Session", "Lock") => {
                    let expected = coord
                        .session_path
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if is_our_session_signal(expected.as_deref(), path) {
                        coord.trigger_lock("logind Lock", false);
                    }
                }
                ("org.freedesktop.login1.Session", "Unlock") => {
                    let expected = coord
                        .session_path
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if is_our_session_signal(expected.as_deref(), path) {
                        coord.trigger_unlock("logind Unlock");
                    }
                }
                ("org.freedesktop.login1.Manager", "PrepareForSleep") => {
                    if let Ok(going) = msg.body().deserialize::<bool>() {
                        coord.handle_prepare_sleep(going, &bus);
                    }
                }
                _ => {}
            }
        }
    });
    Some(b_ret)
}

/// Upper bound for one daemon sleep while an idle lock is armed (safety net for missed
/// changes that do not touch a watched file).
const IDLE_SLEEP_CAP_MS: u64 = 300_000;
/// How long before the idle deadline the daemon switches back to fine polling, so the
/// fullscreen / gamepad inhibitor is sampled inside its own 60 s activity window.
const IDLE_FINE_WINDOW_MS: u64 = 60_000;

/// Daemon poll timeout in ms (`-1` = sleep until an fd event).
///
/// With an idle lock armed and the X idle time known, sleep until shortly before the
/// deadline (`threshold - idle - 60 s`, at least `base_ms`, at most 5 min) instead of
/// waking every `base_ms`. A config change still wakes the loop through inotify. Without
/// an explicit `idle_minutes` the Power Options plan can change over D-Bus without a file
/// change, so the sleep is capped at 60 s there (the old cadence).
pub fn daemon_poll_timeout_ms(
    idle_mins: i64,
    pinned_idle: bool,
    x_idle_ms: Option<u64>,
    idle_unit_ms: u64,
    base_ms: libc::c_int,
    need_sleep_retry: bool,
) -> libc::c_int {
    let base = u64::try_from(base_ms.max(1)).unwrap_or(1);
    let mut t: Option<u64> = None;
    if let Some(idle) = x_idle_ms {
        if idle_mins > 0 {
            let threshold = u64::try_from(idle_mins)
                .unwrap_or(0)
                .saturating_mul(idle_unit_ms);
            let wait = threshold
                .saturating_sub(idle)
                .saturating_sub(IDLE_FINE_WINDOW_MS);
            let cap = if pinned_idle { IDLE_SLEEP_CAP_MS } else { 60_000 };
            t = Some(wait.clamp(base, cap.max(base)));
        } else if !pinned_idle {
            t = Some(60_000);
        }
    }
    if need_sleep_retry {
        t = Some(t.map_or(base, |v| v.min(base)));
    }
    match t {
        Some(v) => libc::c_int::try_from(v).unwrap_or(libc::c_int::MAX),
        None => -1,
    }
}

pub fn run_daemon() -> i32 {
    if settings::is_live_session() {
        eprintln!("{APP}: the live session is never locked (--daemon does nothing here)");
        return 0;
    }
    let _lock = match InstanceLock::acquire_app(APP) {
        Ok(Some(l)) => l,
        Ok(None) => {
            eprintln!("{APP}: the daemon already runs (pid {:?})", daemon_pid());
            return 1;
        }
        Err(e) => {
            eprintln!("{APP}: lock error: {e}");
            return 1;
        }
    };

    let sig_pipe = match SignalPipe::install(true, false) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{APP}: signal pipe failed: {e}");
            return 1;
        }
    };

    let coord = Arc::new(LockCoordinator::new());

    if settings::has_was_locked() {
        coord.trigger_lock("was-locked on startup", true);
    }

    let _session_dbus = ConnBuilder::session()
        .and_then(|b| b.name(DBUS_NAME))
        .map(|b| b.allow_name_replacements(false).replace_existing_names(false))
        .and_then(|b| {
            b.serve_at(
                DBUS_PATH,
                LockScreenIface {
                    coord: Arc::clone(&coord),
                },
            )
        })
        .and_then(|b| b.build())
        .ok();

    let logind_bus = spawn_logind_listener(Arc::clone(&coord));

    let sock_path = settings::daemon_socket_path();
    let mut server = match LineServer::bind(&sock_path) {
        Ok(Some(s)) => s,
        Ok(None) => {
            eprintln!("{APP}: socket already served at {}", sock_path.display());
            return 0;
        }
        Err(e) => {
            eprintln!("{APP}: failed to bind socket {}: {e}", sock_path.display());
            return 1;
        }
    };

    let table = settings::key_table();
    let cfg_path = settings::config_path();
    let power_cfg_path = settings::power_config_path();
    let mut cfg_watcher = FileWatcher::new(&[cfg_path.clone(), power_cfg_path.clone()]).ok();
    let xss = XssIdleProbe::open();
    let mut idle_inhibitor = IdleInhibitor::new();
    let test_idle_secs = settings::lock_env_var("TEST_LOCK").as_deref() == Some("1")
        && settings::lock_env_var("IDLE_SECONDS").is_some();
    let idle_unit_ms: u64 = if test_idle_secs { 1_000 } else { 60_000 };
    let poll_timeout_ms: libc::c_int = if test_idle_secs { 1_000 } else { 15_000 };

    // Computed once per wakeup (it may ask logind / power over D-Bus) and reused for
    // the next poll timeout.
    let mut pinned_idle = settings::idle_minutes_is_explicit(&cfg_path);
    let mut idle_mins = settings::effective_idle_minutes_on_bus(&cfg_path, logind_bus.as_ref());

    let mut quit = false;
    while !quit && !sig_pipe.terminated() {
        let mut pfds = vec![
            libc::pollfd {
                fd: sig_pipe.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: server.listener_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        for cfd in server.client_fds() {
            pfds.push(libc::pollfd {
                fd: cfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let watcher_idx = cfg_watcher.as_ref().map(|w| {
            let idx = pfds.len();
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            idx
        });

        let need_sleep_retry = logind_bus.is_some()
            && !coord.sleeping.load(Ordering::SeqCst)
            && coord
                .sleep_fd
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none();
        let timeout = daemon_poll_timeout_ms(
            idle_mins,
            pinned_idle,
            xss.as_ref().map(XssIdleProbe::idle_ms),
            idle_unit_ms,
            poll_timeout_ms,
            need_sleep_retry,
        );

        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout) };
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        if pfds[0].revents & libc::POLLIN != 0 {
            sig_pipe.drain();
            if sig_pipe.take_usr1() {
                coord.trigger_lock("--lock (SIGUSR1)", false);
            }
            if sig_pipe.terminated() {
                break;
            }
        }

        if let Some(idx) = watcher_idx {
            if pfds[idx].revents & libc::POLLIN != 0 {
                if let Some(ref mut w) = cfg_watcher {
                    let _ = w.drain_changes();
                }
            }
        }

        server.poll_once(|line, _pid| {
            if line == "PING" {
                return None;
            }
            if line == "QUIT" {
                quit = true;
                return Some("OK".into());
            }
            if line == "LOCK" {
                let ok = coord.trigger_lock("socket LOCK", false);
                return Some(if ok { "OK".into() } else { "ERR lock failed".into() });
            }
            if let Some(reply) = cli::serve_hook(
                line,
                &table,
                || settings::load_effective_map_on_bus(&cfg_path, logind_bus.as_ref()),
                |k, v| {
                    let mut delta = Map::new();
                    delta.insert(k.to_string(), v);
                    config::merge_write(&cfg_path, &delta, &[], true)
                        .map(|_| ())
                        .map_err(|e| format!("write failed: {e}"))
                },
                || coord.status_map(),
            ) {
                return Some(reply);
            }
            Some("ERR unknown command".into())
        });

        if let Some(ref b) = logind_bus {
            if !coord.sleeping.load(Ordering::SeqCst)
                && coord
                    .sleep_fd
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_none()
            {
                coord.take_sleep_inhibitor(b);
            }
        }

        pinned_idle = settings::idle_minutes_is_explicit(&cfg_path);
        idle_mins = settings::effective_idle_minutes_on_bus(&cfg_path, logind_bus.as_ref());
        if let Some(ref probe) = xss {
            let fresh_pinned = pinned_idle;
            let fresh_idle_mins = idle_mins;
            if fresh_idle_mins > 0 && !coord.lock_verified() {
                let inhibit = idle_inhibitor.check(Instant::now());
                coord.idle_inhibited.store(inhibit.any(), Ordering::Relaxed);
                if !inhibit.any() && probe.idle_ms() >= (fresh_idle_mins as u64) * idle_unit_ms {
                    let xset_suppressed =
                        !fresh_pinned && settings::xset_suppresses_idle_lock(&power_cfg_path);
                    if !xset_suppressed {
                        coord.trigger_lock(&format!("idle {fresh_idle_mins} min"), true);
                    }
                }
            } else {
                coord.idle_inhibited.store(false, Ordering::Relaxed);
            }
        }
    }

    coord.release_sleep_inhibitor();
    drop(server);
    0
}
