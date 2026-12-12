//! Resident power-button & logind inhibitor daemon (`nfua-power-rs --daemon`).
//!
//! 1:1 parity with `nfua-power/daemon.py`:
//! - Takes logind `block` inhibitor for
//!   `handle-power-key:handle-suspend-key:handle-hibernate-key:handle-lid-switch` FIRST and keeps
//!   the `OwnedFd` open for the entire process lifetime.
//! - Holds logind `idle` block inhibitor (presentation mode) when effective `sleep_after == 0`
//!   or on a live USB session.
//! - Event-driven `poll()` loop over signal pipe, X11 connection (XInput 2.2 raw power/sleep
//!   keys, XSync `IDLETIME` alarms, laptop brightness keys), inotify on `config.json`, Unix
//!   control socket, and D-Bus signal wakeup pipe (UPower & PowerProfiles) -> zero idle wakeups!
//! - Survives its dependencies going away: a lost or never-reached system bus is reconnected with
//!   bounded backoff (subscriptions reinstalled, every inhibitor re-taken and verified), a
//!   failed UPower read never narrows the lid inhibitor, and a lost X display is reconnected
//!   (the power keys go back to logind while no display can deliver them).

use crate::cooling;
use crate::gpu_tune;
use crate::idle_inhibit::{self, FullscreenAtoms, GamepadTracker};
use crate::power::{self, UpowerState, APP, IDLE_WHY, TIMEOUT_KEYS, WHO, WHY};
use crate::xinput::{PowerX11, PowerXEvent};
use nfua_common_rs::cli;
use nfua_common_rs::config;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{InstanceLock, LineServer};
use nfua_common_rs::lockwatch::{self, LockCheckOptions, LockState};
use nfua_common_rs::paths;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io;
use std::os::unix::io::RawFd;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::Connection;
use zbus::zvariant::OwnedFd as ZOwnedFd;

const SLEEP_WHY: &str = "Lock the screen before the PC sleeps";
const LOGIND_DEST: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const LOGIND_IFACE: &str = "org.freedesktop.login1.Manager";
const LOCK_WAIT_DEFAULT_MS: u64 = 1000;
const LOCK_WAIT_TEST_MS: u64 = 300;
const LOCK_POLL_STEP: Duration = Duration::from_millis(25);
const LID_RETRY_INTERVAL: Duration = Duration::from_secs(12);
const LID_RETRY_MAX: u32 = 5;
const CRITICAL_BATTERY_FALLBACK_PCT: f64 = 2.0;
const HIBERNATE_LID_FAILED_UK: &str = "Не вдалося перевести ПК у режим гібернації під час закриття кришки ({0}). Дисплей вимкнено; спробуємо ще раз.";
const BUS_RETRY_MIN: Duration = Duration::from_millis(500);
const BUS_RETRY_MAX: Duration = Duration::from_secs(30);
const X_RETRY_MIN: Duration = Duration::from_millis(250);
const X_RETRY_MAX: Duration = Duration::from_secs(30);
/// Without an X display no power key can reach the daemon: after this long the block inhibitor
/// is handed back to logind (its own `HandlePowerKey` policy) until a display returns.
const X_KEYS_GRACE: Duration = Duration::from_secs(10);
/// After controller input the joystick fds leave the poll set for this long (one wakeup per
/// window while a game is played, none while the controller rests).
const GAMEPAD_QUIET: Duration = Duration::from_secs(30);

static TERM_FLAG: AtomicBool = AtomicBool::new(false);
static SIG_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_term_signal(_sig: libc::c_int) {
    TERM_FLAG.store(true, Ordering::SeqCst);
    let fd = SIG_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let b = 1u8;
        // SAFETY: Async-signal-safe 1-byte write to non-blocking self-pipe.
        unsafe {
            let _ = libc::write(fd, (&b as *const u8).cast(), 1);
        }
    }
}

pub(crate) struct WakePipe {
    pub(crate) read_fd: RawFd,
    write_fd: RawFd,
}

