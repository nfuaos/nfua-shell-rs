//! Pure-Rust Night Light daemon & CLI (`nfua-nightlight`) over `x11rb` RandR gamma ramps,
//! mirroring `nfua-osd/nightlight.py`.
//!
//! Safety guarantees:
//! - Original CRTC gamma ramps are read and saved to
//!   `$XDG_RUNTIME_DIR/nfua-nightlight-<display>.ramps.json` before warming.
//! - Original ramps are restored bit-for-bit on off, `--quit`, `SIGTERM`/`SIGINT`/`SIGHUP`,
//!   or crash recovery (`--restore` / next start).
//! - Zero idle wakeups when off & settled (`poll(2)` on socket + `inotify`).

use crate::wire::{self, OsdSettings};
use nfua_common_rs::config;
use nfua_common_rs::inotify::FileWatcher;
use nfua_common_rs::ipc::{self, AskResult, InstanceLock, LineServer};
use nfua_common_rs::paths;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt as RandrExt, Crtc};
use x11rb::rust_connection::RustConnection;

pub const APP: &str = "nfua-nightlight";
const CHECK_S: u64 = 30;
const STEP_MS: u64 = 33;
const SETTLE_MS: u64 = 50;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sig(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    // SAFETY: Standard POSIX signal handler setting an `AtomicBool`.
    unsafe {
        libc::signal(libc::SIGTERM, on_sig as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_sig as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_sig as *const () as libc::sighandler_t);
    }
}

pub fn display_id() -> String {
    ipc::display_id(None)
}

pub fn socket_path() -> PathBuf {
    ipc::socket_path(APP, true)
}

pub fn state_file() -> PathBuf {
    wire::config_file()
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("nightlight-state.json")
}

pub fn ramps_file() -> PathBuf {
    paths::runtime_dir().join(format!("{APP}-{}.ramps.json", display_id()))
}

/// Strength `0..=100` -> colour temperature Kelvin (`6500` neutral .. `2000` warm).
pub fn temperature(strength: i32) -> i32 {
    6500 - strength.clamp(0, 100) * 45
}

fn blackbody_raw(kelvin: f64) -> (f64, f64, f64) {
    let t = kelvin / 100.0;
    let r = if t <= 66.0 {
        255.0
    } else {
        329.698727446 * (t - 60.0).powf(-0.1332047592)
    };
    let g = if t <= 66.0 {
        99.4708025861 * t.ln() - 161.1195681661
    } else {
        288.1221695283 * (t - 60.0).powf(-0.0755148492)
    };
    let b = if t >= 66.0 {
        255.0
    } else if t <= 19.0 {
        0.0
    } else {
        138.5177312231 * (t - 10.0).ln() - 305.0447927307
    };
    (r.clamp(0.0, 255.0), g.clamp(0.0, 255.0), b.clamp(0.0, 255.0))
}

