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

use crate::cooling;
use crate::idle_inhibit::{self, FullscreenAtoms, GamepadTracker};
use crate::power::{self, UpowerState, APP, IDLE_WHY, KEYS_WHAT, TIMEOUT_KEYS, WHO, WHY};
use crate::xinput::{PowerX11, PowerXEvent};
use nfua_common_rs::cli;
use nfua_common_rs::config;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{InstanceLock, LineServer};
use nfua_common_rs::paths;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::io::RawFd;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use zbus::blocking::Connection;
use zbus::zvariant::OwnedFd as ZOwnedFd;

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
        // SAFETY: Standard async-signal-safe handler registration.
        unsafe {
            libc::signal(libc::SIGTERM, on_term_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGINT, on_term_signal as *const () as libc::sighandler_t);
            libc::signal(libc::SIGHUP, on_term_signal as *const () as libc::sighandler_t);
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
    let mut args = vec!["notify-send".to_string()];
    if urgent {
        args.push("-u".into());
        args.push("critical".into());
    }
    args.push("-i".into());
    args.push(icon.into());
    args.push("Power Options".into());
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
    saver: SaverState,
    auto_profile: AutoProfileState,
    warned: Vec<String>,
    bright_grab: HashMap<String, String>,
    bright_presses: u64,
    last_cooling_key: Option<(String, String, String)>,
    fs_atoms: Option<FullscreenAtoms>,
    gamepad: GamepadTracker,
    idle_inhibited: bool,
    dpms_active: bool,
    base_presentation: bool,
    exit_code: i32,
}