impl WakePipe {
    pub(crate) fn new() -> io::Result<Self> {
        let mut fds = [0i32; 2];
        // SAFETY: Standard POSIX `pipe2` with CLOEXEC | NONBLOCK.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    pub(crate) fn drain(&self) {
        let mut buf = [0u8; 64];
        // SAFETY: Non-blocking drain loop.
        unsafe {
            while libc::read(self.read_fd, buf.as_mut_ptr().cast(), buf.len()) > 0 {}
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        // SAFETY: Valid owned pipe fds.
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}

/// SIGTERM / SIGINT / SIGHUP routed into a self-pipe, so a `poll(2)` loop wakes and exits
/// cleanly (window geometry saved, sockets removed) instead of dying mid-write.
pub(crate) struct TermSignals {
    pipe: WakePipe,
}

impl TermSignals {
    pub(crate) fn install() -> io::Result<Self> {
        let pipe = WakePipe::new()?;
        TERM_FLAG.store(false, Ordering::SeqCst);
        SIG_WRITE_FD.store(pipe.write_fd, Ordering::SeqCst);
        // SAFETY: Standard async-signal-safe sigaction(SA_RESTART) registration.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_term_signal as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = libc::SA_RESTART;
            libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
            libc::sigaction(libc::SIGHUP, &sa, std::ptr::null_mut());
        }
        Ok(Self { pipe })
    }

    pub(crate) fn read_fd(&self) -> RawFd {
        self.pipe.read_fd
    }

    pub(crate) fn drain(&self) {
        self.pipe.drain();
    }

    pub(crate) fn requested() -> bool {
        TERM_FLAG.load(Ordering::Relaxed)
    }
}

impl Drop for TermSignals {
    fn drop(&mut self) {
        // The pipe closes right after this: a late signal must not write into a reused fd.
        SIG_WRITE_FD.store(-1, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SaverState {
    active: bool,
    previous_plan: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SavedRate {
    mode: String,
    rate: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct AutoProfileState {
    active: bool,
    previous_hz: HashMap<String, SavedRate>,
    previous_plan: Option<String>,
    applied_plan: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PressEntry {
    time: String,
    key: String,
    device: String,
    action: String,
    ok: bool,
    detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LidEntry {
    time: String,
    lid: String,
    source: String,
    action: String,
    ok: bool,
    detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ErrorEntry {
    time: String,
    text: String,
}

enum DbusSignalMsg {
    UpowerChanged,
    PlanChanged,
    LogindRestarted,
    Resumed,
    /// A listener thread of bus generation `n` stopped (bus gone or subscription failed).
    ListenerDied(u64),
}

/// Bounded exponential backoff for reconnect attempts: `min`, doubling, capped at `max`.
#[derive(Debug, Clone)]
struct Backoff {
    next_at: Option<Instant>,
    delay: Duration,
    min: Duration,
    max: Duration,
}

impl Backoff {
    fn new(min: Duration, max: Duration) -> Self {
        Self {
            next_at: None,
            delay: min,
            min,
            max,
        }
    }

    /// Try again right away (first attempt after a fresh failure signal).
    fn arm_now(&mut self, now: Instant) {
        if self.next_at.is_none_or(|t| t > now) {
            self.next_at = Some(now);
        }
    }

    fn failed(&mut self, now: Instant) {
        self.next_at = Some(now + self.delay);
        self.delay = (self.delay * 2).min(self.max);
    }

    fn succeeded(&mut self) {
        self.next_at = None;
        self.delay = self.min;
    }

    fn due(&self, now: Instant) -> bool {
        self.next_at.is_some_and(|t| now >= t)
    }

    fn remaining_ms(&self, now: Instant) -> Option<i32> {
        self.next_at
            .map(|t| t.saturating_duration_since(now).as_millis().min(i32::MAX as u128) as i32)
    }
}

/// Merge a fresh UPower read into the last known state. A failed read (`reachable == false`,
/// e.g. UPower restarting or a timed-out call) keeps every last known fact, so a transient error
/// can neither narrow the lid inhibitor nor fake an AC / lid / battery change.
fn merge_upower(prev: &UpowerState, fresh: UpowerState) -> UpowerState {
    if fresh.reachable {
        fresh
    } else {
        UpowerState {
            reachable: false,
            ..prev.clone()
        }
    }
}

/// Sticky lid capability: learnt from any successful UPower read, otherwise kept as it was.
fn next_lid_capable(prev: bool, up: &UpowerState) -> bool {
    if up.reachable {
        up.lid_present
    } else {
        prev
    }
}

/// Kernel ACPI lid hint for the very first inhibitor when UPower is not up yet at start.
fn acpi_lid_hint(proc_root: &std::path::Path) -> bool {
    fs::read_dir(proc_root.join("acpi/button/lid"))
        .map(|rd| rd.flatten().any(|e| e.path().join("state").is_file()))
        .unwrap_or(false)
}

/// Seconds of idle at which the pre-blank check runs for a server DPMS timeout of `dpms_secs`:
/// 10 s early, or halfway for short timeouts.
fn precheck_seconds(dpms_secs: f64) -> f64 {
    if dpms_secs <= 0.0 {
        0.0
    } else if dpms_secs > 20.0 {
        dpms_secs - 10.0
    } else {
        (dpms_secs / 2.0).max(1.0)
    }
}

fn wake_main(fd: RawFd) {
    let b = 1u8;
    // SAFETY: Writing one byte to the non-blocking wake pipe owned by the main loop.
    unsafe {
        let _ = libc::write(fd, (&b as *const u8).cast(), 1);
    }
}

/// Ordered fallback chain when battery reaches critical-action threshold:
/// hibernate if supported, else suspend if supported, else shut down cleanly.
fn critical_battery_fallback_order(can_hibernate: bool, can_suspend: bool) -> Vec<&'static str> {
    let mut order = Vec::with_capacity(3);
    if can_hibernate {
        order.push("hibernate");
    }
    if can_suspend {
        order.push("sleep");
    }
    order.push("shutdown");
    order
}

/// True if a `NUL`-separated environment block belongs to an automation session (agent-session
/// env prefixes or neutral markers, see `agent_gate`). `NFUA_ALLOW_AUTOMATION_WRITE=1`
/// only overrides this inside test runs (`allow_override == true`).
pub fn environ_is_automation_with(environ: &[u8], allow_override: bool) -> bool {
    let mut marked = false;
    for entry in environ.split(|&b| b == 0) {
        let Some(eq) = entry.iter().position(|&b| b == b'=') else {
            continue;
        };
        let (k, v) = (&entry[..eq], &entry[eq + 1..]);
        if allow_override && k == b"NFUA_ALLOW_AUTOMATION_WRITE" && v == b"1" {
            return false;
        }
        if v.is_empty() {
            continue;
        }
        if nfua_common_rs::agent_gate::is_agent_env_pair(k, v) {
            marked = true;
        }
    }
    marked
}

/// IPC peer gate: the peer itself or one of its ancestors (shared ancestry-aware walk) runs
/// for an automation session. Fails closed on pid 0 or an unreadable peer. Hidden test runs may
/// opt out with `NFUA_ALLOW_AUTOMATION_WRITE=1` in the peer's own environment.
pub fn peer_is_automation(pid: u32) -> bool {
    if pid == 0 {
        return true;
    }
    let allow_override = cfg!(test) || power::in_test();
    match fs::read(format!("/proc/{pid}/environ")) {
        Ok(raw) => {
            if environ_is_automation_with(&raw, allow_override) {
                return true;
            }
            if allow_override && environ_has_override(&raw) {
                return false;
            }
            nfua_common_rs::ipc::peer_is_automation(pid)
        }
        Err(_) => true,
    }
}

fn environ_has_override(environ: &[u8]) -> bool {
    environ
        .split(|&b| b == 0)
        .any(|e| e == b"NFUA_ALLOW_AUTOMATION_WRITE=1")
}

/// Every verb except the read-only ones (`PING`, `STATUS`, `GET`) changes state or acts on the
/// PC (`PLAN_CHANGED` re-applies X blanking and inhibitors, `PRESS` runs a button action), so
/// an automation peer may only read.
pub fn is_mutating_ipc_cmd(line: &str) -> bool {
    let cmd = line.split_whitespace().next().unwrap_or("");
    !matches!(cmd, "PING" | "STATUS" | "GET")
}

fn is_trusted_logind_signal(expected_owner: Option<&str>, sender: Option<&str>) -> bool {
    expected_owner
        .filter(|s| !s.is_empty())
        .is_some_and(|owner| sender == Some(owner))
}

fn query_name_owner(bus: &Connection, name: &str) -> Option<String> {
    bus.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetNameOwner",
        &(name,),
    )
    .ok()
    .and_then(|r| r.body().deserialize::<String>().ok())
    .filter(|s| !s.is_empty())
}

fn lock_marker_active() -> bool {
    let opts = LockCheckOptions {
        fail_closed: false,
        query_logind: false,
        ..Default::default()
    };
    lockwatch::session_lock_state(&opts) == LockState::Locked
}

fn trigger_lock_before_sleep() -> bool {
    let mut triggered = false;
    if let Some(exe) = power::which("nfua-lockscreen") {
        let mut cmd = Command::new(exe);
        cmd.arg("--lock")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if paths::spawn_reaped(&mut cmd).is_ok() {
            triggered = true;
        }
    } else if !power::in_test() {
        let mut cmd = paths::applet_command("nfua-lockscreen");
        cmd.arg("--lock")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if paths::spawn_reaped(&mut cmd).is_ok() {
            triggered = true;
        }
    }
    if !triggered {
        let allow_session_bus = !power::in_test()
            || env::var("DBUS_SESSION_BUS_ADDRESS")
                .ok()
                .is_some_and(|a| power::is_private_session_bus_address(&a));
        if allow_session_bus {
            if let Ok(sbus) = Connection::session() {
                if let Ok(rep) = sbus.call_method(
                    Some("io.github.nfuaos.LockScreen"),
                    "/io/github/nfuaos/LockScreen",
                    Some("io.github.nfuaos.LockScreen"),
                    "Lock",
                    &(),
                ) {
                    if rep.body().deserialize::<bool>().unwrap_or(false) {
                        triggered = true;
                    }
                }
            }
        }
    }
    triggered
}

fn sleep_lock_wait_duration() -> Duration {
    let ms = power::power_env("LOCK_WAIT_MS")
        .and_then(|s| s.parse::<u64>().ok())
        .map(|v| v.clamp(25, 4000))
        .unwrap_or_else(|| {
            if power::in_test() {
                LOCK_WAIT_TEST_MS
            } else {
                LOCK_WAIT_DEFAULT_MS
            }
        });
    Duration::from_millis(ms)
}

fn wakeup_password_enabled() -> bool {
    power::settings(None, None)
        .get("wakeup_password")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

struct SleepCoordinator {
    sleep_fd: Mutex<Option<ZOwnedFd>>,
}

impl SleepCoordinator {
    fn new() -> Self {
        Self {
            sleep_fd: Mutex::new(None),
        }
    }

    fn take_sleep_inhibitor(&self, bus: &Connection) -> Result<(), String> {
        let mut guard = self.sleep_fd.lock().unwrap_or_else(|e| {
            eprintln!("nfua-powerd: warning: SleepCoordinator mutex poisoned in take_sleep_inhibitor; recovering");
            e.into_inner()
        });
        if guard.is_some() {
            return Ok(());
        }
        match power::logind_inhibit(bus, "sleep", SLEEP_WHY, "delay") {
            Ok(fd) => {
                *guard = Some(fd);
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    fn release_sleep_inhibitor(&self) {
        let mut guard = self.sleep_fd.lock().unwrap_or_else(|e| {
            eprintln!("nfua-powerd: warning: SleepCoordinator mutex poisoned in release_sleep_inhibitor; recovering");
            e.into_inner()
        });
        *guard = None;
    }

    /// Take a fresh sleep-delay lock, then drop the old one (no window without a lock). Used
    /// after logind restarts or the bus reconnects, when the old fd may be stale.
    fn replace_sleep_inhibitor(&self, bus: &Connection) -> Result<(), String> {
        let fd = power::logind_inhibit(bus, "sleep", SLEEP_WHY, "delay")?;
        let mut guard = self.sleep_fd.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(fd);
        Ok(())
    }

    fn has_inhibitor(&self) -> bool {
        self.sleep_fd
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }

    fn handle_prepare_sleep(&self, going: bool, bus: &Connection) {
        if !going {
            self.release_sleep_inhibitor();
            let _ = self.take_sleep_inhibitor(bus);
            return;
        }
        if wakeup_password_enabled() && !lock_marker_active() && trigger_lock_before_sleep() {
            let deadline = Instant::now() + sleep_lock_wait_duration();
            while Instant::now() < deadline {
                if lock_marker_active() {
                    break;
                }
                thread::sleep(LOCK_POLL_STEP);
            }
        }
        self.release_sleep_inhibitor();
    }
}

fn now_hms() -> String {
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: Standard POSIX `gettimeofday` + `localtime_r`.
    unsafe {
        libc::gettimeofday(&mut tv, std::ptr::null_mut());
        libc::localtime_r(&tv.tv_sec, &mut tm);
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

fn launch_detached(argv: &[String]) -> (bool, String) {
    if argv.is_empty() {
        return (false, "empty command".into());
    }
    let Some(exe) = power::which(&argv[0]) else {
        return (false, format!("{} not found", argv[0]));
    };
    let mut cmd = Command::new(&exe);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match paths::spawn_reaped(&mut cmd) {
        Ok(_) => (true, argv.join(" ")),
        Err(e) => (false, e.to_string()),
    }
}

fn run_quiet(argv: &[&str]) -> (bool, String) {
    if argv.is_empty() {
        return (false, "empty command".into());
    }
    let Some(exe) = power::which(argv[0]) else {
        return (false, format!("{} not found", argv[0]));
    };
    match Command::new(&exe)
        .args(&argv[1..])
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let detail = if !err.is_empty() {
                err.chars().take(200).collect()
            } else {
                argv.join(" ")
            };
            (out.status.success(), detail)
        }
        Err(e) => (false, e.to_string()),
    }
}

fn notify(icon: &str, text: &str, urgent: bool) -> bool {
    let _ = nfua_common_rs::i18n::reload_active_locale();
    let title = crate::ui::tr_power("Power Options");
    let mut args = vec!["notify-send".to_string()];
    if urgent {
        args.push("-u".into());
        args.push("critical".into());
    }
    args.push("-i".into());
    args.push(icon.into());
    args.push(title.into_owned());
    args.push(text.into());
    launch_detached(&args).0
}

fn saver_path() -> std::path::PathBuf {
    power::cache_dir().join("saver.json")
}

fn auto_profile_path() -> std::path::PathBuf {
    power::cache_dir().join("auto-profile.json")
}

fn load_json<T: Default + for<'de> Deserialize<'de>>(path: &std::path::Path) -> T {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_json<T: Serialize>(path: &std::path::Path, val: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string(val).map_err(|e| e.to_string())?;
    fs::write(&tmp, body).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

struct Handler {
    started: Instant,
    live: bool,
    bus: Option<Connection>,
    keys_fd: Option<ZOwnedFd>,
    keys_include_lid: bool,
    /// Sticky "this PC has a lid": never narrowed by a failed UPower read.
    lid_capable: bool,
    /// Power keys handed back to logind because no X display can deliver them.
    keys_parked: bool,
    /// Generation of the live bus connection and its listener threads.
    bus_gen: u64,
    /// Reconnect / re-verify schedule for the system bus and its inhibitors.
    bus_retry: Backoff,
    /// A listener of the current bus generation stopped: rebuild the connection.
    bus_suspect: bool,
    x_retry: Backoff,
    x_missing_since: Option<Instant>,
    /// Pre-blank check alarm (server DPMS mode): fires shortly before the server would blank.
    alarms_precheck: u32,
    armed_precheck: Option<f64>,
    /// One-shot "user is back" alarm armed after a forced display-off.
    alarm_wake: u32,
    root_props_selected: bool,
    gamepad_quiet_until: Option<Instant>,
    sleep_coord: Arc<SleepCoordinator>,
    idle_fd: Option<ZOwnedFd>,
    x: Option<PowerX11>,
    up: UpowerState,
    active_plan: String,
    presses: Vec<PressEntry>,
    last_press: HashMap<String, Instant>,
    alarms_display: u32,
    alarms_sleep: u32,
    limit_display: f64,
    limit_sleep: f64,
    armed_display: Option<f64>,
    armed_sleep: Option<f64>,
    idle_fired_display: u64,
    idle_fired_sleep: u64,
    xset_applied: Option<Vec<Value>>,
    errors: Vec<ErrorEntry>,
    lid_events: Vec<LidEntry>,
    lid_display_off: bool,
    lid_retry_action: Option<String>,
    lid_retry_at: Option<Instant>,
    lid_retry_count: u32,
    critical_action_taken: bool,
    saver: SaverState,
    auto_profile: AutoProfileState,
    warned: Vec<String>,
    bright_grab: HashMap<String, String>,
    bright_presses: u64,
    last_cooling_key: Option<(String, String, String)>,
    /// (plan, on battery) the GPU was last tuned for: re-tuned on a plan or AC <-> battery change.
    last_gpu_key: Option<(String, bool)>,
    fs_atoms: Option<FullscreenAtoms>,
    gamepad: GamepadTracker,
    idle_inhibited: bool,
    dpms_active: bool,
    dpms_secs: i64,
    base_presentation: bool,
    exit_code: i32,
}

impl Handler {
    /// Cheap construction: no bus, no UPower call and no `powerprofilesctl` run, so the power
    /// key inhibitor can be taken before anything slow happens.
    fn new(sleep_coord: Arc<SleepCoordinator>) -> Self {
        let saver = load_json(&saver_path());
        let auto_profile = load_json(&auto_profile_path());
        let lid_hint = !power::in_test() && acpi_lid_hint(std::path::Path::new("/proc"));
        Self {
            started: Instant::now(),
            live: power::is_live_session(),
            bus: None,
            keys_fd: None,
            keys_include_lid: false,
            lid_capable: lid_hint,
            keys_parked: false,
            bus_gen: 0,
            bus_retry: Backoff::new(BUS_RETRY_MIN, BUS_RETRY_MAX),
            bus_suspect: false,
            x_retry: Backoff::new(X_RETRY_MIN, X_RETRY_MAX),
            x_missing_since: None,
            alarms_precheck: 0,
            armed_precheck: None,
            alarm_wake: 0,
            root_props_selected: false,
            gamepad_quiet_until: None,
            sleep_coord,
            idle_fd: None,
            x: None,
            up: UpowerState::default(),
            active_plan: String::new(),
            presses: Vec::new(),
            last_press: HashMap::new(),
            alarms_display: 0,
            alarms_sleep: 0,
            limit_display: 0.0,
            limit_sleep: 0.0,
            armed_display: None,
            armed_sleep: None,
            idle_fired_display: 0,
            idle_fired_sleep: 0,
            xset_applied: None,
            errors: Vec::new(),
            lid_events: Vec::new(),
            lid_display_off: false,
            lid_retry_action: None,
            lid_retry_at: None,
            lid_retry_count: 0,
            critical_action_taken: false,
            saver,
            auto_profile,
            warned: Vec::new(),
            bright_grab: HashMap::new(),
            bright_presses: 0,
            last_cooling_key: None,
            last_gpu_key: None,
            fs_atoms: None,
            gamepad: GamepadTracker::new(),
            idle_inhibited: false,
            dpms_active: false,
            dpms_secs: 0,
            base_presentation: false,
            exit_code: 0,
        }
    }

    fn log_error(&mut self, text: impl Into<String>) {
        let t = text.into();
        eprintln!("{} error: {}", now_hms(), t);
        self.errors.push(ErrorEntry {
            time: now_hms(),
            text: t,
        });
        if self.errors.len() > 10 {
            let drain = self.errors.len() - 10;
            self.errors.drain(0..drain);
        }
    }

    fn s(&self) -> Map<String, Value> {
        power::settings(Some(&self.active_plan), None)
    }

    fn on_battery(&self) -> bool {
        self.up.effective_on_battery()
    }

    fn cur_str(&self, key: &str, st: &Map<String, Value>) -> String {
        let k = power::key_for(key, self.on_battery());
        st.get(&k)
            .and_then(Value::as_str)
            .unwrap_or("nothing")
            .to_string()
    }

    fn cur_i64(&self, key: &str, st: &Map<String, Value>) -> i64 {
        let k = power::key_for(key, self.on_battery());
        st.get(&k).and_then(Value::as_i64).unwrap_or(0)
    }

    fn method(&self, st: &Map<String, Value>) -> &'static str {
        let m = st
            .get("display_method")
            .and_then(Value::as_str)
            .unwrap_or("dpms");
        if m == "brightness" && power::override_prog("display_off").is_some() {
            "brightness"
        } else {
            "dpms"
        }
    }

    /// (Re)take the power/sleep/hibernate(/lid) key block lock. The new fd is acquired before
    /// the old one drops, so there is never a window in which logind handles the keys itself.
    /// The lid is included whenever this PC is known to have one ([`next_lid_capable`]), even
    /// while UPower cannot be read. Returns `true` when a lock is held afterwards.
    fn take_keys(&mut self) -> bool {
        if self.keys_parked {
            return false;
        }
        let Some(ref bus) = self.bus else {
            return self.keys_fd.is_some();
        };
        let include_lid = self.lid_capable;
        let what = power::keys_what(include_lid);
        match power::logind_inhibit(bus, what, WHY, "block") {
            Ok(fd) => {
                eprintln!("{} inhibitor held: {}", now_hms(), what);
                self.keys_fd = Some(fd);
                self.keys_include_lid = include_lid;
                true
            }
            Err(e) => {
                self.log_error(e);
                false
            }
        }
    }

    /// Take the key lock and prove logind lists it for this pid with every needed key.
    fn take_keys_verified(&mut self) -> bool {
        if !self.take_keys() {
            return false;
        }
        if self.keys_held() {
            return true;
        }
        self.log_error("power key inhibitor not listed by logind after Inhibit");
        false
    }

    /// Re-take every lock on the current bus (fresh fds; the old ones may belong to a logind
    /// that restarted): keys (verified), sleep delay and, if held, the presentation idle lock.
    fn retake_all_locks(&mut self) -> bool {
        let keys_ok = self.keys_parked || self.take_keys_verified();
        let mut errors = Vec::new();
        if let Some(ref bus) = self.bus {
            if let Err(e) = self.sleep_coord.replace_sleep_inhibitor(bus) {
                errors.push(format!("sleep delay inhibitor: {e}"));
            }
            if self.idle_fd.is_some() {
                match power::logind_inhibit(bus, "idle", IDLE_WHY, "block") {
                    Ok(fd) => self.idle_fd = Some(fd),
                    Err(e) => errors.push(format!("idle inhibitor: {e}")),
                }
            }
        }
        for e in errors {
            self.log_error(e);
        }
        keys_ok
    }

    /// Connect (or reconnect) the system bus: new connection, listener threads of a new
    /// generation, fresh UPower facts, then every lock re-taken and verified on it. The old
    /// connection is closed afterwards so its listener threads end. Returns `true` on success.
    fn connect_bus(&mut self, ctx: &ListenerCtx) -> bool {
        let bus = match power::daemon_system_bus() {
            Ok(b) => b,
            Err(e) => {
                self.log_error(e);
                return false;
            }
        };
        self.bus_gen += 1;
        {
            let mut g = ctx.login1_owner.lock().unwrap_or_else(|e| e.into_inner());
            *g = query_name_owner(&bus, LOGIND_DEST);
        }
        spawn_listeners(&bus, self.bus_gen, ctx);
        let old = self.bus.replace(bus);
        self.bus_suspect = false;
        power::clear_can_cache();
        let fresh = power::upower(self.bus.as_ref());
        self.lid_capable = next_lid_capable(self.lid_capable, &fresh);
        let ok = self.retake_all_locks();
        if self.active_plan.is_empty() {
            // Start-up: nothing applied yet, just record the facts (apply_all runs later).
            self.up = merge_upower(&self.up, fresh);
        } else {
            self.apply_upower(fresh, false);
            self.apply_all();
        }
        if let Some(old) = old {
            let _ = old.close();
        }
        ok
    }

    /// Bus housekeeping when `bus_retry` is due: reconnect a missing or failed bus, otherwise
    /// just re-take and verify the locks.
    fn ensure_bus(&mut self, ctx: &ListenerCtx, now: Instant) {
        let need_connect = self.bus_suspect
            || self.bus.as_ref().is_none_or(|b| b.is_closed());
        let ok = if need_connect {
            self.connect_bus(ctx)
        } else {
            self.retake_all_locks()
        };
        if ok {
            self.bus_retry.succeeded();
        } else {
            self.bus_retry.failed(now);
        }
    }

    /// Hand the power keys back to logind while no X display can deliver them.
    fn park_keys(&mut self) {
        if !self.keys_parked {
            self.keys_parked = true;
            if self.keys_fd.take().is_some() {
                self.log_error(
                    "no X display: power keys handed back to logind until the display returns",
                );
            }
        }
    }

    fn unpark_keys(&mut self, now: Instant) {
        if self.keys_parked {
            self.keys_parked = false;
            if !self.take_keys_verified() {
                self.bus_retry.failed(now);
            }
        }
    }

    /// Try to (re)connect X. On success every X-side resource is rebuilt from scratch.
    fn connect_x(&mut self, now: Instant) -> bool {
        match PowerX11::connect() {
            Ok(x) => {
                self.fs_atoms = FullscreenAtoms::intern(x.conn());
                self.x = Some(x);
                self.alarms_display = 0;
                self.alarms_sleep = 0;
                self.alarms_precheck = 0;
                self.alarm_wake = 0;
                self.armed_display = None;
                self.armed_sleep = None;
                self.armed_precheck = None;
                self.root_props_selected = false;
                self.xset_applied = None;
                self.bright_grab.clear();
                self.x_missing_since = None;
                self.x_retry.succeeded();
                self.unpark_keys(now);
                true
            }
            Err(e) => {
                if self.x_missing_since.is_none() {
                    self.log_error(e);
                    self.x_missing_since = Some(now);
                }
                self.x_retry.failed(now);
                self.poll_x_grace(now);
                false
            }
        }
    }

    /// Without X for [`X_KEYS_GRACE`]: hand the power keys back to logind.
    fn poll_x_grace(&mut self, now: Instant) {
        if self.x.is_none()
            && self
                .x_missing_since
                .is_some_and(|t| now.saturating_duration_since(t) >= X_KEYS_GRACE)
        {
            self.park_keys();
        }
    }

    /// The X connection broke: drop it and reconnect with backoff.
    fn lose_x(&mut self, now: Instant) {
        self.log_error("X connection lost; reconnecting");
        self.x = None;
        self.fs_atoms = None;
        self.x_missing_since = Some(now);
        self.x_retry.arm_now(now);
    }

    fn keys_held(&self) -> bool {
        if self.keys_fd.is_none() {
            return false;
        }
        let rows = power::inhibitors(self.bus.as_ref());
        power::keys_holder_for(rows.as_deref(), &[WHO], self.keys_include_lid)
            == Some(std::process::id())
    }

    fn xfpm_active(&self) -> bool {
        let rows = power::inhibitors(self.bus.as_ref());
        power::keys_holder(rows.as_deref(), &[power::XFPM]).is_some()
    }

    fn set_presentation(&mut self, on: bool) {
        if on && self.idle_fd.is_none() {
            if let Some(ref bus) = self.bus {
                match power::logind_inhibit(bus, "idle", IDLE_WHY, "block") {
                    Ok(fd) => self.idle_fd = Some(fd),
                    Err(e) => self.log_error(format!("idle inhibitor: {e}")),
                }
            }
        } else if !on && self.idle_fd.is_some() {
            self.idle_fd = None;
        }
    }

    fn sync_brightness_keys(&mut self) {
        let is_lap = self.up.is_laptop();
        if let Some(ref mut x) = self.x {
            if is_lap {
                if !x.bright_guard.is_active() {
                    self.bright_grab = x.grab_brightness();
                }
            } else if x.bright_guard.is_active() {
                x.ungrab_brightness();
                self.bright_grab.clear();
            }
        }
    }

    fn up_changed(&mut self) {
        let fresh = power::upower(self.bus.as_ref());
        self.apply_upower(fresh, false);
    }

    /// The one state transition for every UPower refresh (property change, owner reappearing,
    /// resume, bus reconnect, lid retry): merge the read, keep the key lock in step with the lid
    /// capability, then apply lid, AC/battery and laptop changes against the previous state.
    /// After resume a lid that stayed closed puts the PC back to sleep.
    fn apply_upower(&mut self, fresh: UpowerState, resumed: bool) {
        let old = self.up.clone();
        if !fresh.reachable && old.reachable {
            self.log_error("UPower unreachable: keeping the last known lid / power state");
        }
        self.up = merge_upower(&old, fresh);
        self.lid_capable = next_lid_capable(self.lid_capable, &self.up);
        if self.lid_capable != self.keys_include_lid || self.keys_fd.is_none() {
            self.take_keys();
        }
        let lid_changed = self.up.reachable
            && self.up.lid_present
            && self.up.lid_closed != old.lid_closed;
        if lid_changed {
            self.handle_lid(self.up.lid_closed);
        }
        if (self.up.on_battery, self.up.battery.present)
            != (old.on_battery, old.battery.present)
        {
            self.apply_all();
        } else if self.up.battery.percent != old.battery.percent {
            let st = self.s();
            self.check_saver(&st);
        }
        self.warn_battery(&old);
        if self.up.is_laptop() != old.is_laptop() {
            self.sync_brightness_keys();
        }
        if resumed && !lid_changed && self.up.reachable && self.up.lid_present && self.up.lid_closed {
            self.clear_lid_retry();
            self.handle_lid_inner(true, false);
        }
    }

    fn clear_lid_retry(&mut self) {
        self.lid_retry_action = None;
        self.lid_retry_at = None;
        self.lid_retry_count = 0;
    }

    /// Schedule a bounded retry for a failed closed-lid suspend/hibernate attempt so the laptop
    /// does not silently remain awake inside a bag. Returns `true` if a retry was scheduled.
    fn schedule_lid_retry(&mut self, action: &str, now: Instant) -> bool {
        if self.lid_retry_count >= LID_RETRY_MAX {
            self.lid_retry_action = None;
            self.lid_retry_at = None;
            return false;
        }
        self.lid_retry_count += 1;
        self.lid_retry_action = Some(action.to_string());
        self.lid_retry_at = Some(now + LID_RETRY_INTERVAL);
        true
    }

    /// Poll timeout: infinite unless a one-shot deadline is pending (closed-lid retry, bus or X
    /// reconnect, end of a controller quiet window). Idle timers never add a periodic wakeup:
    /// they are XSync alarms and root property events.
    fn next_poll_timeout_ms(&self, now: Instant) -> libc::c_int {
        let mut timeout: Option<i32> = None;
        let mut fold = |rem: i32| {
            timeout = Some(timeout.map_or(rem, |cur: i32| cur.min(rem)));
        };
        if let Some(r) = self.bus_retry.remaining_ms(now) {
            fold(r);
        }
        if let Some(r) = self.x_retry.remaining_ms(now) {
            fold(r);
        }
        if let Some(at) = self.gamepad_quiet_until {
            fold(at.saturating_duration_since(now).as_millis().min(i32::MAX as u128) as i32);
        }
        if let (None, false, Some(t)) = (&self.x, self.keys_parked, self.x_missing_since) {
            let at = t + X_KEYS_GRACE;
            fold(at.saturating_duration_since(now).as_millis().min(i32::MAX as u128) as i32);
        }
        if let Some(at) = self.lid_retry_at {
            let rem = at
                .saturating_duration_since(now)
                .as_millis()
                .clamp(50, i32::MAX as u128) as i32;
            timeout = Some(match timeout {
                Some(cur) => cur.min(rem),
                None => rem,
            });
        }
        timeout.unwrap_or(-1)
    }

    fn poll_lid_retry(&mut self) {
        let Some(at) = self.lid_retry_at else {
            return;
        };
        if Instant::now() < at {
            return;
        }
        self.lid_retry_at = None;
        let fresh = power::upower(self.bus.as_ref());
        self.apply_upower(fresh, false);
        if self.lid_retry_action.is_none() {
            // The refresh saw the lid open (handle_lid cleared the retry).
            return;
        }
        if !self.up.lid_present || !self.up.lid_closed {
            self.clear_lid_retry();
            return;
        }
        self.handle_lid_inner(true, true);
    }

    /// Recheck lid state after resume (`PrepareForSleep(false)`) so a laptop woken accidentally
    /// while still closed in a bag goes back to sleep.
    fn handle_resume(&mut self) {
        let fresh = power::upower(self.bus.as_ref());
        self.apply_upower(fresh, true);
        // X may have lost its blanking settings across suspend: re-check on the next apply.
        self.xset_applied = None;
        self.apply_blanking();
    }

    fn warn_battery(&mut self, old: &UpowerState) {
        if !self.on_battery() {
            self.critical_action_taken = false;
            return;
        }
        let w = self.up.battery.warning.as_str();
        let was = old.battery.warning.as_str();
        let pct_f = self.up.battery.percent;
        let pct = pct_f.unwrap_or(0.0).round() as i64;
        if w != was {
            let _ = nfua_common_rs::i18n::reload_active_locale();
            if w == "low" && !matches!(was, "critical" | "action") {
                self.warned.push("low".into());
                let msg = crate::tr_tpl(
                    "Battery low: {0} % left. Plug in your PC.",
                    "Низький заряд батареї: залишилося {0} %. Підключіть ПК до мережі.",
                )
                .replace("{0}", &pct.to_string());
                notify("battery-low", &msg, false);
            } else if matches!(w, "critical" | "action") && !matches!(was, "critical" | "action") {
                self.warned.push("critical".into());
                let msg = crate::tr_tpl(
                    "Battery very low: {0} % left. Plug in now or your PC will sleep or shut down soon.",
                    "Критично низький заряд батареї: залишилося {0} %. Підключіть живлення зараз, інакше ПК незабаром перейде в режим сну або вимкнеться.",
                )
                .replace("{0}", &pct.to_string());
                notify("battery-empty", &msg, true);
            }
        }
        let at_action_level = w == "action"
            || (w == "critical" && pct_f.is_some_and(|p| p <= CRITICAL_BATTERY_FALLBACK_PCT));
        if at_action_level
            && !self.critical_action_taken
            && !cooling::in_automation()
            && !power::in_test()
            && !self.live
            && !self.xfpm_active()
        {
            self.critical_action_taken = true;
            let order = critical_battery_fallback_order(
                power::possible("hibernate"),
                power::possible("sleep"),
            );
            let mut acted = None;
            for act in order {
                let (ok, detail) = self.do_action(act);
                if ok {
                    acted = Some(act);
                    break;
                }
                self.log_error(format!("critical battery {act} failed: {detail}"));
            }
            if let Some(act) = acted {
                self.warned.push(format!("critical-action:{act}"));
            }
        }
        if self.warned.len() > 10 {
            let drain = self.warned.len() - 10;
            self.warned.drain(0..drain);
        }
    }

    fn handle_lid(&mut self, closed: bool) {
        if !closed {
            self.clear_lid_retry();
        }
        self.handle_lid_inner(closed, false);
    }

    fn handle_lid_inner(&mut self, closed: bool, is_retry: bool) {
        let (done, result) = if closed {
            let st = self.s();
            let mut action = self.cur_str("lid", &st);
            if self.xfpm_active() {
                self.clear_lid_retry();
                (
                    "xfpm".to_string(),
                    (true, "left to xfce4-power-manager (it still runs)".into()),
                )
            } else {
                let docked = power::logind_prop_bool(self.bus.as_ref(), "Docked").unwrap_or(false);
                if docked {
                    let rule = power::logind_prop_string(self.bus.as_ref(), "HandleLidSwitchDocked")
                        .unwrap_or_else(|| "ignore".into());
                    action = match rule.as_str() {
                        "suspend" | "hybrid-sleep" | "suspend-then-hibernate" => "sleep",
                        "hibernate" => "hibernate",
                        "poweroff" => "shutdown",
                        _ => "nothing",
                    }
                    .into();
                }
                let mut transient_unavailable = false;
                if matches!(action.as_str(), "sleep" | "hibernate") && !power::possible(&action) {
                    let cap = if action == "sleep" { "suspend" } else { "hibernate" };
                    if power::can(cap) == "unknown" {
                        transient_unavailable = true;
                    } else {
                        action = "display_off".into();
                    }
                }
                let res = if action == "display_off" {
                    self.clear_lid_retry();
                    let r = self.force_display_off();
                    self.lid_display_off = r.0;
                    r
                } else if transient_unavailable {
                    let dpms = self.force_display_off();
                    self.lid_display_off = dpms.0;
                    let scheduled = self.schedule_lid_retry(&action, Instant::now());
                    if !is_retry {
                        self.log_error(format!(
                            "lid {action} temporarily unavailable (logind CanSuspend/CanHibernate unknown); display off, retry={scheduled}"
                        ));
                    }
                    (false, format!("logind capability unknown; retry={scheduled}; display_off: {}", dpms.1))
                } else {
                    let r = self.do_action(&action);
                    if !r.0 && matches!(action.as_str(), "sleep" | "hibernate") {
                        let dpms = self.force_display_off();
                        self.lid_display_off = dpms.0;
                        let scheduled = self.schedule_lid_retry(&action, Instant::now());
                        if !is_retry {
                            let _ = nfua_common_rs::i18n::reload_active_locale();
                            let msg = if action == "hibernate" {
                                // The shared catalog's Ukrainian row says "sleep" here; the
                                // hibernate wording is pinned for Ukrainian.
                                if crate::is_uk() {
                                    HIBERNATE_LID_FAILED_UK
                                } else {
                                    crate::tr_tpl(
                                        "Could not put the PC to hibernate when closing the lid ({0}). Turned the display off and will retry.",
                                        HIBERNATE_LID_FAILED_UK,
                                    )
                                }
                            } else {
                                crate::tr_tpl(
                                    "Could not put the PC to sleep when closing the lid ({0}). Turned the display off and will retry.",
                                    "Не вдалося перевести ПК у режим сну під час закриття кришки ({0}). Дисплей вимкнено; спробуємо ще раз.",
                                )
                            }
                            .replace("{0}", &r.1);
                            notify("dialog-warning", &msg, true);
                        }
                        self.log_error(format!(
                            "lid {action} failed ({}); fell back to display_off (retry={scheduled}, attempt {}/{})",
                            r.1, self.lid_retry_count, LID_RETRY_MAX
                        ));
                        (false, format!("{}; fallback display_off: {}; retry={scheduled}", r.1, dpms.1))
                    } else {
                        self.clear_lid_retry();
                        r
                    }
                };
                let label = if docked {
                    format!("{action} (docked)")
                } else {
                    action
                };
                (label, res)
            }
        } else {
            let (done, res) = if self.lid_display_off {
                let r = run_quiet(&["xset", "dpms", "force", "on"]);
                self.display_back_on();
                ("display_on".into(), r)
            } else {
                ("nothing".into(), (true, "nothing".into()))
            };
            self.lid_display_off = false;
            (done, res)
        };

        self.lid_events.push(LidEntry {
            time: now_hms(),
            lid: if closed { "closed" } else { "opened" }.into(),
            source: if self.on_battery() {
                "battery"
            } else {
                "plugged in"
            }
            .into(),
            action: done,
            ok: result.0,
            detail: result.1,
        });
        if self.lid_events.len() > 10 {
            let drain = self.lid_events.len() - 10;
            self.lid_events.drain(0..drain);
        }
    }

    fn check_saver(&mut self, st: &Map<String, Value>) {
        let thr = st
            .get("saver_threshold")
            .and_then(Value::as_i64)
            .unwrap_or(20);
        if !self.saver.active {
            if self.active_plan == "max-performance" {
                return;
            }
            let pct = match self.up.battery.percent {
                Some(p) => p,
                None => return,
            };
            if !(self.on_battery() && self.up.battery.present && thr > 0 && pct <= thr as f64) {
                return;
            }
            let info = power::plans();
            if !info.offered.iter().any(|p| p == "power-saver") {
                return;
            }
            let prev = info.active.clone();
            if prev.as_deref() != Some("power-saver") {
                let (ok, text) = power::set_plan_auto("power-saver");
                if !ok {
                    self.log_error(format!("battery saver: {text}"));
                    return;
                }
            }
            self.saver = SaverState {
                active: true,
                previous_plan: prev.filter(|p| p != "power-saver"),
            };
            if let Err(e) = save_json(&saver_path(), &self.saver) {
                self.log_error(format!("saver state: {e}"));
            }
            let _ = nfua_common_rs::i18n::reload_active_locale();
            let pct_i = pct.round() as i64;
            let msg = crate::tr_tpl(
                "Battery saver is on: battery at {0} %. It turns off when you plug in.",
                "Режим енергозбереження увімкнено: заряд батареї {0} %. Він вимкнеться після підключення живлення.",
            )
            .replace("{0}", &pct_i.to_string());
            notify("battery-caution", &msg, false);
        } else if !self.on_battery() {
            let prev = self.saver.previous_plan.clone();
            let info = power::plans();
            if let Some(ref p) = prev {
                if info.active.as_deref() == Some("power-saver") {
                    let (ok, text) = power::set_plan_auto(p);
                    if !ok {
                        self.log_error(format!("battery saver off: {text}"));
                    }
                }
            }
            self.saver = SaverState::default();
            if let Err(e) = save_json(&saver_path(), &self.saver) {
                self.log_error(format!("saver state: {e}"));
            }
        }
    }

    fn xrandr_cmd() -> String {
        power::power_env("XRANDR").unwrap_or_else(|| "xrandr".into())
    }

    fn read_xrandr_rates() -> HashMap<String, (String, f64, String, Option<String>)> {
        let cmd = Self::xrandr_cmd();
        let Some(exe) = power::which(&cmd) else {
            return HashMap::new();
        };
        let Ok(out) = Command::new(&exe)
            .arg("--current")
            .stdin(Stdio::null())
            .output()
        else {
            return HashMap::new();
        };
        if !out.status.success() {
            return HashMap::new();
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut map = HashMap::new();
        let mut cur: Option<String> = None;
        for line in stdout.lines() {
            if !line.is_empty() && !line.starts_with(char::is_whitespace) {
                let mut parts = line.split_whitespace();
                let name = parts.next();
                let status = parts.next();
                cur = if status == Some("connected") {
                    name.map(String::from)
                } else {
                    None
                };
                continue;
            }
            if let Some(ref output) = cur {
                if line.contains('*') && !map.contains_key(output) {
                    let tokens: Vec<&str> = line.split_whitespace().collect();
                    if tokens.len() < 2 {
                        continue;
                    }
                    let mode = tokens[0].to_string();
                    let mut rates = Vec::new();
                    let mut active = None;
                    for &tok in &tokens[1..] {
                        let raw = tok.trim_end_matches(['*', '+']);
                        let Ok(val) = raw.parse::<f64>() else {
                            continue;
                        };
                        rates.push((val, raw.to_string()));
                        if tok.contains('*') {
                            active = Some((val, raw.to_string()));
                        }
                    }
                    if let Some((aval, astr)) = active {
                        let best60 = rates
                            .iter()
                            .filter(|(v, _)| (58.5..=61.5).contains(v))
                            .min_by(|a, b| {
                                (a.0 - 60.0)
                                    .abs()
                                    .partial_cmp(&(b.0 - 60.0).abs())
                                    .unwrap_or(std::cmp::Ordering::Equal)
                            })
                            .map(|(_, s)| s.clone());
                        map.insert(output.clone(), (mode, aval, astr, best60));
                    }
                }
            }
        }
        map
    }

    fn restore_auto_profile(&mut self) {
        let prev_hz = self.auto_profile.previous_hz.clone();
        if !prev_hz.is_empty() {
            let cur_outputs = Self::read_xrandr_rates();
            let cmd = Self::xrandr_cmd();
            for (out, rec) in &prev_hz {
                if cur_outputs.contains_key(out) {
                    let (ok, text) = run_quiet(&[
                        &cmd,
                        "--output",
                        out,
                        "--mode",
                        &rec.mode,
                        "--rate",
                        &rec.rate,
                    ]);
                    if !ok {
                        self.log_error(format!("auto-profile rate restore ({out}): {text}"));
                    }
                }
            }
        }
        if let Some(ref prev_plan) = self.auto_profile.previous_plan {
            let info = power::plans();
            if info.active == self.auto_profile.applied_plan
                && info.offered.iter().any(|p| p == prev_plan)
            {
                let (ok, text) = power::set_plan_auto(prev_plan);
                if !ok {
                    self.log_error(format!("auto-profile plan restore: {text}"));
                }
            }
        }
        self.auto_profile = AutoProfileState::default();
        if let Err(e) = save_json(&auto_profile_path(), &self.auto_profile) {
            self.log_error(format!("auto-profile state: {e}"));
        }
    }

    fn check_auto_profile(&mut self, st: &Map<String, Value>) {
        let enabled = st
            .get("ac_battery_auto_profile")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && self.up.battery.present
            && self.active_plan != "max-performance";
        if !enabled {
            if self.auto_profile.active {
                self.restore_auto_profile();
            }
            return;
        }
        if self.on_battery() && !self.auto_profile.active {
            let mut saved_hz = HashMap::new();
            let cmd = Self::xrandr_cmd();
            for (out, (mode, aval, astr, rate60)) in Self::read_xrandr_rates() {
                if aval > 62.0 {
                    if let Some(r60) = rate60 {
                        let (ok, text) =
                            run_quiet(&[&cmd, "--output", &out, "--mode", &mode, "--rate", &r60]);
                        if ok {
                            saved_hz.insert(
                                out,
                                SavedRate {
                                    mode,
                                    rate: astr,
                                },
                            );
                        } else {
                            self.log_error(format!("auto-profile 60 Hz ({out}): {text}"));
                        }
                    }
                }
            }
            let pinfo = power::plans();
            let prev_plan = pinfo.active.clone();
            let target_plan = if pinfo.offered.iter().any(|p| p == "power-saver")
                && prev_plan.as_deref() != Some("power-saver")
            {
                Some("power-saver".to_string())
            } else if pinfo.offered.iter().any(|p| p == "balanced")
                && prev_plan.as_deref() == Some("performance")
            {
                Some("balanced".to_string())
            } else {
                None
            };
            let mut applied = prev_plan.clone();
            if let Some(ref tp) = target_plan {
                let (ok, text) = power::set_plan_auto(tp);
                if ok {
                    applied = Some(tp.clone());
                } else {
                    self.log_error(format!("auto-profile plan ({tp}): {text}"));
                }
            }
            self.auto_profile = AutoProfileState {
                active: true,
                previous_hz: saved_hz,
                previous_plan: if target_plan.is_some() { prev_plan } else { None },
                applied_plan: if target_plan.is_some() { applied } else { None },
            };
            if let Err(e) = save_json(&auto_profile_path(), &self.auto_profile) {
                self.log_error(format!("auto-profile state: {e}"));
            }
        } else if !self.on_battery() && self.auto_profile.active {
            self.restore_auto_profile();
        }
    }

    fn apply_all(&mut self) {
        self.active_plan = power::active_plan();
        let st = self.s();
        let m = power::minute_seconds();
        let is_max = self.active_plan == "max-performance";
        let display_off = if self.live {
            0
        } else {
            self.cur_i64("display_off", &st)
        };
        let sleep_after = if self.live {
            0
        } else {
            self.cur_i64("sleep_after", &st)
        };
        let dpms = self.method(&st) == "dpms" && display_off > 0;
        let dpms_secs = ((display_off as f64) * m).round().max(1.0) as i64;
        self.dpms_active = dpms;
        self.dpms_secs = dpms_secs;
        self.apply_blanking();
        self.limit_display = if dpms { 0.0 } else { (display_off as f64) * m };
        self.limit_sleep = if power::possible("sleep") {
            (sleep_after as f64) * m
        } else {
            0.0
        };

        if let Some(ref mut x) = self.x {
            if self.armed_display != Some(self.limit_display) {
                self.alarms_display = x.set_alarm(self.limit_display, self.alarms_display, true);
                self.armed_display = Some(self.limit_display);
            }
            if self.armed_sleep != Some(self.limit_sleep) {
                self.alarms_sleep = x.set_alarm(self.limit_sleep, self.alarms_sleep, true);
                self.armed_sleep = Some(self.limit_sleep);
            }
            // Server-side DPMS blanks on its own: a pre-blank alarm lets a fullscreen game or
            // video (or a controller) keep the screen on without any periodic polling.
            let precheck = if dpms {
                precheck_seconds(self.dpms_secs as f64)
            } else {
                0.0
            };
            if self.armed_precheck != Some(precheck) {
                self.alarms_precheck = x.set_alarm(precheck, self.alarms_precheck, true);
                self.armed_precheck = Some(precheck);
            }
        }
        self.sync_idle_watch();

        self.base_presentation = sleep_after == 0 || is_max;
        self.sync_presentation();
        self.check_saver(&st);
        self.check_auto_profile(&st);

        let fb = st
            .get("fan_boost")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_string();
        let vf = st
            .get("vendor_fan_mode")
            .and_then(Value::as_str)
            .unwrap_or("auto")
            .to_string();
        let ckey = (self.active_plan.clone(), fb.clone(), vf.clone());
        if self.last_cooling_key.as_ref() != Some(&ckey) {
            self.last_cooling_key = Some(ckey);
            if !cooling::in_automation() {
                let cooling_plan = if is_max {
                    "performance"
                } else {
                    self.active_plan.as_str()
                };
                let fb_eff = if is_max && fb == "auto" {
                    "on"
                } else {
                    fb.as_str()
                };
                cooling::sync_for_plan_background(cooling_plan, None, true, fb_eff, &vf);
            }
        }
        self.sync_gpu();
    }

    /// GPU + CPU side of the plan (PowerMizer + helper `ApplyPowerPlan` + `ApplyCpuPowerPlan`), in
    /// the background so the main loop never waits. Runs at start, on every plan change and on
    /// every AC ↔ battery change; a laptop on battery gets the eco PowerMizer mapping and the
    /// helper itself drops the VRAM / CPU floors to stock.
    fn sync_gpu(&mut self) {
        let gkey = (self.active_plan.clone(), self.on_battery());
        if self.last_gpu_key.as_ref() == Some(&gkey) {
            return;
        }
        self.last_gpu_key = Some(gkey);
        let src = gpu_tune::PowerSource {
            is_laptop: self.up.is_laptop(),
            on_battery: self.on_battery(),
        };
        let _ = gpu_tune::dispatch_for(&self.active_plan, src, None);
    }

    fn pressed(&mut self, key: &str, device: &str) {
        let now = Instant::now();
        if let Some(&prev) = self.last_press.get(key) {
            if now.duration_since(prev) < Duration::from_secs(1) {
                self.last_press.insert(key.to_string(), now);
                return;
            }
        }
        self.last_press.insert(key.to_string(), now);
        let st = self.s();
        let action = match key {
            "power" => self.cur_str("button", &st),
            "sleep" | "hibernate" => self.cur_str("sleep_button", &st),
            _ => "nothing".into(),
        };
        let (action_done, result) = if self.xfpm_active() {
            (
                "xfpm".to_string(),
                (true, "left to xfce4-power-manager (it still runs)".into()),
            )
        } else {
            let r = self.do_action(&action);
            (action, r)
        };
        self.presses.push(PressEntry {
            time: now_hms(),
            key: key.to_string(),
            device: device.to_string(),
            action: action_done,
            ok: result.0,
            detail: result.1,
        });
        if self.presses.len() > 10 {
            let drain = self.presses.len() - 10;
            self.presses.drain(0..drain);
        }
    }

    fn do_action(&mut self, action: &str) -> (bool, String) {
        match action {
            "nothing" => (true, "nothing".into()),
            "ask" => launch_detached(&["nfua-taskbar".into(), "--shutdown-dialog".into()]),
            "shutdown" => {
                if let Some(local) = power::override_prog("shutdown") {
                    return launch_detached(&[local.to_string_lossy().into_owned()]);
                }
                let mut cmd = paths::self_command(APP);
                cmd.arg("--countdown")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                match paths::spawn_reaped(&mut cmd) {
                    Ok(_) => (true, "built-in countdown, then logind PowerOff".into()),
                    Err(e) => (false, e.to_string()),
                }
            }
            "display_off" => {
                let st = self.s();
                if self.method(&st) == "brightness" {
                    if let Some(local) = power::override_prog("display_off") {
                        return launch_detached(&[local.to_string_lossy().into_owned()]);
                    }
                }
                self.force_display_off()
            }
            "sleep" | "hibernate" => {
                if !power::possible(action) {
                    return (false, format!("{action} is not possible on this PC"));
                }
                let Some(ref bus) = self.bus else {
                    return (false, "logind unavailable".into());
                };
                let method = if action == "sleep" {
                    "Suspend"
                } else {
                    "Hibernate"
                };
                match power::logind_call_bool(bus, method, false) {
                    Ok(()) => (true, action.into()),
                    Err(e) => (false, e),
                }
            }
            other => (false, format!("unknown action {other:?}")),
        }
    }

    fn has_active_idle_timers(&self) -> bool {
        self.dpms_active || self.limit_display > 0.0 || self.limit_sleep > 0.0
    }

    fn sync_presentation(&mut self) {
        self.set_presentation(self.base_presentation || self.idle_inhibited);
    }

    fn check_idle_inhibit(&mut self) -> bool {
        let fullscreen = self
            .x
            .as_ref()
            .zip(self.fs_atoms.as_ref())
            .is_some_and(|(x, atoms)| {
                idle_inhibit::is_fullscreen_active_on(x.conn(), x.root(), atoms)
            });
        let gamepad = self.gamepad.poll(Instant::now());
        let inhibited = fullscreen || gamepad;
        self.idle_inhibited = inhibited;
        inhibited
    }

    /// Push the wanted blanking policy to X. The cache is only trusted while the server's
    /// real settings still match it: a forced display-off (which turns DPMS on), another client
    /// or a resume that changed them makes the policy apply again.
    fn apply_blanking(&mut self) {
        let dpms = self.dpms_active;
        let dpms_secs = self.dpms_secs;
        let want: Vec<Value> = if dpms {
            vec![json!("dpms"), json!(dpms_secs)]
        } else {
            vec![json!("off")]
        };
        if self.xset_applied.as_ref() == Some(&want) {
            let actual = self.x.as_ref().and_then(PowerX11::blanking_state);
            if actual.is_some_and(|a| !a.matches(dpms.then_some(dpms_secs))) {
                self.xset_applied = None;
            }
        }
        if self.xset_applied.as_ref() != Some(&want) {
            let (ok, detail) = if dpms {
                let s = dpms_secs.to_string();
                run_quiet(&["xset", "s", "off", "+dpms", "dpms", "0", "0", &s])
            } else {
                run_quiet(&["xset", "s", "off", "-dpms", "s", "noblank"])
            };
            if ok {
                self.xset_applied = Some(want);
            } else {
                self.log_error(format!("xset: {detail}"));
            }
        }
    }

    /// `xset dpms force off` also switches DPMS on with the server's stored timeouts, so the
    /// cached policy is void afterwards and the first real input (a one-shot XSync wake alarm)
    /// restores it: "Never" stays never even after a lid close or a "display off" action.
    fn force_display_off(&mut self) -> (bool, String) {
        let r = run_quiet(&["xset", "dpms", "force", "off"]);
        self.xset_applied = None;
        if r.0 {
            if let Some(ref mut x) = self.x {
                self.alarm_wake = x.set_wake_alarm(self.alarm_wake);
            }
        }
        r
    }

    /// The display is on again (input after a forced off, or the lid opened): re-apply policy.
    fn display_back_on(&mut self) {
        if self.alarm_wake != 0 {
            if let Some(ref mut x) = self.x {
                x.clear_alarm(self.alarm_wake);
            }
            self.alarm_wake = 0;
        }
        self.xset_applied = None;
        self.apply_blanking();
    }

    /// Root `PropertyNotify` is selected only while idle timers are armed (no wakeups on focus
    /// changes otherwise); controller fds join the poll set under the same condition.
    fn sync_idle_watch(&mut self) {
        let want = self.has_active_idle_timers();
        if want != self.root_props_selected {
            if let Some(ref x) = self.x {
                x.select_root_properties(want);
                self.root_props_selected = want;
            }
        }
        if want {
            self.gamepad.rescan();
        } else {
            self.gamepad_quiet_until = None;
            if self.idle_inhibited {
                self.idle_inhibited = false;
                self.sync_presentation();
            }
        }
    }

    /// Re-evaluate fullscreen / controller inhibition now; when inhibited, reset the server's
    /// idle time so neither DPMS nor an IDLETIME alarm fires.
    fn refresh_idle_inhibit(&mut self) {
        if !self.has_active_idle_timers() {
            return;
        }
        if self.check_idle_inhibit() {
            if let Some(ref x) = self.x {
                x.reset_screen_saver();
            }
        }
        self.sync_presentation();
    }

    /// A root property changed: only a fullscreen / active-window change matters.
    fn on_root_property(&mut self, atom: u32) {
        let relevant = self
            .fs_atoms
            .as_ref()
            .is_some_and(|a| atom == a.nfua_fullscreen_active || atom == a.net_active_window);
        if relevant {
            self.refresh_idle_inhibit();
        }
    }

    /// Controller input (or noise) woke the loop: drain it, count real input as activity and
    /// take the joystick fds out of the poll set for [`GAMEPAD_QUIET`].
    fn on_gamepad_readable(&mut self, now: Instant) {
        let before = self.gamepad.last_activity_at();
        let _ = self.gamepad.poll(now);
        if self.gamepad.last_activity_at() != before {
            if let Some(ref x) = self.x {
                x.reset_screen_saver();
            }
            self.idle_inhibited = true;
            self.sync_presentation();
        }
        self.gamepad_quiet_until = Some(now + GAMEPAD_QUIET);
    }

    /// End of a controller quiet window: anything queued meanwhile counts, then re-evaluate.
    fn poll_gamepad_quiet(&mut self, now: Instant) {
        let Some(at) = self.gamepad_quiet_until else {
            return;
        };
        if now < at {
            return;
        }
        self.gamepad_quiet_until = None;
        let before = self.gamepad.last_activity_at();
        let _ = self.gamepad.poll(now);
        if self.gamepad.last_activity_at() != before {
            if let Some(ref x) = self.x {
                x.reset_screen_saver();
            }
            self.gamepad_quiet_until = Some(now + GAMEPAD_QUIET);
        }
        self.idle_inhibited = self.check_idle_inhibit();
        self.sync_presentation();
    }

    /// Controller fds to poll right now (none while idle timers are off or in a quiet window).
    fn gamepad_poll_fds(&self) -> Vec<RawFd> {
        if !self.has_active_idle_timers() || self.gamepad_quiet_until.is_some() {
            return Vec::new();
        }
        self.gamepad.raw_fds()
    }

    /// The pre-blank alarm fired (server DPMS mode, user idle for a while): keep the screen
    /// on if a fullscreen app or a controller is in use, otherwise let DPMS blank as planned.
    fn on_precheck_alarm(&mut self) {
        let inhibited = self.check_idle_inhibit();
        if inhibited {
            if let Some(ref x) = self.x {
                x.reset_screen_saver();
            }
        }
        self.sync_presentation();
        let secs = self.armed_precheck.unwrap_or(0.0);
        if let Some(ref mut x) = self.x {
            self.alarms_precheck = x.set_alarm(secs, self.alarms_precheck, inhibited);
        }
    }

    fn handle_x_event(&mut self, ev: PowerXEvent) {
        match ev {
            PowerXEvent::Key { name, device_id } => {
                self.pressed(name, &device_id.to_string());
            }
            PowerXEvent::DevicesChanged => {
                if let Some(ref mut x) = self.x {
                    x.select_devices();
                }
            }
            PowerXEvent::Brightness { up } => {
                self.bright_presses += 1;
                let dir = if up { "up" } else { "down" };
                let (ok, detail) =
                    launch_detached(&["nfua-osd".into(), "brightness".into(), dir.into()]);
                if !ok {
                    self.log_error(format!("brightness key: {detail}"));
                }
            }
            PowerXEvent::RootProperty { atom } => self.on_root_property(atom),
            PowerXEvent::Alarm { id } => {
                if id == 0 {
                    return;
                }
                if self.alarm_wake == id {
                    self.alarm_wake = 0;
                    self.display_back_on();
                }
                if self.alarms_precheck == id {
                    self.on_precheck_alarm();
                }
                if self.alarms_display == id {
                    let inhibited = self.handle_idle("display");
                    if self.alarms_display == id {
                        if let Some(ref mut x) = self.x {
                            self.alarms_display = x.set_alarm(self.limit_display, id, inhibited);
                        }
                    }
                }
                if self.alarms_sleep == id {
                    let inhibited = self.handle_idle("sleep");
                    if self.alarms_sleep == id {
                        if let Some(ref mut x) = self.x {
                            self.alarms_sleep = x.set_alarm(self.limit_sleep, id, inhibited);
                        }
                    }
                }
            }
        }
    }

    fn handle_idle(&mut self, which: &str) -> bool {
        if self.check_idle_inhibit() {
            if let Some(ref x) = self.x {
                x.reset_screen_saver();
            }
            self.sync_presentation();
            return true;
        }
        if which == "display" {
            self.idle_fired_display += 1;
            let _ = self.do_action("display_off");
        } else {
            self.idle_fired_sleep += 1;
            let me = std::process::id();
            let blocker = power::inhibitors(self.bus.as_ref())
                .unwrap_or_default()
                .into_iter()
                .find(|r| {
                    r.mode == "block"
                        && r.pid != me
                        && r.what.split(':').any(|w| w == "idle" || w == "sleep")
                });
            if blocker.is_none() {
                let _ = self.do_action("sleep");
            }
        }
        false
    }

    fn state_map(&self) -> Map<String, Value> {
        let c = power::cooling_state(None);
        let key_devices: Map<String, Value> = self
            .x
            .as_ref()
            .map(|x| {
                x.devices
                    .iter()
                    .map(|(k, v)| (k.to_string(), json!(v)))
                    .collect()
            })
            .unwrap_or_default();
        let st_now = self.s();
        let mut m = Map::new();
        m.insert("inhibitor_held_by_me".into(), json!(self.keys_held()));
        m.insert("sleep_inhibitor_held".into(), json!(self.sleep_coord.has_inhibitor()));
        m.insert("live_session".into(), json!(self.live));
        m.insert("x_connected".into(), json!(self.x.is_some()));
        m.insert("keys_parked".into(), json!(self.keys_parked));
        m.insert("bus_connected".into(), json!(self.bus.as_ref().is_some_and(|b| !b.is_closed())));
        m.insert(
            "idle_limits".into(),
            json!({"display": self.limit_display, "sleep": self.limit_sleep}),
        );
        m.insert("presentation_mode".into(), json!(self.idle_fd.is_some()));
        m.insert("idle_inhibited".into(), json!(self.idle_inhibited));
        m.insert("key_devices".into(), Value::Object(key_devices));
        m.insert(
            "idle_alarms".into(),
            json!({"display": self.alarms_display != 0, "sleep": self.alarms_sleep != 0}),
        );
        m.insert(
            "idle_fired".into(),
            json!({"display": self.idle_fired_display, "sleep": self.idle_fired_sleep}),
        );
        m.insert("xset".into(), json!(self.xset_applied));
        m.insert("presses".into(), json!(self.presses));
        m.insert("errors".into(), json!(self.errors));
        m.insert(
            "power_source".into(),
            json!(if self.on_battery() {
                "battery"
            } else {
                "plugged in"
            }),
        );
        m.insert("laptop".into(), json!(self.up.is_laptop()));
        m.insert("lid_present".into(), json!(self.up.lid_present));
        m.insert("lid_closed".into(), json!(self.up.lid_closed));
        m.insert("battery".into(), self.up.to_json()["battery"].clone());
        m.insert("lid_events".into(), json!(self.lid_events));
        m.insert("battery_saver".into(), json!(self.saver));
        m.insert("auto_profile".into(), json!(self.auto_profile));
        m.insert("cooling".into(), c.to_json());
        m.insert("cooling_profile".into(), json!(c.profile));
        m.insert("plan_timeouts".into(), Value::Object(power::all_plan_timeouts(None)));
        m.insert("battery_warnings".into(), json!(self.warned));
        m.insert("brightness_keys".into(), json!(self.bright_grab));
        m.insert("brightness_presses".into(), json!(self.bright_presses));
        m.insert(
            "display_method_in_force".into(),
            json!(self.method(&st_now)),
        );
        m.insert("uptime_s".into(), json!(self.started.elapsed().as_secs()));
        m
    }

    fn handle_command(&mut self, line: &str, peer_pid: u32, quit: &mut bool) -> Option<String> {
        if line == "PING" {
            return None; // LineServer answers PONG
        }
        if is_mutating_ipc_cmd(line) && peer_is_automation(peer_pid) {
            return Some("ERR refused: automation sessions are read-only".into());
        }
        if line == "QUIT" {
            *quit = true;
            return Some("OK".into());
        }
        if line == "PLAN_CHANGED" {
            self.active_plan = power::active_plan();
            self.apply_all();
            return Some("OK".into());
        }
        if let Some(rest) = line.strip_prefix("SETMANY ") {
            let map: Map<String, Value> = match serde_json::from_str(rest) {
                Ok(m) => m,
                Err(e) => return Some(format!("ERR invalid JSON: {e}")),
            };
            let parsed = match power::parse_many_settings(&map) {
                Ok(p) => p,
                Err(e) => return Some(format!("ERR {}", e.replace('\n', " "))),
            };
            if let Err(e) = power::write_offline(&parsed) {
                return Some(format!("ERR {e}"));
            }
            self.apply_all();
            return Some("OK".into());
        }
        if let Some(rest) = line.strip_prefix("SET_PLAN_TIMEOUTS ") {
            let payload: Value = match serde_json::from_str(rest) {
                Ok(v) => v,
                Err(e) => return Some(format!("ERR {e}")),
            };
            let plan = power::normalize_plan(payload.get("plan").and_then(Value::as_str).unwrap_or(""));
            let Some(vals) = payload.get("values").and_then(Value::as_object) else {
                return Some("ERR invalid plan timeouts payload".into());
            };
            if !power::PLANS.contains(&plan.as_str()) {
                return Some("ERR invalid plan timeouts payload".into());
            }
            for k in vals.keys() {
                if !TIMEOUT_KEYS.contains(&k.as_str()) {
                    return Some(format!("ERR invalid timeout key: {k}"));
                }
            }
            let parsed = match power::parse_many_settings(vals) {
                Ok(p) => p,
                Err(e) => return Some(format!("ERR {}", e.replace('\n', " "))),
            };
            let _ = power::migrate_legacy_timeouts();
            let cfg = power::config_file();
            let raw = config::read(&cfg);
            let mut per_plan = raw
                .get("plan_timeouts")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut pmap = per_plan
                .get(&plan)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (k, v) in parsed {
                pmap.insert(k, v);
            }
            per_plan.insert(plan.clone(), Value::Object(pmap));
            let mut delta = Map::new();
            delta.insert("plan_timeouts".into(), Value::Object(per_plan));
            if let Err(e) = config::merge_write(&cfg, &delta, &[], true) {
                return Some(format!("ERR {e}"));
            }
            self.apply_all();
            let updated = power::timeouts_for_plan(Some(&plan), None);
            return Some(format!(
                "OK {}",
                serde_json::to_string(&updated).unwrap_or_else(|_| "{}".into())
            ));
        }
        if let Some(rest) = line.strip_prefix("DO ") {
            let action = rest.trim();
            if action.is_empty() {
                return Some("ERR usage: DO <action>".into());
            }
            let (ok, detail) = self.do_action(action);
            return Some(if ok {
                format!("OK {detail}")
            } else {
                format!("ERR {detail}")
            });
        }
        if line == "PRESS power" || line == "PRESS sleep" {
            if power::power_env("TEST_PRESS").as_deref() == Some("1") {
                let which = line.split_whitespace().nth(1).unwrap_or("power");
                self.pressed(which, "socket");
                return Some("OK".into());
            }
            return Some("ERR PRESS is for tests".into());
        }

        let table = power::key_table();
        let active_plan = self.active_plan.clone();
        if line == "STATUS" {
            let mut st = Map::new();
            st.insert("running".into(), json!(true));
            st.insert("pid".into(), json!(std::process::id()));
            st.insert("settings".into(), Value::Object(self.s()));
            for (k, v) in self.state_map() {
                st.insert(k, v);
            }
            return Some(serde_json::to_string(&st).unwrap_or_else(|_| "{}".into()));
        }
        if let Some(rest) = line.strip_prefix("SET ") {
            if let Some((k, raw_v)) = rest.split_once(' ') {
                let mut map = Map::new();
                map.insert(k.to_string(), json!(raw_v));
                let parsed = match power::parse_many_settings(&map) {
                    Ok(p) => p,
                    Err(e) => return Some(format!("ERR {}", e.replace('\n', " "))),
                };
                if let Err(e) = power::write_offline(&parsed) {
                    return Some(format!("ERR {e}"));
                }
                self.apply_all();
                return Some("OK".into());
            }
        }
        cli::serve_hook(
            line,
            &table,
            || power::settings(Some(&active_plan), None),
            |k, v| {
                let mut map = Map::new();
                map.insert(k.to_string(), v);
                let parsed = power::parse_many_settings(&map)?;
                power::write_offline(&parsed)
            },
            || self.state_map(),
        )
    }
}

/// What every listener thread needs: the channel + wake pipe into the main loop, the sleep
/// coordinator and the shared view of logind's unique name.
struct ListenerCtx {
    tx: mpsc::Sender<DbusSignalMsg>,
    wake_fd: RawFd,
    sleep_coord: Arc<SleepCoordinator>,
    login1_owner: Arc<Mutex<Option<String>>>,
}

/// Run one subscription on its own thread. `on_msg` returns `false` to stop. However the
/// thread ends (subscription refused, bus closed, channel gone) it reports
/// [`DbusSignalMsg::ListenerDied`] for its generation so the main loop reconnects.
fn spawn_listener<F>(
    bus: &Connection,
    gen: u64,
    ctx: &ListenerCtx,
    rule: zbus::Result<zbus::MatchRule<'static>>,
    mut on_msg: F,
) where
    F: FnMut(&Connection, zbus::message::Message, &mpsc::Sender<DbusSignalMsg>) -> bool
        + Send
        + 'static,
{
    let bus = bus.clone();
    let tx = ctx.tx.clone();
    let wake_fd = ctx.wake_fd;
    thread::spawn(move || {
        if let Ok(rule) = rule {
            if let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, &bus, None) {
                for msg in iter {
                    let Ok(msg) = msg else {
                        break;
                    };
                    if !on_msg(&bus, msg, &tx) {
                        break;
                    }
                }
            }
        }
        let _ = tx.send(DbusSignalMsg::ListenerDied(gen));
        wake_main(wake_fd);
    });
}

/// Install every system-bus subscription of generation `gen` (UPower properties, power
/// profiles, bus name owners, logind `PrepareForSleep`).
fn spawn_listeners(bus: &Connection, gen: u64, ctx: &ListenerCtx) {
    let props_rule = |b: zbus::match_rule::Builder<'static>| {
        b.interface("org.freedesktop.DBus.Properties")
            .and_then(|r| r.member("PropertiesChanged"))
    };
    let wake_fd = ctx.wake_fd;
    let send = move |tx: &mpsc::Sender<DbusSignalMsg>, m: DbusSignalMsg| -> bool {
        let ok = tx.send(m).is_ok();
        wake_main(wake_fd);
        ok
    };

    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(power::UP_DEST)
        .and_then(props_rule)
        .map(|r| r.build());
    spawn_listener(bus, gen, ctx, rule, move |_, _, tx| {
        send(tx, DbusSignalMsg::UpowerChanged)
    });

    let rule = props_rule(zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal))
        .and_then(|r| r.path("/org/freedesktop/UPower/PowerProfiles"))
        .map(|r| r.build());
    spawn_listener(bus, gen, ctx, rule, move |_, _, tx| {
        send(tx, DbusSignalMsg::PlanChanged)
    });

    // Name owners: logind restarting (re-take every lock) and UPower coming back (re-read it:
    // a restarted UPower sends no PropertiesChanged for the state it starts with).
    let owner = Arc::clone(&ctx.login1_owner);
    let sc = Arc::clone(&ctx.sleep_coord);
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender("org.freedesktop.DBus")
        .and_then(|r| r.interface("org.freedesktop.DBus"))
        .and_then(|r| r.member("NameOwnerChanged"))
        .map(|r| r.build());
    spawn_listener(bus, gen, ctx, rule, move |bus, msg, tx| {
        if msg.header().sender().map(|s| s.as_str()) != Some("org.freedesktop.DBus") {
            return true;
        }
        let Ok((name, _old, new_owner)) = msg.body().deserialize::<(String, String, String)>()
        else {
            return true;
        };
        if name == LOGIND_DEST {
            {
                let mut g = owner.lock().unwrap_or_else(|e| e.into_inner());
                *g = (!new_owner.is_empty()).then(|| new_owner.clone());
            }
            if !new_owner.is_empty() {
                let _ = sc.replace_sleep_inhibitor(bus);
                return send(tx, DbusSignalMsg::LogindRestarted);
            }
        } else if name == power::UP_DEST && !new_owner.is_empty() {
            return send(tx, DbusSignalMsg::UpowerChanged);
        }
        true
    });

    let owner = Arc::clone(&ctx.login1_owner);
    let sc = Arc::clone(&ctx.sleep_coord);
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(LOGIND_DEST)
        .and_then(|r| r.interface(LOGIND_IFACE))
        .and_then(|r| r.member("PrepareForSleep"))
        .and_then(|r| r.path(LOGIND_PATH))
        .map(|r| r.build());
    spawn_listener(bus, gen, ctx, rule, move |bus, msg, tx| {
        let sender = msg.header().sender().map(|s| s.as_str().to_string());
        let trusted = {
            let mut g = owner.lock().unwrap_or_else(|e| e.into_inner());
            if is_trusted_logind_signal(g.as_deref(), sender.as_deref()) {
                true
            } else {
                *g = query_name_owner(bus, LOGIND_DEST);
                is_trusted_logind_signal(g.as_deref(), sender.as_deref())
            }
        };
        if !trusted {
            return true;
        }
        if let Ok(going) = msg.body().deserialize::<bool>() {
            sc.handle_prepare_sleep(going, bus);
            if !going {
                // After resume: one UPower transition (AC changes made while asleep are
                // applied) plus the closed-lid check.
                return send(tx, DbusSignalMsg::Resumed);
            }
        }
        true
    });
}

pub fn run_daemon() -> i32 {
    let _ = nfua_common_rs::i18n::reload_active_locale();
    let _lock = match InstanceLock::acquire_app(APP) {
        Ok(Some(l)) => l,
        Ok(None) => {
            eprintln!("{APP}: another handler is running");
            return 0;
        }
        Err(e) => {
            eprintln!("{APP}: lock error: {e}");
            return 1;
        }
    };

    let sig_pipe = match TermSignals::install() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{APP}: signal pipe error: {e}");
            return 1;
        }
    };
    let dbus_pipe = match WakePipe::new() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{APP}: wake pipe error: {e}");
            return 1;
        }
    };
    let (dbus_tx, dbus_rx) = mpsc::channel::<DbusSignalMsg>();
    let sleep_coord = Arc::new(SleepCoordinator::new());
    let ctx = ListenerCtx {
        tx: dbus_tx,
        wake_fd: dbus_pipe.write_fd,
        sleep_coord: Arc::clone(&sleep_coord),
        login1_owner: Arc::new(Mutex::new(None)),
    };

    // FIRST: the system bus and the power/sleep/hibernate(/lid) block lock, before anything
    // slow (powerprofilesctl, X) runs, so a restarted handler leaves no window in which logind
    // would act on the power key itself. A bus that is not there yet is retried with backoff.
    let mut handler = Handler::new(Arc::clone(&sleep_coord));
    if !handler.connect_bus(&ctx) {
        if power::in_test() && handler.bus.is_none() {
            return 1;
        }
        handler.bus_retry.failed(Instant::now());
    }

    if !cooling::in_automation() {
        let _ = power::migrate_legacy_timeouts();
    }
    power::GPU_TUNED_BY_DAEMON.store(true, std::sync::atomic::Ordering::Relaxed);
    handler.active_plan = power::active_plan();

    // X11 for raw ACPI buttons + XSync IDLETIME + laptop brightness keys (retried with backoff).
    handler.connect_x(Instant::now());
    handler.sync_brightness_keys();
    handler.apply_all();

    let sock_path = power::daemon_socket_path();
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

    let cfg_path = power::config_file();
    if let Some(parent) = cfg_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut cfg_watcher = FileWatcher::new(std::slice::from_ref(&cfg_path)).ok();
    // Controller hotplug: `/dev/input` changes only when a device comes or goes.
    let input_watch = InputDirWatch::new(handler.gamepad.input_dir());

    eprintln!("{} ready, pid {}", now_hms(), std::process::id());

    let mut quit = false;
    while !quit && !TERM_FLAG.load(Ordering::Relaxed) {
        let mut pfds = vec![
            libc::pollfd {
                fd: sig_pipe.read_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: dbus_pipe.read_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let dbus_idx = 1;
        let x_idx = if let Some(ref x) = handler.x {
            pfds.push(libc::pollfd {
                fd: x.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            Some(pfds.len() - 1)
        } else {
            None
        };
        let ino_idx = if let Some(ref w) = cfg_watcher {
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            Some(pfds.len() - 1)
        } else {
            None
        };
        let input_idx = match input_watch {
            Some(ref w) if handler.has_active_idle_timers() => {
                pfds.push(libc::pollfd {
                    fd: w.fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
                Some(pfds.len() - 1)
            }
            _ => None,
        };
        let js_start = pfds.len();
        for fd in handler.gamepad_poll_fds() {
            pfds.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let js_end = pfds.len();
        let sock_start = pfds.len();
        pfds.push(libc::pollfd {
            fd: server.listener_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        for cfd in server.client_fds() {
            pfds.push(libc::pollfd {
                fd: cfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }

        // Zero idle wakeups: only one-shot deadlines (lid retry, reconnects, controller quiet
        // window) give a finite timeout.
        let poll_timeout: libc::c_int = handler.next_poll_timeout_ms(Instant::now());
        // SAFETY: Valid `pollfd` array.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, poll_timeout) };
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        if pfds[0].revents & libc::POLLIN != 0 {
            sig_pipe.drain();
            if TERM_FLAG.load(Ordering::Relaxed) {
                break;
            }
        }

        if let Some(xi) = x_idx {
            let rev = pfds[xi].revents;
            let mut lost = rev & (libc::POLLHUP | libc::POLLERR) != 0;
            if !lost && rev & libc::POLLIN != 0 {
                let events = match handler.x.as_mut().map(PowerX11::drain_events) {
                    Some(Ok(evs)) => evs,
                    Some(Err(())) => {
                        lost = true;
                        Vec::new()
                    }
                    None => Vec::new(),
                };
                for ev in events {
                    handler.handle_x_event(ev);
                }
            }
            if lost {
                handler.lose_x(Instant::now());
            }
        }

        if pfds[dbus_idx].revents & libc::POLLIN != 0 {
            dbus_pipe.drain();
            while let Ok(msg) = dbus_rx.try_recv() {
                match msg {
                    DbusSignalMsg::UpowerChanged => handler.up_changed(),
                    DbusSignalMsg::PlanChanged => handler.apply_all(),
                    DbusSignalMsg::LogindRestarted => {
                        power::clear_can_cache();
                        if !handler.retake_all_locks() {
                            handler.bus_retry.failed(Instant::now());
                        }
                        // CanSuspend may have changed with the new logind (sleep idle limit).
                        handler.apply_all();
                    }
                    DbusSignalMsg::Resumed => handler.handle_resume(),
                    DbusSignalMsg::ListenerDied(gen) => {
                        if gen == handler.bus_gen && !handler.bus_suspect {
                            handler.log_error("system bus listener stopped; reconnecting");
                            handler.bus_suspect = true;
                            handler.bus_retry.arm_now(Instant::now());
                        }
                    }
                }
            }
        }

        if let Some(ii) = ino_idx {
            if pfds[ii].revents & libc::POLLIN != 0 {
                if let Some(ref mut w) = cfg_watcher {
                    if !w.drain_changes().is_empty() {
                        handler.apply_all();
                    }
                }
            }
        }

        if let Some(ii) = input_idx {
            if pfds[ii].revents & libc::POLLIN != 0 {
                if let Some(ref w) = input_watch {
                    w.drain();
                }
                handler.gamepad.rescan();
            }
        }

        if pfds[js_start..js_end].iter().any(|p| p.revents != 0) {
            handler.on_gamepad_readable(Instant::now());
        }

        if pfds[sock_start..].iter().any(|p| p.revents != 0) {
            server.poll_once(|line, pid| handler.handle_command(line, pid, &mut quit));
        }

        let now = Instant::now();
        if handler.bus_retry.due(now) {
            handler.ensure_bus(&ctx, now);
        }
        if handler.x.is_none() && handler.x_retry.due(now) && handler.connect_x(now) {
            handler.sync_brightness_keys();
            handler.apply_all();
        }
        handler.poll_x_grace(now);
        handler.poll_lid_retry();
        handler.poll_gamepad_quiet(Instant::now());
    }

    SIG_WRITE_FD.store(-1, Ordering::Relaxed);
    drop(server);
    let _ = fs::remove_file(&sock_path);
    handler.exit_code
}

/// Non-blocking inotify on the controller directory (`IN_CREATE` / `IN_ATTRIB` / `IN_DELETE`).
struct InputDirWatch {
    fd: RawFd,
}

impl InputDirWatch {
    fn new(dir: &std::path::Path) -> Option<Self> {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        // SAFETY: Plain inotify syscalls on a fresh fd we own.
        unsafe {
            let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
            if fd < 0 {
                return None;
            }
            let wd = libc::inotify_add_watch(
                fd,
                c.as_ptr(),
                libc::IN_CREATE | libc::IN_ATTRIB | libc::IN_DELETE,
            );
            if wd < 0 {
                libc::close(fd);
                return None;
            }
            Some(Self { fd })
        }
    }

    fn drain(&self) {
        let mut buf = [0u8; 4096];
        loop {
            // SAFETY: Reading into a local buffer from our non-blocking inotify fd.
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for InputDirWatch {
    fn drop(&mut self) {
        // SAFETY: Closing the inotify fd we own exactly once.
        unsafe {
            libc::close(self.fd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn term_signal_wakes_the_poll_loop_and_drop_disarms_it() {
        let term = TermSignals::install().expect("self-pipe");
        assert!(!TermSignals::requested());
        // SAFETY: The handler installed above only sets a flag and writes one byte.
        unsafe {
            libc::raise(libc::SIGTERM);
        }
        assert!(TermSignals::requested());
        let mut pfd = libc::pollfd {
            fd: term.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: Valid single pollfd, zero timeout.
        let rc = unsafe { libc::poll(&mut pfd, 1, 0) };
        assert_eq!(rc, 1, "the signal must wake poll(2)");
        term.drain();
        drop(term);
        assert_eq!(SIG_WRITE_FD.load(Ordering::SeqCst), -1, "a late signal must not hit a reused fd");
        TERM_FLAG.store(false, Ordering::SeqCst);
        // SAFETY: Restore the default disposition for the rest of the test binary.
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_DFL);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGHUP, libc::SIG_DFL);
        }
    }

    #[test]
    fn peer_automation_gate_and_mutating_commands() {
        assert!(is_mutating_ipc_cmd("DO sleep"));
        assert!(is_mutating_ipc_cmd("SET display_off 5"));
        assert!(is_mutating_ipc_cmd("SETMANY {}"));
        assert!(is_mutating_ipc_cmd("SET_PLAN_TIMEOUTS {}"));
        assert!(is_mutating_ipc_cmd("QUIT"));
        assert!(!is_mutating_ipc_cmd("STATUS"));
        assert!(!is_mutating_ipc_cmd("GET display_off"));
        assert!(!is_mutating_ipc_cmd("PING"));

        assert!(!environ_is_automation_with(b"HOME=/tmp\0DISPLAY=:0\0", false));
        assert!(environ_is_automation_with(b"NFUA_AGENT_READONLY=1\0", false));
        assert!(environ_is_automation_with(b"NFUA_AUTOMATION=1\0", false));
        assert!(!environ_is_automation_with(b"NFUA_AUTOMATION=0\0", false));
        assert!(!environ_is_automation_with(b"NFUA_AGENT_READONLY=\0", false));
        // Production (allow_override=false) must NEVER allow NFUA_ALLOW_AUTOMATION_WRITE=1 to bypass
        assert!(environ_is_automation_with(
            b"NFUA_AGENT_READONLY=1\0NFUA_ALLOW_AUTOMATION_WRITE=1\0",
            false
        ));
        // Tests (allow_override=true) can opt in
        assert!(!environ_is_automation_with(
            b"NFUA_AGENT_READONLY=1\0NFUA_ALLOW_AUTOMATION_WRITE=1\0",
            true
        ));
        assert!(peer_is_automation(0));
        assert!(peer_is_automation(999_999_999));
    }

    #[test]
    fn logind_signal_trust_filter_rejects_spoofed_senders() {
        assert!(is_trusted_logind_signal(Some(":1.5"), Some(":1.5")));
        assert!(!is_trusted_logind_signal(Some(":1.5"), Some(":1.99")));
        assert!(!is_trusted_logind_signal(Some(":1.5"), None));
        assert!(!is_trusted_logind_signal(None, Some(":1.5")));
        assert!(!is_trusted_logind_signal(Some(""), Some("")));
    }

    #[test]
    fn critical_battery_fallback_prefers_hibernate_then_sleep_then_shutdown() {
        assert_eq!(
            critical_battery_fallback_order(true, true),
            vec!["hibernate", "sleep", "shutdown"]
        );
        assert_eq!(
            critical_battery_fallback_order(false, true),
            vec!["sleep", "shutdown"]
        );
        assert_eq!(
            critical_battery_fallback_order(true, false),
            vec!["hibernate", "shutdown"]
        );
        assert_eq!(critical_battery_fallback_order(false, false), vec!["shutdown"]);
    }

    #[test]
    fn closed_lid_retry_is_bounded_and_cancels_on_open() {
        let mut h = Handler::new(Arc::new(SleepCoordinator::new()));
        let t0 = Instant::now();
        assert_eq!(h.next_poll_timeout_ms(t0), -1, "idle without timers or lid retry");
        for i in 1..=LID_RETRY_MAX {
            assert!(h.schedule_lid_retry("sleep", t0), "retry {i}");
            assert_eq!(h.lid_retry_count, i);
            let ms = h.next_poll_timeout_ms(t0);
            assert!(ms > 0 && ms <= LID_RETRY_INTERVAL.as_millis() as i32, "ms={ms}");
        }
        assert!(!h.schedule_lid_retry("sleep", t0), "retries must be bounded");
        assert_eq!(h.next_poll_timeout_ms(t0), -1);

        // Opening the lid cancels any pending retry cleanly.
        assert!(!h.schedule_lid_retry("sleep", t0));
        h.clear_lid_retry();
        assert!(h.schedule_lid_retry("sleep", t0));
        h.handle_lid(false);
        assert!(h.lid_retry_action.is_none());
        assert!(h.lid_retry_at.is_none());
        assert_eq!(h.lid_retry_count, 0);
        assert_eq!(h.next_poll_timeout_ms(t0), -1);
    }

    #[test]
    fn every_verb_but_the_read_only_ones_is_gated() {
        assert!(is_mutating_ipc_cmd("PLAN_CHANGED"));
        assert!(is_mutating_ipc_cmd("PRESS power"));
        assert!(is_mutating_ipc_cmd("SOMETHING_NEW"));
        assert!(is_mutating_ipc_cmd(""));
        assert!(!is_mutating_ipc_cmd("STATUS"));
        assert!(!is_mutating_ipc_cmd("GET plan"));
    }

    fn up(reachable: bool, lid: bool, closed: bool, on_battery: bool) -> UpowerState {
        UpowerState {
            reachable,
            lid_present: lid,
            lid_closed: closed,
            on_battery,
            ..UpowerState::default()
        }
    }

    #[test]
    fn a_failed_upower_read_keeps_every_known_fact() {
        let prev = up(true, true, true, true);
        let merged = merge_upower(&prev, UpowerState::default());
        assert!(!merged.reachable);
        assert!(merged.lid_present && merged.lid_closed && merged.on_battery);
        let fresh = up(true, true, false, false);
        assert_eq!(merge_upower(&prev, fresh.clone()), fresh);
    }

    #[test]
    fn lid_capability_is_sticky_across_failed_reads() {
        assert!(next_lid_capable(true, &UpowerState::default()));
        assert!(!next_lid_capable(false, &UpowerState::default()));
        assert!(!next_lid_capable(true, &up(true, false, false, false)));
        assert!(next_lid_capable(false, &up(true, true, false, false)));
    }

    #[test]
    fn transient_upower_failure_never_narrows_the_lid_lock() {
        let mut h = Handler::new(Arc::new(SleepCoordinator::new()));
        h.active_plan = "balanced".into();
        h.up = up(true, true, false, false);
        h.lid_capable = true;
        h.keys_include_lid = true;
        h.apply_upower(UpowerState::default(), false);
        assert!(h.lid_capable, "lid capability survives a failed read");
        assert!(h.keys_include_lid, "the lock still covers the lid");
        assert!(h.up.lid_present);
        assert!(h.lid_events.is_empty(), "no fake lid transition");
    }

    #[test]
    fn acpi_lid_hint_reads_the_proc_tree() {
        let dir = env::temp_dir().join(format!("nfua-power-lid-hint-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(!acpi_lid_hint(&dir));
        fs::create_dir_all(dir.join("acpi/button/lid/LID0")).unwrap();
        assert!(!acpi_lid_hint(&dir));
        fs::write(dir.join("acpi/button/lid/LID0/state"), "state:      open\n").unwrap();
        assert!(acpi_lid_hint(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconnect_backoff_doubles_up_to_the_cap_and_resets() {
        let t0 = Instant::now();
        let mut b = Backoff::new(Duration::from_millis(500), Duration::from_secs(2));
        assert!(!b.due(t0));
        assert_eq!(b.remaining_ms(t0), None);
        b.failed(t0);
        assert_eq!(b.remaining_ms(t0), Some(500));
        b.failed(t0);
        assert_eq!(b.remaining_ms(t0), Some(1000));
        b.failed(t0);
        b.failed(t0);
        assert_eq!(b.remaining_ms(t0), Some(2000), "capped");
        b.arm_now(t0);
        assert!(b.due(t0));
        b.succeeded();
        assert!(!b.due(t0 + Duration::from_secs(60)));
        b.failed(t0);
        assert_eq!(b.remaining_ms(t0), Some(500), "delay reset after success");
    }

    #[test]
    fn idle_timers_add_no_periodic_wakeup() {
        let mut h = Handler::new(Arc::new(SleepCoordinator::new()));
        h.dpms_active = true;
        h.limit_sleep = 600.0;
        assert!(h.has_active_idle_timers());
        assert_eq!(h.next_poll_timeout_ms(Instant::now()), -1);
        let now = Instant::now();
        h.gamepad_quiet_until = Some(now + GAMEPAD_QUIET);
        let ms = h.next_poll_timeout_ms(now);
        assert!(ms > 0 && ms <= GAMEPAD_QUIET.as_millis() as i32);
        h.gamepad_quiet_until = None;
        h.x_retry.failed(now);
        assert_eq!(h.next_poll_timeout_ms(now), X_RETRY_MIN.as_millis() as i32);
    }

    #[test]
    fn pre_blank_check_runs_before_the_server_blanks() {
        assert_eq!(precheck_seconds(0.0), 0.0);
        assert_eq!(precheck_seconds(600.0), 590.0);
        assert_eq!(precheck_seconds(20.0), 10.0);
        assert_eq!(precheck_seconds(1.0), 1.0);
    }

    #[test]
    fn forced_display_off_voids_the_cached_blanking_policy() {
        let _g = crate::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = env::temp_dir().join(format!("nfua-power-xset-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("calls");
        let fake = dir.join("xset");
        fs::write(
            &fake,
            format!("#!/bin/sh\necho \"$*\" >> '{}'\n", log.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let prev_path = env::var_os("PATH");
        env::set_var("PATH", &dir);

        let mut h = Handler::new(Arc::new(SleepCoordinator::new()));
        h.dpms_active = false;
        h.apply_blanking();
        h.apply_blanking();
        assert_eq!(h.xset_applied, Some(vec![json!("off")]));
        let (ok, _) = h.force_display_off();
        assert!(ok);
        assert_eq!(h.xset_applied, None, "force off turns DPMS on: cache must not be trusted");
        h.display_back_on();
        assert_eq!(h.xset_applied, Some(vec![json!("off")]));

        match prev_path {
            Some(p) => env::set_var("PATH", p),
            None => env::remove_var("PATH"),
        }
        let calls = fs::read_to_string(&log).unwrap_or_default();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(
            lines,
            vec!["s off -dpms s noblank", "dpms force off", "s off -dpms s noblank"],
            "policy applied once, forced off, then re-applied once the display is back"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