/// Relative `(r, g, b)` gains for `kelvin`, normalized so `6500 K == (1.0, 1.0, 1.0)`.
pub fn whitepoint(kelvin: i32) -> (f64, f64, f64) {
    let w = blackbody_raw(f64::from(kelvin));
    let n = blackbody_raw(6500.0);
    let norm = |a: f64, b: f64| if b > 0.0 { (a / b).min(1.0) } else { 1.0 };
    (norm(w.0, n.0), norm(w.1, n.1), norm(w.2, n.2))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ramp {
    pub r: Vec<u16>,
    pub g: Vec<u16>,
    pub b: Vec<u16>,
}

impl Ramp {
    pub fn scaled(&self, gains: (f64, f64, f64)) -> Self {
        let scale = |v: &[u16], g: f64| -> Vec<u16> {
            v.iter()
                .map(|&x| (f64::from(x) * g + 0.5).clamp(0.0, 65535.0) as u16)
                .collect()
        };
        Self {
            r: scale(&self.r, gains.0),
            g: scale(&self.g, gains.1),
            b: scale(&self.b, gains.2),
        }
    }
}

fn parse_hm(text: &str, default_min: i32) -> i32 {
    let Some((h_s, m_s)) = text.split_once(':') else {
        return default_min;
    };
    match (h_s.trim().parse::<i32>(), m_s.trim().parse::<i32>()) {
        (Ok(h), Ok(m)) if (0..24).contains(&h) && (0..60).contains(&m) => h * 60 + m,
        _ => default_min,
    }
}

fn local_now_epoch_and_minutes() -> (i64, i32) {
    let (epoch, mins, _, _) = local_now_details();
    (epoch, mins)
}

/// Returns `(epoch_secs, local_minutes_since_midnight, day_of_year_1_to_366, tz_offset_minutes)`.
fn local_now_details() -> (i64, i32, i32, i32) {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `localtime_r` populates valid `libc::tm` storage.
    unsafe {
        libc::localtime_r(&epoch, &mut tm);
    }
    let mins = tm.tm_hour * 60 + tm.tm_min;
    let day_of_year = (tm.tm_yday + 1).clamp(1, 366);
    let tz_offset_min = (tm.tm_gmtoff / 60) as i32;
    (epoch, mins, day_of_year, tz_offset_min)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SolarWindow {
    /// Normal solar day with local sunrise and sunset minutes in `0..1440`.
    Times { sunrise_min: i32, sunset_min: i32 },
    /// Midnight sun: sun stays above the horizon all day (night light OFF).
    PolarDay,
    /// Polar night: sun stays below the horizon all day (night light ON).
    PolarNight,
}

fn valid_coords(lat: Option<f64>, lon: Option<f64>) -> Option<(f64, f64)> {
    let (la, lo) = (lat?, lon?);
    if !la.is_finite() || !lo.is_finite() {
        return None;
    }
    if !(-90.0..=90.0).contains(&la) || !(-180.0..=180.0).contains(&lo) {
        return None;
    }
    if la == 0.0 && lo == 0.0 {
        return None;
    }
    Some((la, lo))
}

/// Compute local solar sunrise and sunset minutes using the NOAA solar declination and
/// hour-angle equations (90.833° zenith for standard refraction + solar radius).
fn solar_sunrise_sunset(
    lat_deg: f64,
    lon_deg: f64,
    day_of_year: i32,
    tz_offset_min: i32,
) -> SolarWindow {
    use std::f64::consts::PI;
    let doy = f64::from(day_of_year.clamp(1, 366));
    let gamma = (2.0 * PI / 365.0) * (doy - 1.0);
    let eqtime = 229.18
        * (0.000075
            + 0.001868 * gamma.cos()
            - 0.032077 * gamma.sin()
            - 0.014615 * (2.0 * gamma).cos()
            - 0.040849 * (2.0 * gamma).sin());
    let decl = 0.006918
        - 0.399912 * gamma.cos()
        + 0.070257 * gamma.sin()
        - 0.006758 * (2.0 * gamma).cos()
        + 0.000907 * (2.0 * gamma).sin()
        - 0.002697 * (3.0 * gamma).cos()
        + 0.00148 * (3.0 * gamma).sin();

    let lat_rad = lat_deg.to_radians();
    let zenith_rad = 90.833_f64.to_radians();
    let denom = lat_rad.cos() * decl.cos();
    let numer = zenith_rad.cos() - lat_rad.sin() * decl.sin();

    if denom.abs() < 1e-12 {
        return if numer < 0.0 {
            SolarWindow::PolarDay
        } else {
            SolarWindow::PolarNight
        };
    }

    let cos_ha = numer / denom;
    if cos_ha <= -1.0 {
        return SolarWindow::PolarDay;
    }
    if cos_ha >= 1.0 {
        return SolarWindow::PolarNight;
    }

    let ha_deg = cos_ha.acos().to_degrees();
    let solar_noon_local = 720.0 - 4.0 * lon_deg - eqtime + f64::from(tz_offset_min);
    let sunrise_min = ((solar_noon_local - 4.0 * ha_deg).round() as i32).rem_euclid(1440);
    let sunset_min = ((solar_noon_local + 4.0 * ha_deg).round() as i32).rem_euclid(1440);
    SolarWindow::Times {
        sunrise_min,
        sunset_min,
    }
}

fn scheduled_at(
    s: &OsdSettings,
    epoch: i64,
    now_min: i32,
    day_of_year: i32,
    tz_offset_min: i32,
) -> (bool, Option<i64>) {
    if s.nightlight_schedule == "off" {
        return (false, None);
    }
    let day_start = epoch - i64::from(now_min) * 60;

    let (start, end) = if s.nightlight_schedule == "sunset" {
        if let Some((lat, lon)) = valid_coords(s.nightlight_lat, s.nightlight_lon) {
            match solar_sunrise_sunset(lat, lon, day_of_year, tz_offset_min) {
                SolarWindow::PolarDay => return (false, Some(day_start + 86_400)),
                SolarWindow::PolarNight => return (true, Some(day_start + 86_400)),
                SolarWindow::Times {
                    sunrise_min,
                    sunset_min,
                } => (sunset_min, sunrise_min),
            }
        } else {
            (
                parse_hm(&s.nightlight_from, 21 * 60),
                parse_hm(&s.nightlight_to, 7 * 60),
            )
        }
    } else {
        (
            parse_hm(&s.nightlight_from, 21 * 60),
            parse_hm(&s.nightlight_to, 7 * 60),
        )
    };

    if start == end {
        return (false, None);
    }
    let (on, next_min_offset) = if start < end {
        if now_min >= start && now_min < end {
            (true, end - now_min)
        } else if now_min < start {
            (false, start - now_min)
        } else {
            (false, 1440 - now_min + start)
        }
    } else {
        // Overnight window (e.g., 21:00 -> 07:00 or sunset -> sunrise)
        if now_min >= start {
            (true, 1440 - now_min + end)
        } else if now_min < end {
            (true, end - now_min)
        } else {
            (false, start - now_min)
        }
    };
    let next_epoch = day_start + i64::from(now_min + next_min_offset) * 60;
    (on, Some(next_epoch))
}

fn format_local_iso(epoch: i64) -> String {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `localtime_r` populates valid `libc::tm` storage.
    unsafe {
        libc::localtime_r(&epoch, &mut tm);
    }
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

/// Compute `(scheduled_on, next_change_epoch)` from schedule settings.
pub fn scheduled(s: &OsdSettings) -> (bool, Option<i64>) {
    let (epoch, now_min, day_of_year, tz_offset_min) = local_now_details();
    scheduled_at(s, epoch, now_min, day_of_year, tz_offset_min)
}

pub fn read_state() -> Map<String, Value> {
    config::read(&state_file())
}

pub fn write_state(on: bool, s: &OsdSettings) -> Result<(), String> {
    let (sched_on, nxt) = scheduled(s);
    let mut map = Map::new();
    if s.nightlight_schedule == "off" {
        map.insert("on".into(), json!(on));
        map.insert("until".into(), Value::Null);
    } else if nxt.is_some() && sched_on == on {
        // Matches schedule: clear manual override.
    } else {
        map.insert("on".into(), json!(on));
        map.insert("until".into(), json!(nxt));
    }
    config::atomic_write_json(&state_file(), &map).map_err(|e| e.to_string())
}

/// Epoch of the next wanted on / off change: an active manual override's `until`, else the
/// schedule's next edge (`None` when nothing is scheduled).
pub fn next_change_epoch(s: &OsdSettings) -> Option<i64> {
    let (_, nxt) = scheduled(s);
    let st = read_state();
    let (epoch, _) = local_now_epoch_and_minutes();
    if st.get("on").and_then(Value::as_bool).is_some() {
        match st.get("until").and_then(Value::as_f64) {
            None => return None,
            Some(u) if u.is_finite() && (epoch as f64) < u => return Some(u as i64),
            Some(_) => {}
        }
    }
    nxt
}

/// `poll(2)` timeout while off and settled: 1 s past the next change (so the periodic check
/// sees it), at least `CHECK_S` after now, and at most one hour (wall-clock jumps and suspend
/// self-correct).
fn idle_timeout_ms(next_epoch: i64, now_epoch: i64) -> i32 {
    let secs = next_epoch
        .saturating_sub(now_epoch)
        .saturating_add(1)
        .clamp(CHECK_S as i64, 3600);
    (secs * 1000) as i32
}

/// Determine desired state: `(on, why, next_change_iso)`.
pub fn wanted(s: &OsdSettings) -> (bool, &'static str, Option<String>) {
    let (sched_on, nxt) = scheduled(s);
    let st = read_state();
    let (epoch, _) = local_now_epoch_and_minutes();
    if let Some(manual_on) = st.get("on").and_then(Value::as_bool) {
        let until = st.get("until").and_then(Value::as_f64);
        if until.is_none() || (epoch as f64) < until.unwrap() {
            let next_str = until
                .map(|u| format_local_iso(u as i64))
                .or_else(|| nxt.map(format_local_iso));
            return (manual_on, "manual", next_str);
        }
    }
    let why = if s.nightlight_schedule != "off" {
        "schedule"
    } else {
        "off"
    };
    (sched_on, why, nxt.map(format_local_iso))
}

struct XGamma {
    conn: RustConnection,
    root: u32,
}

impl XGamma {
    fn connect() -> Result<Self, String> {
        let (conn, screen_num) = RustConnection::connect(None)
            .map_err(|e| format!("cannot connect to X11 display: {e}"))?;
        let root = conn.setup().roots[screen_num].root;
        Ok(Self { conn, root })
    }

    fn crtcs(&self) -> Vec<Crtc> {
        self.conn
            .randr_get_screen_resources_current(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.crtcs)
            .unwrap_or_default()
    }

    fn get_ramp(&self, crtc: Crtc) -> Option<Ramp> {
        let sz = self
            .conn
            .randr_get_crtc_gamma_size(crtc)
            .ok()?
            .reply()
            .ok()?
            .size;
        if sz == 0 {
            return None;
        }
        let reply = self.conn.randr_get_crtc_gamma(crtc).ok()?.reply().ok()?;
        Some(Ramp {
            r: reply.red,
            g: reply.green,
            b: reply.blue,
        })
    }

    fn set_ramp(&self, crtc: Crtc, ramp: &Ramp) -> bool {
        let ok = self
            .conn
            .randr_set_crtc_gamma(crtc, &ramp.r, &ramp.g, &ramp.b)
            .is_ok();
        let _ = self.conn.flush();
        ok
    }
}

fn save_crash_ramps(orig: &HashMap<Crtc, Ramp>) {
    let mut map = Map::new();
    for (crtc, ramp) in orig {
        if let Ok(v) = serde_json::to_value(ramp) {
            map.insert(crtc.to_string(), v);
        }
    }
    let _ = config::atomic_write_json(&ramps_file(), &map);
}

fn remove_crash_ramps() {
    let _ = fs::remove_file(ramps_file());
}

fn restore_saved_ramps(xg: &XGamma) -> bool {
    let path = ramps_file();
    if !path.is_file() {
        return false;
    }
    let map = config::read(&path);
    let mut restored = false;
    for (k, v) in map {
        if let (Ok(crtc), Ok(ramp)) = (k.parse::<Crtc>(), serde_json::from_value::<Ramp>(v)) {
            if xg.set_ramp(crtc, &ramp) {
                restored = true;
            }
        }
    }
    remove_crash_ramps();
    restored
}

pub fn ask(line: &str, timeout: Duration) -> AskResult {
    ipc::ask(&socket_path(), line, timeout)
}

pub fn restore_now() -> Result<String, String> {
    if matches!(ask(ipc::PING, Duration::from_secs(1)), AskResult::Reply(_)) {
        return Ok("a copy is running: `nfua-osd nightlight --quit` restores the ramps".into());
    }
    let xg = XGamma::connect()?;
    Ok(if restore_saved_ramps(&xg) {
        "restored".into()
    } else {
        "nothing to restore".into()
    })
}

struct NightEngine {
    xg: XGamma,
    orig: HashMap<Crtc, Ramp>,
    last_written: HashMap<Crtc, Ramp>,
    level: f64,
    target: f64,
    on: bool,
    why: &'static str,
    next_change: Option<String>,
    paints: u64,
    crash_saved: bool,
}

impl NightEngine {
    fn new(xg: XGamma) -> Self {
        let mut engine = Self {
            xg,
            orig: HashMap::new(),
            last_written: HashMap::new(),
            level: 0.0,
            target: 0.0,
            on: false,
            why: "off",
            next_change: None,
            paints: 0,
            crash_saved: false,
        };
        engine.adopt();
        engine
    }

    fn adopt(&mut self) {
        let crtcs = self.xg.crtcs();
        let mut changed_orig = false;
        for crtc in crtcs {
            if let Some(now_ramp) = self.xg.get_ramp(crtc) {
                let matches_last = self
                    .last_written
                    .get(&crtc)
                    .map(|lw| lw == &now_ramp)
                    .unwrap_or(false);
                if !matches_last {
                    self.orig.insert(crtc, now_ramp);
                    changed_orig = true;
                }
            }
        }
        if changed_orig && self.level > 0.0 {
            save_crash_ramps(&self.orig);
            self.crash_saved = true;
        }
    }

    fn decide(&mut self, s: &OsdSettings) {
        let (on, why, nxt) = wanted(s);
        self.on = on;
        self.why = why;
        self.next_change = nxt;
        self.target = if on { 1.0 } else { 0.0 };
    }

    fn paint(&mut self, level: f64, strength: i32, force: bool) {
        let lvl = level.clamp(0.0, 1.0);
        self.level = lvl;
        let k = 6500.0 - f64::from(strength.clamp(0, 100)) * 45.0 * lvl;
        let gains = whitepoint(k.round() as i32);

        if lvl > 0.0 && !self.crash_saved {
            save_crash_ramps(&self.orig);
            self.crash_saved = true;
        }

        let mut any_wrote = false;
        for (&crtc, base) in &self.orig {
            let next_ramp = if lvl <= 0.0 {
                base.clone()
            } else {
                base.scaled(gains)
            };
            let same = !force
                && self
                    .last_written
                    .get(&crtc)
                    .map(|lw| lw == &next_ramp)
                    .unwrap_or(false);
            if !same && self.xg.set_ramp(crtc, &next_ramp) {
                self.last_written.insert(crtc, next_ramp);
                any_wrote = true;
            }
        }
        if any_wrote {
            self.paints += 1;
        }
        if lvl <= 0.0 && self.crash_saved {
            remove_crash_ramps();
            self.crash_saved = false;
        }
    }

    fn restore(&mut self) {
        for (&crtc, base) in &self.orig {
            let _ = self.xg.set_ramp(crtc, base);
        }
        self.last_written.clear();
        self.level = 0.0;
        remove_crash_ramps();
        self.crash_saved = false;
    }

    fn status_json(&self, s: &OsdSettings) -> Value {
        json!({
            "running": true,
            "on": self.on,
            "why": self.why,
            "level": (self.level * 1000.0).round() / 1000.0,
            "strength": s.nightlight_strength,
            "kelvin": temperature((f64::from(s.nightlight_strength) * self.level).round() as i32),
            "schedule": s.nightlight_schedule,
            "next_change": self.next_change,
            "paints": self.paints,
            "crtcs": self.orig.len(),
        })
    }
}

pub fn run_daemon() -> i32 {
    STOP.store(false, Ordering::SeqCst);
    install_signals();

    let lock_p = paths::runtime_dir().join(format!("{APP}-{}-{}.lock", paths::real_uid(), display_id()));
    let _lock = match InstanceLock::acquire_at(&lock_p, Duration::from_millis(60)) {
        Ok(Some(l)) => l,
        _ => return 0,
    };

    let sock_p = socket_path();
    let mut server = match LineServer::bind(&sock_p) {
        Ok(Some(s)) => s,
        _ => return 0,
    };

    let xg = match XGamma::connect() {
        Ok(x) => x,
        Err(e) => {
            eprintln!("{APP}: {e}");
            return 1;
        }
    };
    restore_saved_ramps(&xg);

    let mut s = OsdSettings::load();
    let mut engine = NightEngine::new(xg);
    engine.decide(&s);

    let mut watcher = FileWatcher::new(&[wire::config_file(), state_file()]).ok();
    let mut start_level = engine.level;
    let mut fade_t0 = Instant::now();
    let mut last_check = Instant::now();
    let mut settle_at: Option<Instant> = None;
    let mut quit = false;

    while !quit && !STOP.load(Ordering::SeqCst) {
        let fade_ms = s.nightlight_fade_ms.max(0) as f64;
        let fading = (engine.level - engine.target).abs() > 1e-4;
        let now = Instant::now();

        // Off and settled: sleep until the next scheduled / manual change (if any), never
        // forever while a schedule is set (that left the 21:00 turn-on unseen).
        let settled_off = !fading && engine.level <= 0.0 && engine.target <= 0.0;
        let idle_next = if settled_off { next_change_epoch(&s) } else { None };

        let mut timeout_ms: i32 = if fading {
            let elapsed = now.duration_since(fade_t0).as_secs_f64() * 1000.0;
            let p = if fade_ms <= 0.0 {
                1.0
            } else {
                (elapsed / fade_ms).min(1.0)
            };
            engine.paint(
                start_level + (engine.target - start_level) * p,
                s.nightlight_strength,
                false,
            );
            STEP_MS as i32
        } else if settled_off {
            match idle_next {
                // Completely off, no schedule: zero idle wakeups.
                None => -1,
                Some(at) => idle_timeout_ms(at, local_now_epoch_and_minutes().0),
            }
        } else {
            let rem = Duration::from_secs(CHECK_S)
                .saturating_sub(now.duration_since(last_check))
                .as_millis() as i32;
            rem.max(10)
        };

        if let Some(st) = settle_at {
            let rem = st.saturating_duration_since(now).as_millis() as i32;
            timeout_ms = if timeout_ms < 0 {
                rem
            } else {
                timeout_ms.min(rem)
            };
        }

        let mut pfds = vec![libc::pollfd {
            fd: server.listener_fd(),
            events: libc::POLLIN,
            revents: 0,
        }];
        let watch_idx = if let Some(ref w) = watcher {
            pfds.push(libc::pollfd {
                fd: w.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            Some(1usize)
        } else {
            None
        };
        for cfd in server.client_fds() {
            pfds.push(libc::pollfd {
                fd: cfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }

        // SAFETY: `pfds` is a valid mutable slice.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        let mut changed = false;
        server.poll_once(|line, _pid| match line {
            "QUIT" => {
                quit = true;
                Some("OK".into())
            }
            "STATUS" => Some(engine.status_json(&s).to_string()),
            "WAKE" => {
                changed = true;
                Some("OK".into())
            }
            _ => None,
        });

        if let Some(wi) = watch_idx {
            if pfds[wi].revents & libc::POLLIN != 0 {
                if let Some(ref mut w) = watcher {
                    if !w.drain_changes().is_empty() && settle_at.is_none() {
                        settle_at = Some(Instant::now() + Duration::from_millis(SETTLE_MS));
                    }
                }
            }
        }

        let now = Instant::now();
        if let Some(st) = settle_at {
            if now >= st {
                settle_at = None;
                changed = true;
            }
        }

        let need_periodic = (engine.level > 0.0 || idle_next.is_some())
            && now.duration_since(last_check) >= Duration::from_secs(CHECK_S);
        if changed || need_periodic {
            last_check = now;
            let old_strength = s.nightlight_strength;
            if changed {
                s = OsdSettings::load();
            }
            if !fading {
                engine.adopt();
                if engine.level > 0.0 {
                    engine.paint(engine.level, s.nightlight_strength, true);
                }
            }
            let old_target = engine.target;
            engine.decide(&s);
            if (engine.target - old_target).abs() > 1e-4 {
                start_level = engine.level;
                fade_t0 = Instant::now();
            } else if s.nightlight_strength != old_strength && engine.level > 0.0 {
                engine.paint(engine.level, s.nightlight_strength, false);
            }
        }
    }

    engine.restore();
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_kelvin_and_whitepoint_math() {
        assert_eq!(temperature(0), 6500);
        assert_eq!(temperature(100), 2000);
        assert_eq!(temperature(50), 4250);

        let neutral = whitepoint(6500);
        assert!((neutral.0 - 1.0).abs() < 1e-6);
        assert!((neutral.1 - 1.0).abs() < 1e-6);
        assert!((neutral.2 - 1.0).abs() < 1e-6);

        let warm = whitepoint(2500);
        assert!((warm.0 - 1.0).abs() < 1e-6);
        assert!(warm.1 < 0.8);
        assert!(warm.2 < 0.45);
    }

    #[test]
    fn test_idle_timeout_is_bounded() {
        assert_eq!(idle_timeout_ms(1_000_100, 1_000_000), 101_000);
        assert_eq!(idle_timeout_ms(1_000_000, 1_000_000), (CHECK_S as i32) * 1000);
        assert_eq!(idle_timeout_ms(0, 1_000_000), (CHECK_S as i32) * 1000);
        assert_eq!(idle_timeout_ms(i64::MAX, i64::MIN), 3_600_000);
        assert_eq!(idle_timeout_ms(i64::MIN, i64::MAX), (CHECK_S as i32) * 1000);
    }

    #[test]
    fn test_parse_hm_rejects_bad_times() {
        assert_eq!(parse_hm("21:00", 0), 1260);
        assert_eq!(parse_hm(" 7 : 05 ", 0), 425);
        for bad in ["", "24:00", "12:60", "-1:00", "ab:cd", "12", "1:2:3", "９:00"] {
            assert_eq!(parse_hm(bad, 99), 99, "{bad}");
        }
    }

    fn settings_for_sunset(lat: Option<&str>, lon: Option<&str>) -> OsdSettings {
        let mut map = Map::new();
        map.insert("nightlight_schedule".into(), json!("sunset"));
        map.insert("nightlight_from".into(), json!("21:00"));
        map.insert("nightlight_to".into(), json!("07:00"));
        if let Some(la) = lat {
            map.insert("nightlight_lat".into(), json!(la));
        }
        if let Some(lo) = lon {
            map.insert("nightlight_lon".into(), json!(lo));
        }
        let eff = wire::key_table().effective(&map);
        OsdSettings::from_effective(&eff)
    }

    #[test]
    fn test_solar_mid_latitude_summer_and_winter() {
        // Kyiv (50.45 N, 30.52 E)
        // Summer solstice (day 172, UTC+3 = +180 min): sunrise ~04:46 (286), sunset ~21:13 (1273)
        let summer = solar_sunrise_sunset(50.45, 30.52, 172, 180);
        let SolarWindow::Times {
            sunrise_min: s_rise,
            sunset_min: s_set,
        } = summer
        else {
            panic!("expected normal summer solar times, got {summer:?}");
        };
        assert!((275..=298).contains(&s_rise), "summer sunrise {s_rise}");
        assert!((1260..=1285).contains(&s_set), "summer sunset {s_set}");

        // Winter solstice (day 355, UTC+2 = +120 min): sunrise ~07:56 (476), sunset ~15:56 (956)
        let winter = solar_sunrise_sunset(50.45, 30.52, 355, 120);
        let SolarWindow::Times {
            sunrise_min: w_rise,
            sunset_min: w_set,
        } = winter
        else {
            panic!("expected normal winter solar times, got {winter:?}");
        };
        assert!((465..=490).contains(&w_rise), "winter sunrise {w_rise}");
        assert!((945..=970).contains(&w_set), "winter sunset {w_set}");
        assert!(w_set < s_set - 250, "winter sunset must be hours earlier than summer");

        // Verify scheduled_at uses winter sunset (~15:56) rather than fixed 21:00!
        let s = settings_for_sunset(Some("50.45"), Some("30.52"));
        assert_eq!(s.nightlight_lat, Some(50.45));
        assert_eq!(s.nightlight_lon, Some(30.52));
        let day_start = 1_700_000_000_i64;
        // At 17:00 local in winter (1020 min): after sunset (~15:56), before fixed 21:00!
        let (on_17, next_17) = scheduled_at(&s, day_start + 1020 * 60, 1020, 355, 120);
        assert!(on_17, "night light must be ON at 17:00 in mid-latitude winter");
        assert!(next_17.is_some());
        // At 12:00 local in winter (720 min): daytime -> OFF
        let (on_12, next_12) = scheduled_at(&s, day_start + 720 * 60, 720, 355, 120);
        assert!(!on_12, "night light must be OFF at noon in mid-latitude winter");
        assert_eq!(next_12, Some(day_start + i64::from(w_set) * 60));
    }

    #[test]
    fn test_solar_polar_day_and_polar_night() {
        let day_start = 1_700_000_000_i64;
        // Svalbard (78.22 N, 15.65 E, UTC+2/+1)
        assert_eq!(solar_sunrise_sunset(78.22, 15.65, 172, 120), SolarWindow::PolarDay);
        assert_eq!(solar_sunrise_sunset(78.22, 15.65, 355, 60), SolarWindow::PolarNight);
        // Exact poles (+90 / -90) must never produce NaN or panic
        assert_eq!(solar_sunrise_sunset(90.0, 0.0, 172, 0), SolarWindow::PolarDay);
        assert_eq!(solar_sunrise_sunset(90.0, 0.0, 355, 0), SolarWindow::PolarNight);
        assert_eq!(solar_sunrise_sunset(-90.0, 0.0, 172, 0), SolarWindow::PolarNight);
        assert_eq!(solar_sunrise_sunset(-90.0, 0.0, 355, 0), SolarWindow::PolarDay);

        let s = settings_for_sunset(Some("78.22"), Some("15.65"));
        let (on_summer, nxt_summer) = scheduled_at(&s, day_start + 720 * 60, 720, 172, 120);
        assert!(!on_summer, "polar day keeps night light OFF");
        assert_eq!(nxt_summer, Some(day_start + 86_400));

        let (on_winter, nxt_winter) = scheduled_at(&s, day_start + 720 * 60, 720, 355, 60);
        assert!(on_winter, "polar night keeps night light ON");
        assert_eq!(nxt_winter, Some(day_start + 86_400));
    }

    #[test]
    fn test_sunset_invalid_or_zero_coords_fall_back_to_fixed_hours() {
        let day_start = 1_700_000_000_i64;
        for (la, lo) in [
            (None, None),
            (Some("0.0"), Some("0.0")),
            (Some("95.0"), Some("30.0")),
            (Some("50.0"), Some("200.0")),
        ] {
            let s = settings_for_sunset(la, lo);
            // Fixed hours 21:00 -> 07:00: at 17:00 (1020 min) must be OFF, next at 21:00 (1260 min)
            let (on, nxt) = scheduled_at(&s, day_start + 1020 * 60, 1020, 355, 120);
            assert!(!on, "unset/invalid coords ({la:?}, {lo:?}) must fall back to 21:00..07:00");
            assert_eq!(nxt, Some(day_start + 1260 * 60));
        }
    }
}