impl Handler {
    fn new(bus: Option<Connection>) -> Self {
        let up = power::upower(bus.as_ref());
        let saver = load_json(&saver_path());
        let auto_profile = load_json(&auto_profile_path());
        Self {
            started: Instant::now(),
            live: power::is_live_session(),
            bus,
            keys_fd: None,
            idle_fd: None,
            x: None,
            up,
            active_plan: power::active_plan(),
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
            saver,
            auto_profile,
            warned: Vec::new(),
            bright_grab: HashMap::new(),
            bright_presses: 0,
            last_cooling_key: None,
            fs_atoms: None,
            gamepad: GamepadTracker::new(),
            idle_inhibited: false,
            dpms_active: false,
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

    fn take_keys(&mut self) {
        if let Some(ref bus) = self.bus {
            match power::logind_inhibit(bus, KEYS_WHAT, WHY, "block") {
                Ok(fd) => {
                    eprintln!("{} inhibitor held: {}", now_hms(), KEYS_WHAT);
                    self.keys_fd = Some(fd);
                }
                Err(e) => self.log_error(e),
            }
        }
    }

    fn keys_held(&self) -> bool {
        if self.keys_fd.is_none() {
            return false;
        }
        let rows = power::inhibitors(self.bus.as_ref());
        power::keys_holder(rows.as_deref(), &[WHO]) == Some(std::process::id())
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
        let old = self.up.clone();
        self.up = power::upower(self.bus.as_ref());
        if self.up.lid_present && self.up.lid_closed != old.lid_closed {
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
    }

    fn warn_battery(&mut self, old: &UpowerState) {
        let w = self.up.battery.warning.as_str();
        let was = old.battery.warning.as_str();
        if w == was || !self.on_battery() {
            return;
        }
        let pct = self.up.battery.percent.unwrap_or(0.0).round() as i64;
        if w == "low" && !matches!(was, "critical" | "action") {
            self.warned.push("low".into());
            notify(
                "battery-low",
                &format!("Battery low: {pct} % left. Plug in your PC."),
                false,
            );
        } else if matches!(w, "critical" | "action") && !matches!(was, "critical" | "action") {
            self.warned.push("critical".into());
            notify(
                "battery-empty",
                &format!(
                    "Battery very low: {pct} % left. Plug in now or your PC will sleep or shut down soon."
                ),
                true,
            );
        }
        if self.warned.len() > 10 {
            let drain = self.warned.len() - 10;
            self.warned.drain(0..drain);
        }
    }

    fn handle_lid(&mut self, closed: bool) {
        let (done, result) = if closed {
            let st = self.s();
            let mut action = self.cur_str("lid", &st);
            if self.xfpm_active() {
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
                if matches!(action.as_str(), "sleep" | "hibernate") && !power::possible(&action) {
                    action = "display_off".into();
                }
                let res = if action == "display_off" {
                    let r = run_quiet(&["xset", "dpms", "force", "off"]);
                    self.lid_display_off = r.0;
                    r
                } else {
                    self.do_action(&action)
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
                ("display_on".into(), run_quiet(&["xset", "dpms", "force", "on"]))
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
                let (ok, text) = power::set_plan("power-saver");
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
            notify(
                "battery-caution",
                &format!(
                    "Battery saver is on: battery at {} %. It turns off when you plug in.",
                    pct.round() as i64
                ),
                false,
            );
        } else if !self.on_battery() {
            let prev = self.saver.previous_plan.clone();
            let info = power::plans();
            if let Some(ref p) = prev {
                if info.active.as_deref() == Some("power-saver") {
                    let (ok, text) = power::set_plan(p);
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
                let (ok, text) = power::set_plan(prev_plan);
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
                let (ok, text) = power::set_plan(tp);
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
        let want: Vec<Value> = if dpms {
            vec![json!("dpms"), json!(dpms_secs)]
        } else {
            vec![json!("off")]
        };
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

        self.dpms_active = dpms;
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
        }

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
                cooling::sync_for_plan(cooling_plan, None, true, fb_eff, &vf);
            }
        }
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

    fn do_action(&self, action: &str) -> (bool, String) {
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
                run_quiet(&["xset", "dpms", "force", "off"])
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

    fn poll_idle_inhibit(&mut self) {
        if !self.has_active_idle_timers() {
            if self.idle_inhibited {
                self.idle_inhibited = false;
                self.sync_presentation();
            }
            return;
        }
        if self.check_idle_inhibit() {
            if let Some(ref x) = self.x {
                x.reset_screen_saver();
            }
        }
        self.sync_presentation();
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
        m.insert("live_session".into(), json!(self.live));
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

    fn handle_command(&mut self, line: &str, quit: &mut bool) -> Option<String> {
        if line == "PING" {
            return None; // LineServer answers PONG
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

pub fn run_daemon() -> i32 {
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

    let bus = match power::safe_system_bus() {
        Ok(b) => Some(b),
        Err(e) => {
            if power::in_test() {
                eprintln!("{e}");
                return 1;
            }
            eprintln!("{APP}: warning: {e}");
            None
        }
    };

    let mut handler = Handler::new(bus);
    // FIRST: take logind block inhibitor for power/sleep/hibernate/lid keys
    handler.take_keys();

    // Connect X11 for raw ACPI buttons + XSync IDLETIME + laptop brightness keys
    match PowerX11::connect() {
        Ok(x) => {
            handler.fs_atoms = FullscreenAtoms::intern(x.conn());
            handler.x = Some(x);
        }
        Err(e) => handler.log_error(e),
    }
    handler.sync_brightness_keys();
    handler.apply_all();

    // Background D-Bus signal listener (UPower & PowerProfiles) -> wakes main poll() via pipe
    let dbus_pipe = WakePipe::new().ok();
    let (dbus_tx, dbus_rx) = mpsc::channel::<DbusSignalMsg>();
    if let (Some(ref bus), Some(ref dp)) = (&handler.bus, &dbus_pipe) {
        let wake_fd = dp.write_fd;
        let b_up = bus.clone();
        let tx_up = dbus_tx.clone();
        thread::spawn(move || {
            let Ok(rule) = zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(power::UP_DEST)
                .and_then(|r| r.interface("org.freedesktop.DBus.Properties"))
                .and_then(|r| r.member("PropertiesChanged"))
                .map(|r| r.build())
            else {
                return;
            };
            let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, &b_up, None) else {
                return;
            };
            for msg in iter {
                if msg.is_err() {
                    break;
                }
                if tx_up.send(DbusSignalMsg::UpowerChanged).is_err() {
                    break;
                }
                let b = 1u8;
                unsafe {
                    let _ = libc::write(wake_fd, (&b as *const u8).cast(), 1);
                }
            }
        });

        let b_ppd = bus.clone();
        let tx_ppd = dbus_tx;
        thread::spawn(move || {
            let Ok(rule) = zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .interface("org.freedesktop.DBus.Properties")
                .and_then(|r| r.member("PropertiesChanged"))
                .and_then(|r| r.path("/org/freedesktop/UPower/PowerProfiles"))
                .map(|r| r.build())
            else {
                return;
            };
            let Ok(iter) = zbus::blocking::MessageIterator::for_match_rule(rule, &b_ppd, None)
            else {
                return;
            };
            for msg in iter {
                if msg.is_err() {
                    break;
                }
                if tx_ppd.send(DbusSignalMsg::PlanChanged).is_err() {
                    break;
                }
                let b = 1u8;
                unsafe {
                    let _ = libc::write(wake_fd, (&b as *const u8).cast(), 1);
                }
            }
        });
    }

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

    eprintln!("{} ready, pid {}", now_hms(), std::process::id());

    let mut quit = false;
    while !quit && !TERM_FLAG.load(Ordering::Relaxed) {
        let mut pfds = vec![libc::pollfd {
            fd: sig_pipe.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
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
        let dbus_idx = if let Some(ref dp) = dbus_pipe {
            pfds.push(libc::pollfd {
                fd: dp.read_fd,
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

        // Zero idle wakeups when no idle timers are configured; poll every 15s while idle
        // timers/DPMS are active so fullscreen games and gamepad input keep idle inhibited.
        let poll_timeout: libc::c_int = if handler.has_active_idle_timers() {
            15_000
        } else {
            -1
        };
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
            if rev & (libc::POLLHUP | libc::POLLERR) != 0 {
                handler.log_error("X connection lost");
                handler.exit_code = 3;
                break;
            }
            if rev & libc::POLLIN != 0 {
                let events = if let Some(ref mut x) = handler.x {
                    match x.drain_events() {
                        Ok(evs) => evs,
                        Err(()) => {
                            handler.log_error("X connection lost");
                            handler.exit_code = 3;
                            break;
                        }
                    }
                } else {
                    Vec::new()
                };
                for ev in events {
                    match ev {
                        PowerXEvent::Key { name, device_id } => {
                            handler.pressed(name, &device_id.to_string());
                        }
                        PowerXEvent::DevicesChanged => {
                            if let Some(ref mut x) = handler.x {
                                x.select_devices();
                            }
                        }
                        PowerXEvent::Brightness { up } => {
                            handler.bright_presses += 1;
                            let dir = if up { "up" } else { "down" };
                            let (ok, detail) = launch_detached(&[
                                "nfua-osd".into(),
                                "brightness".into(),
                                dir.into(),
                            ]);
                            if !ok {
                                handler.log_error(format!("brightness key: {detail}"));
                            }
                        }
                        PowerXEvent::Alarm { id } => {
                            if handler.alarms_display != 0 && handler.alarms_display == id {
                                let inhibited = handler.handle_idle("display");
                                if handler.alarms_display == id {
                                    if let Some(ref mut x) = handler.x {
                                        handler.alarms_display =
                                            x.set_alarm(handler.limit_display, id, inhibited);
                                    }
                                }
                            }
                            if handler.alarms_sleep != 0 && handler.alarms_sleep == id {
                                let inhibited = handler.handle_idle("sleep");
                                if handler.alarms_sleep == id {
                                    if let Some(ref mut x) = handler.x {
                                        handler.alarms_sleep =
                                            x.set_alarm(handler.limit_sleep, id, inhibited);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Some(di) = dbus_idx {
            if pfds[di].revents & libc::POLLIN != 0 {
                if let Some(ref dp) = dbus_pipe {
                    dp.drain();
                }
                while let Ok(msg) = dbus_rx.try_recv() {
                    match msg {
                        DbusSignalMsg::UpowerChanged => handler.up_changed(),
                        DbusSignalMsg::PlanChanged => handler.apply_all(),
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

        if pfds[sock_start..].iter().any(|p| p.revents != 0) {
            server.poll_once(|line, _pid| handler.handle_command(line, &mut quit));
        }

        handler.poll_idle_inhibit();
    }

    SIG_WRITE_FD.store(-1, Ordering::Relaxed);
    drop(server);
    let _ = fs::remove_file(&sock_path);
    handler.exit_code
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
}
