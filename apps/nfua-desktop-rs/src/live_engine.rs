//! NFUA Live Wallpapers Phase 2 Engine:
//! - Built-in zero-dep procedural 4K scenes (`aurora-silk` with its Northern Lights curtains,
//!   `polyhedra`, the anime scenes `midnight-rain` / `sakura-night` / `twilight-comets`, and the
//!   legacy `starfield`): integer math on a persistent worker pool, cached backdrops, and
//!   dirty-band / dirty-rect incremental frames.
//! - Adaptive FPS guard that eases slow CPUs down to 10 FPS when a frame costs > 40 % of its slot.
//! - Hardware-decoded `mpv` video wallpaper controller (`video:/path/to/loop.mp4|.webm|.mkv`)
//!   with JSON IPC pause/resume + `SIGSTOP`/`SIGCONT` fallback + leak-proof RAII `Drop`.
//! - Battery/AC auto-pause helper (`/sys/class/power_supply/*/online`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

mod anime;
mod borealis;
mod palette;
mod polyhedra;
mod sky_catalog;
mod solar_system;
mod wave6;
pub use anime::{MidnightRainEngine, SakuraNightEngine, TwilightCometsEngine};
pub use borealis::BorealisEngine;
pub use palette::LiveColor;
pub use polyhedra::PolyhedraEngine;
pub use solar_system::SolarSystemEngine;
pub use wave6::{
    BioluminescentEngine, ConstellationEngine, CozyEmbersEngine, DigitalRainEngine, SynthwaveGridEngine,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveScene {
    Off,
    HueShift,
    AuroraSilk,
    /// Legacy scene: still parsed and rendered, no longer offered in the Personalization UI.
    Starfield,
    Polyhedra,
    MidnightRain,
    SakuraNight,
    TwilightComets,
    CozyEmbers,
    SynthwaveGrid,
    Bioluminescent,
    DigitalRain,
    Constellation,
    SolarSystem,
    Video(PathBuf),
}

impl LiveScene {
    pub fn parse(spec: &str, hue_shift_legacy: &str) -> Self {
        let s = spec.trim();
        if let Some(vpath) = s.strip_prefix("video:") {
            let p = vpath.trim();
            if !p.is_empty() {
                return LiveScene::Video(PathBuf::from(p));
            }
        }
        match s.to_lowercase().as_str() {
            "aurora-silk" | "aurora" => LiveScene::AuroraSilk,
            "starfield" | "stars" => LiveScene::Starfield,
            "polyhedra" | "kepler" | "geometry" => LiveScene::Polyhedra,
            "midnight-rain" | "rain" => LiveScene::MidnightRain,
            "sakura-night" | "sakura" => LiveScene::SakuraNight,
            "twilight-comets" | "comets" => LiveScene::TwilightComets,
            "cozy-embers" | "embers" | "fireplace" => LiveScene::CozyEmbers,
            "synthwave-grid" | "synthwave" | "retrowave" => LiveScene::SynthwaveGrid,
            "bioluminescent" | "bio" | "deep-sea" => LiveScene::Bioluminescent,
            "digital-rain" | "cipher-rain" => LiveScene::DigitalRain,
            "constellation" | "constellations" | "nexus" => LiveScene::Constellation,
            "solar-system" | "solar" | "planets" => LiveScene::SolarSystem,
            "hue-shift" | "hue" => LiveScene::HueShift,
            "off" | "" => {
                if hue_shift_legacy != "off" && !hue_shift_legacy.is_empty() {
                    LiveScene::HueShift
                } else {
                    LiveScene::Off
                }
            }
            _ => LiveScene::Off,
        }
    }

    pub fn label(&self) -> String {
        match self {
            LiveScene::Off => "off".into(),
            LiveScene::HueShift => "hue-shift".into(),
            LiveScene::AuroraSilk => "aurora-silk".into(),
            LiveScene::Starfield => "starfield".into(),
            LiveScene::Polyhedra => "polyhedra".into(),
            LiveScene::MidnightRain => "midnight-rain".into(),
            LiveScene::SakuraNight => "sakura-night".into(),
            LiveScene::TwilightComets => "twilight-comets".into(),
            LiveScene::CozyEmbers => "cozy-embers".into(),
            LiveScene::SynthwaveGrid => "synthwave-grid".into(),
            LiveScene::Bioluminescent => "bioluminescent".into(),
            LiveScene::DigitalRain => "digital-rain".into(),
            LiveScene::Constellation => "constellation".into(),
            LiveScene::SolarSystem => "solar-system".into(),
            LiveScene::Video(p) => format!("video:{}", p.display()),
        }
    }

    /// A built-in scene rendered frame by frame by [`LiveEngines`] (not off, hue shift or video).
    pub fn is_procedural(&self) -> bool {
        matches!(
            self,
            LiveScene::AuroraSilk
                | LiveScene::Starfield
                | LiveScene::Polyhedra
                | LiveScene::MidnightRain
                | LiveScene::SakuraNight
                | LiveScene::TwilightComets
                | LiveScene::CozyEmbers
                | LiveScene::SynthwaveGrid
                | LiveScene::Bioluminescent
                | LiveScene::DigitalRain
                | LiveScene::Constellation
                | LiveScene::SolarSystem
        )
    }
}

/// Every procedural scene engine, so the shell carries one handle and one colour setter.
#[derive(Default)]
pub struct LiveEngines {
    pub aurora: AuroraEngine,
    pub starfield: StarfieldEngine,
    pub polyhedra: PolyhedraEngine,
    pub rain: MidnightRainEngine,
    pub sakura: SakuraNightEngine,
    pub comets: TwilightCometsEngine,
    pub cozy_embers: CozyEmbersEngine,
    pub synthwave_grid: SynthwaveGridEngine,
    pub bioluminescent: BioluminescentEngine,
    pub digital_rain: DigitalRainEngine,
    pub constellation: ConstellationEngine,
    pub solar_system: SolarSystemEngine,
}

impl LiveEngines {
    pub fn new() -> Self {
        Self::default()
    }

    /// Hand the colour theme and the shell accent (`Follow Accent`) to every scene.
    pub fn set_color(&mut self, color: LiveColor, accent: [u8; 3]) {
        self.aurora.set_color(color, accent);
        self.starfield.set_color(color, accent);
        self.polyhedra.set_color(color, accent);
        self.rain.set_color(color, accent);
        self.sakura.set_color(color, accent);
        self.comets.set_color(color, accent);
        self.cozy_embers.set_color(color, accent);
        self.synthwave_grid.set_color(color, accent);
        self.bioluminescent.set_color(color, accent);
        self.digital_rain.set_color(color, accent);
        self.constellation.set_color(color, accent);
        self.solar_system.set_color(color, accent);
    }

    /// Toggle Keplerian orbit trajectory rings on the Solar System scene.
    pub fn set_solar_orbits(&mut self, show: bool) {
        self.solar_system.set_show_orbits(show);
    }

    /// Toggle the Main Asteroid Belt on the Solar System scene.
    pub fn set_solar_asteroids(&mut self, show: bool) {
        self.solar_system.set_show_asteroids(show);
    }

    /// Update normalized pointer coordinates (`x`, `y` in `0.0..=1.0`, default `(0.5, 0.5)`) and
    /// active state (`false` by default) for cursor-reactive scenes.
    #[allow(dead_code)]
    pub fn set_pointer(&mut self, x: f32, y: f32, active: bool) {
        self.cozy_embers.set_pointer(x, y, active);
        self.bioluminescent.set_pointer(x, y, active);
        self.constellation.set_pointer(x, y, active);
        self.solar_system.set_pointer(x, y, active);
    }

    /// Rotate the interactive 3D Solar System camera by `(dyaw, dpitch)` radians.
    pub fn adjust_solar_orbit(&mut self, dyaw: f32, dpitch: f32) {
        self.solar_system.adjust_orbit(dyaw, dpitch);
    }

    /// Reset the interactive 3D Solar System camera back to its default angle.
    pub fn reset_solar_orbit(&mut self) {
        self.solar_system.reset_orbit();
    }

    #[allow(dead_code)]
    pub fn solar_orbit(&self) -> (f32, f32) {
        self.solar_system.user_orbit()
    }

    /// Render a frame of `scene` (see each engine's `render_bgra_dirty`). Non-procedural scenes
    /// draw nothing and report `Full`.
    pub fn render_bgra_dirty(&mut self, scene: &LiveScene, dst: &mut [u8], w: u32, h: u32, phase: f32, incremental: bool) -> LiveDirty {
        match scene {
            LiveScene::AuroraSilk => self.aurora.render_bgra_dirty(dst, w, h, phase, incremental),
            LiveScene::Starfield => self.starfield.render_bgra_dirty(dst, w, h, phase, incremental),
            LiveScene::Polyhedra => self.polyhedra.render_bgra_dirty(dst, w, h, phase, incremental),
            LiveScene::MidnightRain => self.rain.render_bgra_dirty(dst, w, h, phase, incremental),
            LiveScene::SakuraNight => self.sakura.render_bgra_dirty(dst, w, h, phase, incremental),
            LiveScene::TwilightComets => self.comets.render_bgra_dirty(dst, w, h, phase, incremental),
            LiveScene::CozyEmbers => self.cozy_embers.render_bgra_dirty(dst, w, h, phase, incremental),
            LiveScene::SynthwaveGrid => self.synthwave_grid.render_bgra_dirty(dst, w, h, phase, incremental),
            LiveScene::Bioluminescent => self.bioluminescent.render_bgra_dirty(dst, w, h, phase, incremental),
            LiveScene::DigitalRain => self.digital_rain.render_bgra_dirty(dst, w, h, phase, incremental),
            LiveScene::Constellation => self.constellation.render_bgra_dirty(dst, w, h, phase, incremental),
            LiveScene::SolarSystem => self.solar_system.render_bgra_dirty(dst, w, h, phase, incremental),
            LiveScene::Off | LiveScene::HueShift | LiveScene::Video(_) => LiveDirty::Full,
        }
    }

    /// Render a full frame of `scene`; `false` (nothing drawn) when it is not procedural.
    pub fn render_bgra(&mut self, scene: &LiveScene, dst: &mut [u8], w: u32, h: u32, phase: f32) -> bool {
        match scene {
            LiveScene::AuroraSilk => self.aurora.render_bgra(dst, w, h, phase),
            LiveScene::Starfield => self.starfield.render_bgra(dst, w, h, phase),
            LiveScene::Polyhedra => self.polyhedra.render_bgra(dst, w, h, phase),
            LiveScene::MidnightRain => self.rain.render_bgra(dst, w, h, phase),
            LiveScene::SakuraNight => self.sakura.render_bgra(dst, w, h, phase),
            LiveScene::TwilightComets => self.comets.render_bgra(dst, w, h, phase),
            LiveScene::CozyEmbers => self.cozy_embers.render_bgra(dst, w, h, phase),
            LiveScene::SynthwaveGrid => self.synthwave_grid.render_bgra(dst, w, h, phase),
            LiveScene::Bioluminescent => self.bioluminescent.render_bgra(dst, w, h, phase),
            LiveScene::DigitalRain => self.digital_rain.render_bgra(dst, w, h, phase),
            LiveScene::Constellation => self.constellation.render_bgra(dst, w, h, phase),
            LiveScene::SolarSystem => self.solar_system.render_bgra(dst, w, h, phase),
            LiveScene::Off | LiveScene::HueShift | LiveScene::Video(_) => return false,
        }
        true
    }
}

/// Returns `true` when `entry_dir` is a system battery (laptop/UPS main battery),
/// excluding peripheral batteries (`scope == "Device"`, e.g. wireless mice `hidpp_battery_*`).
fn is_system_battery_dir(entry_dir: &Path) -> bool {
    let kind = fs::read_to_string(entry_dir.join("type")).unwrap_or_default();
    if kind.trim() != "Battery" {
        return false;
    }
    let scope = fs::read_to_string(entry_dir.join("scope")).unwrap_or_default();
    !scope.trim().eq_ignore_ascii_case("Device")
}

/// Returns `true` when `dir` contains at least one system battery (`type == "Battery"` and
/// `scope != "Device"`), so desktop PCs with wireless mice never spawn `nfua-bat-probe`.
fn has_system_battery_in(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    rd.flatten().any(|ent| is_system_battery_dir(&ent.path()))
}

/// Synchronous sysfs probe: returns `true` ONLY when the machine has a system battery that is
/// actively discharging (AC offline). Checks `Mains`/`USB` online first so AC-powered laptops
/// avoid unnecessary ACPI EC battery status transactions.
fn probe_on_battery_power_sync_in(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    let mut batteries: Vec<std::path::PathBuf> = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        let kind = fs::read_to_string(p.join("type"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if kind == "Mains" || kind == "USB" {
            if fs::read_to_string(p.join("online"))
                .unwrap_or_default()
                .trim()
                == "1"
            {
                return false;
            }
        } else if is_system_battery_dir(&p) {
            batteries.push(p);
        }
    }
    if batteries.is_empty() {
        return false;
    }
    for p in batteries {
        if fs::read_to_string(p.join("status"))
            .unwrap_or_default()
            .trim()
            .eq_ignore_ascii_case("Discharging")
        {
            return true;
        }
    }
    false
}

fn probe_on_battery_power_sync() -> bool {
    probe_on_battery_power_sync_in(Path::new("/sys/class/power_supply"))
}

/// Returns `true` ONLY when the machine has a battery that is actively discharging (AC offline).
/// Always returns `false` on desktop PCs without batteries or on AC power!
///
/// Non-blocking on the live-wallpaper render thread: reading `/sys/class/power_supply/BAT*/status`
/// enters uninterruptible kernel `D` state (`acpi_ec_transaction_unlocked` / `ec_guard`) for
/// `10–16 ms` whenever Linux's 1-second `acpi_battery` cache expires, causing a periodic 1 Hz
/// frame drop on laptops. We therefore serve the cached atomic boolean in ~1 ns and refresh
/// asynchronously on a tiny off-thread worker at most once every 3 seconds (zero persistent
/// background thread when idle).
pub fn is_on_battery_power() -> bool {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::OnceLock;

    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    static CACHED_ON_BATTERY: AtomicBool = AtomicBool::new(false);
    static LAST_PROBE_MS: AtomicU64 = AtomicU64::new(0);
    static PROBE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    static HAS_POWER_SUPPLY: OnceLock<bool> = OnceLock::new();

    if !*HAS_POWER_SUPPLY
        .get_or_init(|| has_system_battery_in(Path::new("/sys/class/power_supply")))
    {
        return false;
    }

    let now_ms = EPOCH
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64;
    let last = LAST_PROBE_MS.load(Ordering::Relaxed);
    if (last == 0 || now_ms.saturating_sub(last) >= 3_000)
        && PROBE_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        LAST_PROBE_MS.store(now_ms.max(1), Ordering::Relaxed);
        let spawned = std::thread::Builder::new()
            .name("nfua-bat-probe".into())
            .spawn(|| {
                let on_bat = probe_on_battery_power_sync();
                CACHED_ON_BATTERY.store(on_bat, Ordering::Relaxed);
                PROBE_IN_FLIGHT.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            PROBE_IN_FLIGHT.store(false, Ordering::Release);
        }
    }
    CACHED_ON_BATTERY.load(Ordering::Relaxed)
}

/// Returns `true` when `nfua-gamemode` runtime state file OR `nfua-sched`'s auto-game detector
/// reports a game / esports session is currently active.
pub fn is_game_mode_active() -> bool {
    let candidates = [
        nfua_common_rs::paths::runtime_dir().join("nfua-gamemode.json"),
        nfua_common_rs::paths::runtime_dir().join("nfua-gamemode").join("state.json"),
        nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::State)
            .join("nfua")
            .join("gamemode")
            .join("state.json"),
    ];
    for p in &candidates {
        if let Ok(txt) = fs::read_to_string(p) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                if v.get("active").and_then(|x| x.as_bool()) == Some(true)
                    || v.get("enabled").and_then(|x| x.as_bool()) == Some(true)
                    || v.get("on").and_then(|x| x.as_bool()) == Some(true)
                    || v.get("game_running").and_then(|x| x.as_bool()) == Some(true)
                {
                    return true;
                }
            }
        }
    }
    if !cfg!(test) && !nfua_common_rs::paths::in_test() {
        if let Ok(txt) = fs::read_to_string("/run/nfua-sched-pub/state") {
            for line in txt.lines() {
                if let Some(rest) = line.strip_prefix("games=") {
                    if rest.trim().parse::<u32>().unwrap_or(0) > 0 {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Minimum interval between off-thread fallback logind `LockedHint` probes when no
/// [`LockWatchGuard`] listener is running in this process.
const LOGIND_LOCK_TTL: Duration = Duration::from_secs(2);

static LOCKWATCH_ACTIVE_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// RAII guard owning the background [`nfua_common_rs::lockwatch::LockWatchListener`].
/// While alive, [`is_session_locked_full`] reads the listener's signal-driven atomic state in
/// ~1 ns with zero D-Bus sockets opened on the live render thread.
pub struct LockWatchGuard {
    _listener: nfua_common_rs::lockwatch::LockWatchListener,
}

impl Drop for LockWatchGuard {
    fn drop(&mut self) {
        LOCKWATCH_ACTIVE_COUNT.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Start the process-wide background [`nfua_common_rs::lockwatch::LockWatchListener`].
pub fn start_lockwatch() -> LockWatchGuard {
    let listener = nfua_common_rs::lockwatch::LockWatchListener::spawn(
        nfua_common_rs::lockwatch::LockWatchConfig::default(),
        |_ev| {},
    );
    LOCKWATCH_ACTIVE_COUNT.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    LockWatchGuard { _listener: listener }
}

/// Non-blocking logind `LockedHint` check.
///
/// - When [`start_lockwatch`] is active, reads `nfua_common_rs::lockwatch::is_session_locked_fast()`
///   directly (~1 ns, zero D-Bus I/O, zero thread spawns).
/// - Otherwise (standalone screensaver / direct callers), serves a cached `AtomicBool` and refreshes
///   asynchronously on an off-thread `nfua-lock-probe` at most once every [`LOGIND_LOCK_TTL`] so
///   the live render thread NEVER opens a synchronous D-Bus socket.
fn logind_locked_cached() -> bool {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    if nfua_common_rs::lockwatch::is_session_locked_fast() {
        return true;
    }
    if LOCKWATCH_ACTIVE_COUNT.load(Ordering::Acquire) > 0 {
        return false;
    }

    static EPOCH: OnceLock<Instant> = OnceLock::new();
    static CACHED_LOCKED: AtomicBool = AtomicBool::new(false);
    static LAST_PROBE_MS: AtomicU64 = AtomicU64::new(0);
    static PROBE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

    let now_ms = EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64;
    let last = LAST_PROBE_MS.load(Ordering::Relaxed);
    if (last == 0 || now_ms.saturating_sub(last) >= LOGIND_LOCK_TTL.as_millis() as u64)
        && PROBE_IN_FLIGHT
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        LAST_PROBE_MS.store(now_ms.max(1), Ordering::Relaxed);
        let spawned = std::thread::Builder::new()
            .name("nfua-lock-probe".into())
            .spawn(|| {
                let locked = nfua_common_rs::lockwatch::is_session_locked();
                CACHED_LOCKED.store(locked, Ordering::Relaxed);
                PROBE_IN_FLIGHT.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            PROBE_IN_FLIGHT.store(false, Ordering::Release);
        }
    }
    CACHED_LOCKED.load(Ordering::Relaxed)
}

/// Returns `true` when `nfua-lockscreen` state.json or logind LockWatch reports session locked.
fn pid_is_alive_non_zombie(pid: i64) -> bool {
    if pid <= 1 {
        return false;
    }
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(rp) = stat.rfind(')') else {
        return false;
    };
    let state = stat[rp + 1..].trim_start().as_bytes().first().copied();
    !matches!(state, None | Some(b'Z') | Some(b'X') | Some(b'x'))
}

pub fn is_session_locked_full() -> bool {
    use nfua_common_rs::lockwatch::{session_lock_state, LockCheckOptions};
    // Lock markers (and the test override) are a few stat calls: always checked live.
    let markers = LockCheckOptions {
        fail_closed: false,
        query_logind: false,
        ..LockCheckOptions::default()
    };
    if session_lock_state(&markers).is_locked() {
        return true;
    }
    let state_path = nfua_common_rs::paths::xdg_base(nfua_common_rs::paths::XdgKind::State)
        .join("nfua")
        .join("lockscreen")
        .join("state.json");
    if let Ok(txt) = fs::read_to_string(&state_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
            let says_locked = v.get("locked").and_then(|x| x.as_bool()) == Some(true)
                || v.get("locking").and_then(|x| x.as_bool()) == Some(true);
            if says_locked {
                let lp = v.get("locker_pid").and_then(|x| x.as_i64());
                let xp = v.get("xsecurelock_pid").and_then(|x| x.as_i64());
                // If PIDs are recorded, verify at least one is alive (ignores stale state.json after reboot/crash);
                // if neither PID field exists (minimal test fixture), honour the boolean.
                match (lp, xp) {
                    (None, None) => return true,
                    (a, b) => {
                        if a.is_some_and(pid_is_alive_non_zombie)
                            || b.is_some_and(pid_is_alive_non_zombie)
                        {
                            return true;
                        }
                    }
                }
            }
        }
    }
    logind_locked_cached()
}

// ---------------------------------------------------------------------------
// Persistent render worker pool (zero per-frame OS thread spawns)
// ---------------------------------------------------------------------------

type PoolJob = dyn Fn(usize) + Sync;

/// Lifetime-erased pointer to the job of the `run` call in flight. Only dereferenced by a worker
/// that claimed a part index, and `run` blocks until every claimed part reported back.
#[derive(Clone, Copy)]
struct JobPtr(*const PoolJob);
// SAFETY: the pointee is `Sync` and outlives every dereference (see `WorkerPool::run`).
unsafe impl Send for JobPtr {}

struct PoolState {
    generation: u64,
    job: Option<JobPtr>,
    parts: usize,
    next: usize,
    pending: usize,
    panicked: bool,
    shutdown: bool,
}

struct PoolShared {
    state: Mutex<PoolState>,
    work: Condvar,
    done: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Small fork-join pool: `helpers` parked threads (spawned lazily on the first parallel job, then
/// asleep on a condvar = 0 % CPU) plus the calling thread split the parts of each job.
pub struct WorkerPool {
    shared: Arc<PoolShared>,
    helpers: usize,
    /// Serialises `run` callers; holds the helper join handles (empty until first use).
    threads: Mutex<Option<Vec<JoinHandle<()>>>>,
}

impl WorkerPool {
    /// `workers` = total threads working on a job, the caller included.
    pub fn new(workers: usize) -> Self {
        Self {
            shared: Arc::new(PoolShared {
                state: Mutex::new(PoolState {
                    generation: 0,
                    job: None,
                    parts: 0,
                    next: 0,
                    pending: 0,
                    panicked: false,
                    shutdown: false,
                }),
                work: Condvar::new(),
                done: Condvar::new(),
            }),
            helpers: workers.max(1) - 1,
            threads: Mutex::new(None),
        }
    }

    /// Total threads (caller included) a job is split across.
    pub fn workers(&self) -> usize {
        self.helpers + 1
    }

    fn worker_loop(shared: Arc<PoolShared>, mut seen: u64) {
        let mut s = lock(&shared.state);
        loop {
            while !s.shutdown && (s.generation == seen || s.job.is_none()) {
                s = shared.work.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            if s.shutdown {
                return;
            }
            seen = s.generation;
            while let Some(job) = s.job.filter(|_| s.next < s.parts) {
                let idx = s.next;
                s.next += 1;
                drop(s);
                // SAFETY: `run` keeps the job alive until `pending` drops to 0, which needs this part.
                let r = catch_unwind(AssertUnwindSafe(|| unsafe { (*job.0)(idx) }));
                s = lock(&shared.state);
                if r.is_err() {
                    s.panicked = true;
                }
                s.pending -= 1;
                if s.pending == 0 {
                    shared.done.notify_all();
                }
            }
        }
    }

    /// Run `f(0..parts)` across the pool and return when every part finished.
    pub fn run(&self, parts: usize, f: &(dyn Fn(usize) + Sync)) {
        if parts == 0 {
            return;
        }
        let mut threads = lock(&self.threads);
        if parts == 1 || self.helpers == 0 {
            (0..parts).for_each(f);
            return;
        }
        if threads.is_none() {
            let start_gen = lock(&self.shared.state).generation;
            let mut v = Vec::with_capacity(self.helpers);
            for i in 0..self.helpers {
                let sh = Arc::clone(&self.shared);
                match std::thread::Builder::new()
                    .name(format!("live-render-{i}"))
                    .stack_size(256 * 1024)
                    .spawn(move || Self::worker_loop(sh, start_gen))
                {
                    Ok(h) => v.push(h),
                    Err(_) => break,
                }
            }
            *threads = Some(v);
        }
        if threads.as_ref().is_some_and(|v| v.is_empty()) {
            (0..parts).for_each(f);
            return;
        }
        // SAFETY: lifetime erasure only; this function does not return (nor unwind) before every
        // claimed part decremented `pending`, so no worker touches `f` after it goes out of scope.
        let job: &'static PoolJob = unsafe { std::mem::transmute::<&(dyn Fn(usize) + Sync), &'static PoolJob>(f) };
        {
            let mut s = lock(&self.shared.state);
            s.job = Some(JobPtr(job as *const PoolJob));
            s.parts = parts;
            s.next = 0;
            s.pending = parts;
            s.panicked = false;
            s.generation = s.generation.wrapping_add(1);
        }
        let wake_helpers = parts - 1;
        if wake_helpers < self.helpers {
            for _ in 0..wake_helpers {
                self.shared.work.notify_one();
            }
        } else {
            self.shared.work.notify_all();
        }
        let mut caller_panic = None;
        loop {
            let idx = {
                let mut s = lock(&self.shared.state);
                if s.next < s.parts {
                    s.next += 1;
                    Some(s.next - 1)
                } else {
                    None
                }
            };
            let Some(i) = idx else { break };
            if let Err(p) = catch_unwind(AssertUnwindSafe(|| f(i))) {
                caller_panic.get_or_insert(p);
            }
            lock(&self.shared.state).pending -= 1;
        }
        let mut s = lock(&self.shared.state);
        while s.pending > 0 {
            s = self.shared.done.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.job = None;
        let worker_panicked = s.panicked;
        drop(s);
        drop(threads);
        if let Some(p) = caller_panic {
            resume_unwind(p);
        }
        assert!(!worker_panicked, "live render worker panicked");
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        lock(&self.shared.state).shutdown = true;
        self.shared.work.notify_all();
        if let Some(v) = lock(&self.threads).take() {
            for h in v {
                let _ = h.join();
            }
        }
    }
}

/// Parse a sysfs CPU list (`"0-3,6,8-9"`) into CPU numbers.
fn parse_cpu_list(s: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for part in s.trim().split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                    if a <= b && b - a < 4096 {
                        out.extend(a..=b);
                    }
                }
            }
            None => {
                if let Ok(n) = part.parse() {
                    out.push(n);
                }
            }
        }
    }
    out
}

/// Number of distinct physical cores (`(physical_package_id, core_id)` pairs) among the online
/// CPUs under `cpu_root` (normally `/sys/devices/system/cpu`). `None` when topology is unreadable.
fn physical_cores_in(cpu_root: &Path) -> Option<usize> {
    let cpus = match fs::read_to_string(cpu_root.join("online")) {
        Ok(s) => parse_cpu_list(&s),
        Err(_) => fs::read_dir(cpu_root)
            .ok()?
            .flatten()
            .filter_map(|e| e.file_name().to_str()?.strip_prefix("cpu")?.parse::<usize>().ok())
            .collect(),
    };
    let mut cores = std::collections::HashSet::new();
    for cpu in cpus {
        let topo = cpu_root.join(format!("cpu{cpu}")).join("topology");
        let read = |f: &str| fs::read_to_string(topo.join(f)).ok()?.trim().parse::<i64>().ok();
        if let (Some(pkg), Some(core)) = (read("physical_package_id"), read("core_id")) {
            cores.insert((pkg, core));
        }
    }
    (!cores.is_empty()).then_some(cores.len())
}

/// Live wallpaper worker count: one per *physical* core (Hyper-Threading siblings share one core's
/// ALUs, so a 2-core / 4-thread laptop gains nothing from 4 render threads but pays the
/// contention), never more than the CPUs this process may run on, clamped to `1..=8`.
pub fn live_worker_count() -> usize {
    let logical = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let physical = physical_cores_in(Path::new("/sys/devices/system/cpu")).unwrap_or(logical);
    physical.min(logical).clamp(1, 8)
}

/// Process-wide live wallpaper pool: [`live_worker_count`] workers.
pub fn live_pool() -> &'static WorkerPool {
    static POOL: OnceLock<WorkerPool> = OnceLock::new();
    POOL.get_or_init(|| WorkerPool::new(live_worker_count()))
}

/// Split `dst` (rows of `stride` bytes) into disjoint row slices for the sorted, non-overlapping
/// `ranges` (`[y0, y1)`), each wrapped for hand-off to one pool part.
fn split_rows<'a>(dst: &'a mut [u8], stride: usize, ranges: &[(usize, usize)]) -> Vec<Mutex<(usize, usize, &'a mut [u8])>> {
    let mut out = Vec::with_capacity(ranges.len());
    let mut rest = dst;
    let mut at = 0usize;
    for &(y0, y1) in ranges {
        if y1 <= y0 {
            continue;
        }
        let (_, tail) = std::mem::take(&mut rest).split_at_mut((y0 - at) * stride);
        let (chunk, tail) = tail.split_at_mut((y1 - y0) * stride);
        rest = tail;
        at = y1;
        out.push(Mutex::new((y0, y1, chunk)));
    }
    out
}

/// View a BGRA row as packed little-endian `u32` pixels (`0xAARRGGBB`) when it is 4-byte aligned.
fn row_px(row: &mut [u8]) -> Option<&mut [u32]> {
    // SAFETY: every bit pattern is a valid `u32`; prefix/suffix checked empty.
    let (pre, mid, suf) = unsafe { row.align_to_mut::<u32>() };
    (pre.is_empty() && suf.is_empty()).then_some(mid)
}

/// Run `fill(row_pixels)` on a BGRA row, through a scratch line when the row is unaligned.
fn with_row_px(row: &mut [u8], scratch: &mut Vec<u32>, fill: impl FnOnce(&mut [u32])) {
    if let Some(px) = row_px(row) {
        fill(px);
        return;
    }
    scratch.clear();
    scratch.resize(row.len() / 4, 0);
    fill(scratch);
    for (d, s) in row.as_chunks_mut::<4>().0.iter_mut().zip(scratch.iter()) {
        d.copy_from_slice(&s.to_le_bytes());
    }
}

fn fill_row(row: &mut [u8], px: u32) {
    if let Some(p) = row_px(row) {
        p.fill(px);
    } else {
        let b = px.to_le_bytes();
        for d in row.as_chunks_mut::<4>().0 {
            d.copy_from_slice(&b);
        }
    }
}

/// Pack non-negative Q8 channels into one `0xFFRRGGBB` pixel (single u32 store, no per-byte writes).
#[inline(always)]
fn pack_q8(r: i32, g: i32, b: i32) -> u32 {
    let c = |v: i32| (((v + 128) >> 8).clamp(0, 255)) as u32;
    0xFF00_0000 | (c(r) << 16) | (c(g) << 8) | c(b)
}

// ---------------------------------------------------------------------------
// Dirty regions + row-indexed icon overlay compositing
// ---------------------------------------------------------------------------

/// Half-open pixel rectangle `[x0, x1) × [y0, y1)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl DirtyRect {
    pub fn is_empty(&self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    fn near(&self, o: &DirtyRect, gap: i32) -> bool {
        self.x0 < o.x1 + gap && o.x0 < self.x1 + gap && self.y0 < o.y1 + gap && o.y0 < self.y1 + gap
    }

    fn union(&self, o: &DirtyRect) -> DirtyRect {
        DirtyRect {
            x0: self.x0.min(o.x0),
            y0: self.y0.min(o.y0),
            x1: self.x1.max(o.x1),
            y1: self.y1.max(o.y1),
        }
    }

    #[cfg(test)]
    fn area(&self) -> i64 {
        if self.is_empty() {
            0
        } else {
            i64::from(self.x1 - self.x0) * i64::from(self.y1 - self.y0)
        }
    }
}

/// Merge rectangles closer than `gap` px until no two overlap. `false` when it would not settle
/// within a few passes (the caller then repaints the whole frame).
pub fn merge_rects(rects: &mut Vec<DirtyRect>, gap: i32) -> bool {
    rects.retain(|r| !r.is_empty());
    for _ in 0..24 {
        let mut changed = false;
        let mut i = 0;
        while i < rects.len() {
            let mut j = i + 1;
            while j < rects.len() {
                if rects[i].near(&rects[j], gap) {
                    let r = rects.swap_remove(j);
                    rects[i] = rects[i].union(&r);
                    changed = true;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
        if !changed {
            return true;
        }
    }
    false
}

/// Upper bound of `XShmPutImage` requests per incremental frame.
pub const MAX_PRESENT_STRIPS: usize = 16;

/// Coalesce dirty rectangles into at most `max_rects` pairwise-disjoint upload rectangles whose
/// total area never exceeds `scr_w * scr_h` (never expanding sparse columns into overlapping
/// screen-wide strips).
///
/// Uses a `<= 64 × 48` tile grid and exact row-group dynamic programming (matching `polyhedra`),
/// ensuring each row stays within `max_rects` horizontal runs before DP planning, clipping each
/// resulting tile rectangle tightly to the input rectangles it overlaps, and collapsing cleanly to
/// a single bounding rectangle whenever coverage exceeds 75% of the screen.
pub fn coalesce_present_rects(
    rects: &[DirtyRect],
    scr_w: u32,
    scr_h: u32,
    max_rects: usize,
) -> Vec<DirtyRect> {
    let max_rects = max_rects.clamp(1, 64);
    let sw = i32::try_from(scr_w).unwrap_or(i32::MAX);
    let sh = i32::try_from(scr_h).unwrap_or(i32::MAX);
    if sw <= 0 || sh <= 0 {
        return Vec::new();
    }
    let live: Vec<DirtyRect> = rects
        .iter()
        .filter_map(|r| {
            let c = DirtyRect {
                x0: r.x0.clamp(0, sw),
                y0: r.y0.clamp(0, sh),
                x1: r.x1.clamp(0, sw),
                y1: r.y1.clamp(0, sh),
            };
            (!c.is_empty()).then_some(c)
        })
        .collect();
    if live.is_empty() {
        return Vec::new();
    }
    let bbox = live.iter().skip(1).fold(live[0], |acc, r| acc.union(r));
    if live.len() == 1 || max_rects == 1 {
        return vec![bbox];
    }
    let already_disjoint = live.len() <= max_rects && {
        let mut ok = true;
        'outer: for i in 0..live.len() {
            for j in i + 1..live.len() {
                let (a, b) = (live[i], live[j]);
                if a.x0 < b.x1 && b.x0 < a.x1 && a.y0 < b.y1 && b.y0 < a.y1 {
                    ok = false;
                    break 'outer;
                }
            }
        }
        ok
    };
    let scr_area = i64::from(sw) * i64::from(sh);
    if already_disjoint {
        let area: i64 = live
            .iter()
            .map(|r| i64::from(r.x1 - r.x0) * i64::from(r.y1 - r.y0))
            .sum();
        if area * 4 <= scr_area * 3 {
            return live;
        }
        return vec![bbox];
    }

    let bw = (bbox.x1 - bbox.x0).max(1) as u32;
    let bh = (bbox.y1 - bbox.y0).max(1) as u32;
    let tw = bw.div_ceil(64).max(1) as i32;
    let th = bh.div_ceil(48).max(1) as i32;
    let nx = (bw as usize).div_ceil(tw as usize).clamp(1, 64);
    let ny = (bh as usize).div_ceil(th as usize).clamp(1, 48);

    let mut masks = vec![0u64; ny];
    for &r in &live {
        let c0 = ((r.x0 - bbox.x0) / tw).clamp(0, nx as i32 - 1) as usize;
        let c1 = ((r.x1 - 1 - bbox.x0) / tw).clamp(c0 as i32, nx as i32 - 1) as usize;
        let r0 = ((r.y0 - bbox.y0) / th).clamp(0, ny as i32 - 1) as usize;
        let r1 = ((r.y1 - 1 - bbox.y0) / th).clamp(r0 as i32, ny as i32 - 1) as usize;
        let span_mask = if c1 - c0 + 1 >= 64 {
            u64::MAX
        } else {
            ((1u64 << (c1 - c0 + 1)) - 1) << c0
        };
        for m in &mut masks[r0..=r1] {
            *m |= span_mask;
        }
    }

    let count_runs = |m: u64| (m & !(m << 1)).count_ones() as usize;
    // Ensure every single row is individually split-feasible within `max_rects` runs by closing
    // the narrowest 0-gaps first.
    for m in &mut masks {
        while count_runs(*m) > max_rects {
            let mut best_gap = usize::MAX;
            let mut best_fill = 0u64;
            let mut cur = *m;
            let mut prev_end: Option<usize> = None;
            while cur != 0 {
                let c0 = cur.trailing_zeros() as usize;
                let run_len = (!(cur >> c0)).trailing_zeros().min(64 - c0 as u32) as usize;
                let c1 = c0 + run_len;
                if let Some(pe) = prev_end {
                    let gap = c0 - pe;
                    if gap < best_gap {
                        best_gap = gap;
                        best_fill = ((1u64 << gap) - 1) << pe;
                    }
                }
                prev_end = Some(c1);
                let clear_hi = if c1 >= 64 { u64::MAX } else { (1u64 << c1) - 1 };
                cur &= !clear_hi;
            }
            if best_fill == 0 {
                break;
            }
            *m |= best_fill;
        }
    }

    const NONE: u64 = u64::MAX;
    let stride = max_rects + 1;
    let mut best = vec![NONE; (ny + 1) * stride];
    let mut from = vec![0usize; (ny + 1) * stride];
    best[0] = 0;

    for j in 1..=ny {
        let mut m = 0u64;
        for i in (0..j).rev() {
            m |= masks[i];
            let n = count_runs(m);
            if n > max_rects {
                break;
            }
            let cost = if n == 0 {
                0
            } else {
                u64::from(m.count_ones()) * (j - i) as u64 * 16 + n as u64
            };
            for k in n..=max_rects {
                let b = best[i * stride + (k - n)];
                if b != NONE {
                    let cand = b + cost;
                    let slot = j * stride + k;
                    if cand < best[slot] {
                        best[slot] = cand;
                        from[slot] = i;
                    }
                }
            }
        }
    }

    let Some(mut k) = (0..=max_rects)
        .filter(|&k| best[ny * stride + k] != NONE)
        .min_by_key(|&k| (best[ny * stride + k], k))
    else {
        return vec![bbox];
    };

    let mut tiles = Vec::new();
    let mut j = ny;
    while j > 0 {
        let i = from[j * stride + k];
        let m = masks[i..j].iter().fold(0u64, |a, b| a | b);
        let ty0 = (bbox.y0 + i as i32 * th).min(bbox.y1);
        let ty1 = if j == ny { bbox.y1 } else { (bbox.y0 + j as i32 * th).min(bbox.y1) };
        let mut rest = m;
        while rest != 0 {
            let c0 = rest.trailing_zeros() as usize;
            let run_len = (!(rest >> c0)).trailing_zeros().min(64 - c0 as u32) as usize;
            let c1 = c0 + run_len;
            let clear_hi = if c1 >= 64 { u64::MAX } else { (1u64 << c1) - 1 };
            rest &= !clear_hi;
            let tx0 = (bbox.x0 + c0 as i32 * tw).min(bbox.x1);
            let tx1 = if c1 >= nx { bbox.x1 } else { (bbox.x0 + c1 as i32 * tw).min(bbox.x1) };
            let t = DirtyRect { x0: tx0, y0: ty0, x1: tx1, y1: ty1 };
            // Tight-clip `t` to the intersection bbox of all input rects inside `t` (preserves
            // exact disjointness since each tight rect is a subset of its disjoint tile rect).
            let mut tight: Option<DirtyRect> = None;
            for &r in &live {
                let ix0 = t.x0.max(r.x0);
                let iy0 = t.y0.max(r.y0);
                let ix1 = t.x1.min(r.x1);
                let iy1 = t.y1.min(r.y1);
                if ix1 > ix0 && iy1 > iy0 {
                    let inter = DirtyRect { x0: ix0, y0: iy0, x1: ix1, y1: iy1 };
                    tight = Some(match tight {
                        Some(cur) => cur.union(&inter),
                        None => inter,
                    });
                }
            }
            if let Some(tr) = tight.filter(|r| !r.is_empty()) {
                tiles.push(tr);
            }
        }
        k -= count_runs(m);
        j = i;
    }
    tiles.reverse();
    if tiles.is_empty() {
        return Vec::new();
    }
    let area: i64 = tiles
        .iter()
        .map(|r| i64::from(r.x1 - r.x0) * i64::from(r.y1 - r.y0))
        .sum();
    if tiles.len() > max_rects || area * 4 > scr_area * 3 {
        vec![bbox]
    } else {
        tiles
    }
}

/// Coalesce dirty rectangles into at most `max_strips` disjoint upload rectangles bounded to
/// `scr_h` (inferring screen width from input extents; prefer [`coalesce_present_rects`] when
/// `scr_w` is known).
#[allow(dead_code)]
pub fn coalesce_present_strips(rects: &[DirtyRect], scr_h: u32, max_strips: usize) -> Vec<DirtyRect> {
    let scr_w = rects
        .iter()
        .filter(|r| !r.is_empty())
        .map(|r| r.x1.max(0) as u32)
        .max()
        .unwrap_or(0)
        .max(1);
    coalesce_present_rects(rects, scr_w, scr_h, max_strips)
}

/// What a live render changed and must be re-composited / uploaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveDirty {
    /// Every pixel was redrawn.
    Full,
    /// Only rows `[y0, y1)` changed (full width).
    Band { y0: u32, y1: u32 },
    /// Only these non-overlapping rectangles changed.
    Rects(Vec<DirtyRect>),
}

/// One premultiplied desktop-overlay pixel at byte offset `off` of the BGRA surface:
/// `dst = fg + dst * inv_a / 255`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayPx {
    pub off: u32,
    pub pb: u8,
    pub pg: u8,
    pub pr: u8,
    pub inv_a: u8,
}

#[inline]
fn blend_overlay_px(dst: &mut [u8], p: &OverlayPx) {
    let o = p.off as usize;
    if o + 3 >= dst.len() {
        return;
    }
    if p.inv_a == 0 {
        dst[o] = p.pb;
        dst[o + 1] = p.pg;
        dst[o + 2] = p.pr;
    } else {
        let ia = p.inv_a as u32;
        dst[o] = p.pb.saturating_add(((dst[o] as u32 * ia + 127) / 255) as u8);
        dst[o + 1] = p.pg.saturating_add(((dst[o + 1] as u32 * ia + 127) / 255) as u8);
        dst[o + 2] = p.pr.saturating_add(((dst[o + 2] as u32 * ia + 127) / 255) as u8);
    }
    dst[o + 3] = 255;
}

/// Composite every overlay pixel.
pub fn composite_overlay_all(dst: &mut [u8], px: &[OverlayPx]) {
    for p in px {
        blend_overlay_px(dst, p);
    }
}

/// `row_start[y]` = index of the first pixel (sorted by `off`) on row `y` or later; `len = h + 1`.
pub fn build_overlay_row_index(px: &[OverlayPx], stride: usize, h: usize) -> Vec<u32> {
    let mut idx = Vec::with_capacity(h + 1);
    let mut i = 0usize;
    for y in 0..=h {
        let row_off = y * stride;
        while i < px.len() && (px[i].off as usize) < row_off {
            i += 1;
        }
        idx.push(i as u32);
    }
    idx
}

/// Composite only the overlay pixels on rows `[y0, y1)`.
pub fn composite_overlay_rows(dst: &mut [u8], px: &[OverlayPx], row_index: &[u32], y0: usize, y1: usize) {
    let last = row_index.len().saturating_sub(1);
    let (a, b) = (y0.min(last), y1.min(last));
    if a >= b {
        return;
    }
    for p in &px[row_index[a] as usize..row_index[b] as usize] {
        blend_overlay_px(dst, p);
    }
}

/// Composite only the overlay pixels inside `r` (already clipped to the surface).
pub fn composite_overlay_rect(dst: &mut [u8], px: &[OverlayPx], row_index: &[u32], stride: usize, r: DirtyRect) {
    if r.is_empty() || r.y0 < 0 || r.x0 < 0 {
        return;
    }
    let last = row_index.len().saturating_sub(1);
    for y in (r.y0 as usize)..(r.y1 as usize).min(last) {
        let row = &px[row_index[y] as usize..row_index[y + 1] as usize];
        let lo = (y * stride + r.x0 as usize * 4) as u32;
        let hi = (y * stride + r.x1 as usize * 4) as u32;
        let start = row.partition_point(|p| p.off < lo);
        for p in row[start..].iter().take_while(|p| p.off < hi) {
            blend_overlay_px(dst, p);
        }
    }
}

// ---------------------------------------------------------------------------
// Adaptive FPS guard (keeps slow CPUs cool and responsive)
// ---------------------------------------------------------------------------

/// Smoothed frame-cost tracker: when render + present costs more than 40 % of the frame
/// interval it eases the effective FPS down (never below `FLOOR_FPS`), and back up when it drops.
#[derive(Debug, Clone)]
pub struct AdaptiveFps {
    ema_ms: f32,
    eff_fps: f32,
    samples: u32,
}

impl AdaptiveFps {
    pub const FLOOR_FPS: f32 = 10.0;
    pub const BUDGET: f32 = 0.40;

    pub fn new() -> Self {
        Self {
            ema_ms: 0.0,
            eff_fps: 0.0,
            samples: 0,
        }
    }

    /// Forget history (scene switch, resume after pause).
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Feed one measured frame cost (ms) at the configured `base_fps`.
    pub fn record(&mut self, frame_ms: f32, base_fps: u32) {
        let base = base_fps.max(1) as f32;
        if self.eff_fps <= 0.0 || self.eff_fps > base {
            self.eff_fps = base;
        }
        let ms = frame_ms.max(0.0);
        self.ema_ms = if self.samples == 0 { ms } else { self.ema_ms + (ms - self.ema_ms) * 0.15 };
        self.samples = self.samples.saturating_add(1);
        let floor = Self::FLOOR_FPS.min(base);
        // High-refresh selections (> 60 FPS, e.g. 120/144/160 Hz) explicitly opt into high frame
        // pacing: use an 85% budget so 4K high-refresh desktops aren't crushed down to ~20 FPS
        // while default <= 60 FPS keeps the conservative 40% potato-CPU budget.
        let budget = if base_fps > 60 { 0.85 } else { Self::BUDGET };
        let target = if self.ema_ms > 0.0 {
            (budget * 1000.0 / self.ema_ms).clamp(floor, base)
        } else {
            base
        };
        // Back off quickly, recover gently (no visible FPS pumping).
        let k = if target < self.eff_fps { 0.25 } else { 0.06 };
        self.eff_fps = (self.eff_fps + (target - self.eff_fps) * k).clamp(floor, base);
    }

    /// Effective FPS to schedule at for the configured `base_fps`.
    pub fn fps(&self, base_fps: u32) -> u32 {
        let base = base_fps.max(1);
        if self.eff_fps <= 0.0 {
            return base;
        }
        (self.eff_fps.round() as u32).clamp(1, base)
    }
}

impl Default for AdaptiveFps {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Procedural Scene 1: `aurora-silk` (8×4 subgrid + bilinear, ribbon-band dirty upload)
// ---------------------------------------------------------------------------

/// Screens at least this tall render the aurora on the coarse 8×4 subgrid (thinnest ribbon
/// h/13 ≥ 55 px: max error 1-2 levels vs the exact render); smaller ones, where a ribbon is only
/// 24-46 px and the falloff's curvature over 8 px would show, keep the fine 4×2 subgrid.
const AURORA_COARSE_MIN_H: u32 = 720;

/// Q8 sky gradient of the aurora: top colour + top→bottom delta (8-bit levels).
type SkyGrad = ([i32; 3], [i32; 3]);

/// The signature dusk sky: `#060913` at the top → `#10152f` at the bottom.
const AURORA_SKY: SkyGrad = ([6, 9, 19], [10, 12, 28]);
/// Signature ribbons: dark cyan, deep indigo, warm gold (the gold one shimmers).
const AURORA_RIBBONS: [[i32; 3]; 3] = [[24, 168, 212], [78, 62, 210], [225, 155, 28]];

pub struct AuroraEngine {
    size: (u32, u32),
    /// Packed backdrop colour of each row (the gradient is constant along a row).
    bg_rows: Vec<u32>,
    /// Ribbon rows `[y0, y1)` of the frame the surface holds.
    prev_band: Option<(usize, usize)>,
    color: LiveColor,
    accent: [u8; 3],
    /// Sky gradient `bg_rows` was built from.
    sky: SkyGrad,
    /// Physically based curtains of the Northern Lights theme.
    borealis: BorealisEngine,
    /// The surface holds a Northern Lights frame (switching either way forces a full frame).
    last_borealis: bool,
}

impl Default for AuroraEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl AuroraEngine {
    pub fn new() -> Self {
        Self {
            size: (0, 0),
            bg_rows: Vec::new(),
            prev_band: None,
            color: LiveColor::Default,
            accent: [0, 120, 215],
            sky: AURORA_SKY,
            borealis: BorealisEngine::new(),
            last_borealis: false,
        }
    }

    /// Select the colour theme (`wallpaper.live_color`) and the shell accent it may follow.
    /// Northern Lights (`Borealis`) renders physically based curtains instead of the silk; the
    /// switch either way makes the next frame a full one.
    pub fn set_color(&mut self, color: LiveColor, accent: [u8; 3]) {
        self.color = color;
        self.accent = accent;
    }

    /// Ribbon colours of this frame (peak RGB each ribbon adds), one small vector per frame.
    fn ribbons(color: LiveColor, accent: [u8; 3], phase: f32) -> [[i32; 3]; 3] {
        let q = |c: palette::Rgb| c.map(|v| v.round().clamp(0.0, 255.0) as i32);
        match color {
            LiveColor::Default => AURORA_RIBBONS,
            LiveColor::HueShift => {
                let m = palette::hue_matrix(-palette::hue_shift_deg(phase));
                AURORA_RIBBONS.map(|c| q(palette::apply(&m, c.map(|v| v as f32))))
            }
            _ => {
                let t = palette::tones(color, accent, phase).expect("themed");
                [q(palette::scale(t.glow, 0.82)), q(palette::scale(t.second, 0.72)), q(t.core)]
            }
        }
    }

    fn bg_q8(sky: &SkyGrad, y: i32, ih: i32) -> (i32, i32, i32) {
        let (a, d) = sky;
        (
            (a[0] * 256) + ((y * d[0] * 256) / ih),
            (a[1] * 256) + ((y * d[1] * 256) / ih),
            (a[2] * 256) + ((y * d[2] * 256) / ih),
        )
    }

    fn ensure_size(&mut self, w: u32, h: u32) {
        let sky = AURORA_SKY;
        if self.size == (w, h) && self.bg_rows.len() == h as usize && self.sky == sky {
            return;
        }
        self.size = (w, h);
        self.sky = sky;
        self.prev_band = None;
        let ih = h as i32;
        self.bg_rows = (0..ih)
            .map(|y| {
                let (r, g, b) = Self::bg_q8(&sky, y, ih);
                pack_q8(r, g, b)
            })
            .collect();
    }

    /// Render a full frame (flowing dark cyan / warm gold / deep indigo silk aurora) into BGRA32.
    pub fn render_bgra(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32) {
        let _ = self.render_bgra_dirty(dst, w, h, phase, false);
    }

    /// Render a frame. With `incremental` (the surface still holds this engine's previous frame,
    /// untouched apart from the same icon overlay) only rows of the previous ∪ current ribbon band
    /// are redrawn and returned as `LiveDirty::Band`; otherwise the whole frame (`Full`).
    ///
    /// Ribbons are evaluated on a subgrid and bilinearly interpolated: 8×4 (every 8th column,
    /// every 4th row) from 720 px tall, 4×2 below. The falloff is a smooth parabola except on a
    /// ribbon's centre line, and every cell a centre line crosses is evaluated exactly, so the
    /// only error left is the parabola's curvature over one cell. Max channel error vs the exact
    /// render: 1 level at 1080p / 4K, 2 at 720p / 768p (ribbons ≥ h/13: 55-166 px tall).
    pub fn render_bgra_dirty(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, incremental: bool) -> LiveDirty {
        let borealis = self.color == LiveColor::Borealis;
        if borealis != self.last_borealis {
            self.last_borealis = borealis;
            self.prev_band = None;
            self.borealis.invalidate();
        }
        if borealis {
            return self.borealis.render_bgra_dirty(dst, w, h, phase, incremental);
        }
        if h >= AURORA_COARSE_MIN_H {
            self.render_grid::<8, 4>(dst, w, h, phase, incremental)
        } else {
            self.render_grid::<4, 2>(dst, w, h, phase, incremental)
        }
    }

    /// The renderer on a `GX`×`GY` subgrid (powers of two: the blends below divide by them).
    fn render_grid<const GX: usize, const GY: usize>(
        &mut self,
        dst: &mut [u8],
        w: u32,
        h: u32,
        phase: f32,
        incremental: bool,
    ) -> LiveDirty {
        const { assert!(GX.is_power_of_two() && GY.is_power_of_two() && GX >= 2 && GY >= 2) };
        let iw = w as usize;
        let ih = h as usize;
        if iw == 0 || ih == 0 || dst.len() < iw * ih * 4 {
            return LiveDirty::Full;
        }
        self.ensure_size(w, h);
        let sky = self.sky;
        let [rb1, rb2, rb3] = Self::ribbons(self.color, self.accent, phase);
        let tau = std::f32::consts::TAU;
        let t1 = phase * (86.0 * tau / 1000.0);
        let t2 = phase * (57.0 * tau / 1000.0);
        let t3 = phase * (39.0 * tau / 1000.0);
        let dx_rad = tau / (iw as f32);
        let ih_f = ih as f32;
        let ih_i = ih as i32;

        // Exact per-column ribbon centre lines (Q8 subpixels); ribbons are *sampled* only on the
        // subgrid: every GX-th column (+ the last column) and every GY-th row.
        let n_grid = if iw == 1 { 1 } else { (iw - 1).div_ceil(GX) + 1 };
        let gx = |k: usize| (k * GX).min(iw - 1);
        let mut wave1 = vec![0i32; iw];
        let mut wave2 = vec![0i32; iw];
        let mut wave3 = vec![0i32; iw];
        let mut shimmer = vec![0i32; iw];
        for x in 0..iw {
            let xf = (x as f32) * dx_rad;
            let s1 = (xf + t1).sin();
            let s2 = (xf * 2.0 - t2).sin();
            let s3 = (xf * 3.0 + t3).sin();
            let sh = (xf * 2.0 + t1 * 2.0).sin();
            wave1[x] = ((0.46 * ih_f + 0.125 * s1 * ih_f + 0.0625 * s2 * ih_f) * 256.0).round() as i32;
            wave2[x] = ((0.56 * ih_f + 0.125 * s2 * ih_f - 0.0625 * s1 * ih_f) * 256.0).round() as i32;
            wave3[x] = ((0.64 * ih_f + 0.0625 * s3 * ih_f + 0.0625 * s1 * ih_f) * 256.0).round() as i32;
            shimmer[x] = (((sh + 1.0) * 256.0).round() as i32).clamp(0, 512);
        }

        let band_scale1_q8 = ((ih_i / 9).max(32)) << 8;
        let band_scale2_q8 = ((ih_i / 11).max(28)) << 8;
        let band_scale3_q8 = ((ih_i / 13).max(24)) << 8;
        // d < band_scale, so d * inv < 2^20: plain i32 math.
        let inv1_q20 = (1i32 << 20) / band_scale1_q8;
        let inv2_q20 = (1i32 << 20) / band_scale2_q8;
        let inv3_q20 = (1i32 << 20) / band_scale3_q8;

        let mut min_y = i32::MAX;
        let mut max_y = i32::MIN;
        for x in 0..iw {
            min_y = min_y
                .min((wave1[x] - band_scale1_q8) >> 8)
                .min((wave2[x] - band_scale2_q8) >> 8)
                .min((wave3[x] - band_scale3_q8) >> 8);
            max_y = max_y
                .max(((wave1[x] + band_scale1_q8) >> 8) + 1)
                .max(((wave2[x] + band_scale2_q8) >> 8) + 1)
                .max(((wave3[x] + band_scale3_q8) >> 8) + 1);
        }
        // Ribbon rows with a 2-row margin, starting on a sampled row (multiple of GY).
        let cur = {
            let a = ((min_y - 2).max(0) as usize / GY * GY).min(ih);
            let b = ((max_y + 3).max(0) as usize).min(ih);
            if a < b {
                (a, b)
            } else {
                (0, 0)
            }
        };

        type Q8 = (i32, i32, i32);
        // Ribbon state of one column: centre lines 1..3 + shimmer (packed for cache locality).
        let col = |x: usize| [wave1[x], wave2[x], wave3[x], shimmer[x]];
        let grid_cols: Vec<[i32; 4]> = (0..n_grid).map(|k| col(gx(k))).collect();
        let sample_col = |c: &[i32; 4], y_q8: i32, bg: Q8| -> Q8 {
            let (mut r, mut g, mut b) = bg;
            let d1 = (y_q8 - c[0]).abs();
            if d1 < band_scale1_q8 {
                let f = 4096 - ((d1 * inv1_q20) >> 8);
                let i1 = (f * f) >> 12; // 0..4096
                r += (i1 * rb1[0]) >> 4;
                g += (i1 * rb1[1]) >> 4;
                b += (i1 * rb1[2]) >> 4;
            }
            let d2 = (y_q8 - c[1]).abs();
            if d2 < band_scale2_q8 {
                let f = 4096 - ((d2 * inv2_q20) >> 8);
                let i2 = (f * f) >> 12;
                r += (i2 * rb2[0]) >> 4;
                g += (i2 * rb2[1]) >> 4;
                b += (i2 * rb2[2]) >> 4;
            }
            let d3 = (y_q8 - c[2]).abs();
            if d3 < band_scale3_q8 {
                let f = 4096 - ((d3 * inv3_q20) >> 8);
                let sq = (f * f) >> 12;
                let i3 = (sq * (160 + c[3])) >> 10;
                r += (i3 * rb3[0]) >> 4;
                g += (i3 * rb3[1]) >> 4;
                b += (i3 * rb3[2]) >> 4;
            }
            (r, g, b)
        };
        let sample = |x: usize, y_q8: i32, bg: Q8| sample_col(&col(x), y_q8, bg);
        let pack = |c: Q8| pack_q8(c.0, c.1, c.2);
        // The falloff is smooth everywhere except its peak on the centre line: a cell a centre line
        // crosses is evaluated exactly, everything else is interpolated. Per segment, row `y`
        // meets a centre line strictly inside it when `lo < y_q8 < hi` for one of the 3 ribbons.
        let seg_cross: Vec<[i32; 6]> = (0..n_grid.saturating_sub(1))
            .map(|k| {
                let (xa, xb) = (gx(k), gx(k + 1));
                let mm = |w: &[i32]| (w[xa].min(w[xb]), w[xa].max(w[xb]));
                let (a, b, c) = (mm(&wave1), mm(&wave2), mm(&wave3));
                [a.0, a.1, b.0, b.1, c.0, c.1]
            })
            .collect();
        let crosses_row = |k: usize, y_q8: i32| {
            let c = &seg_cross[k];
            (y_q8 > c[0] && y_q8 < c[1]) || (y_q8 > c[2] && y_q8 < c[3]) || (y_q8 > c[4] && y_q8 < c[5])
        };
        let centre_between = |c: &[i32; 4], lo_q8: i32, hi_q8: i32| {
            (c[0] > lo_q8 && c[0] < hi_q8) || (c[1] > lo_q8 && c[1] < hi_q8) || (c[2] > lo_q8 && c[2] < hi_q8)
        };

        let grid_samples = |y: usize, out: &mut Vec<Q8>| {
            let bg = Self::bg_q8(&sky, y as i32, ih_i);
            let y_q8 = (y as i32) << 8;
            out.clear();
            out.extend(grid_cols.iter().map(|c| sample_col(c, y_q8, bg)));
        };
        // Row `y = ys + t` (0 < t < GY) between the sampled rows `ys` and `ys + GY`:
        // Q8 linear blend per grid column, exact where a centre line lies inside the gap.
        let mid_samples = |ys: usize, t: usize, above: &[Q8], below: &[Q8], out: &mut Vec<Q8>| {
            let y = ys + t;
            let bg = Self::bg_q8(&sky, y as i32, ih_i);
            let y_q8 = (y as i32) << 8;
            let (lo_q8, hi_q8) = ((ys as i32) << 8, ((ys + GY) as i32) << 8);
            let (wt, wa, gy) = (t as i32, (GY - t) as i32, GY as i32);
            out.clear();
            out.extend(grid_cols.iter().zip(above.iter().zip(below)).map(|(c, (a, b))| {
                if centre_between(c, lo_q8, hi_q8) {
                    sample_col(c, y_q8, bg)
                } else {
                    // Non-negative sums: the division is a shift.
                    ((a.0 * wa + b.0 * wt) / gy, (a.1 * wa + b.1 * wt) / gy, (a.2 * wa + b.2 * wt) / gy)
                }
            }));
        };
        // Expand one row's grid samples to every column: packed u32 stores, linear in between.
        let expand = |y: usize, s: &[Q8], out: &mut [u32]| {
            let bg = Self::bg_q8(&sky, y as i32, ih_i);
            let y_q8 = (y as i32) << 8;
            // Full GX-px segments first (the hot loop), then the narrower tail segment.
            let full_segs = (iw - 1) / GX;
            for (k, (cell, (&a, &b))) in out.as_chunks_mut::<GX>().0.iter_mut().zip(s.iter().zip(&s[1..])).take(full_segs).enumerate() {
                if crosses_row(k, y_q8) {
                    let xa = k * GX;
                    cell[0] = pack(a);
                    for (i, px) in cell[1..].iter_mut().enumerate() {
                        *px = pack(sample(xa + 1 + i, y_q8, bg));
                    }
                } else if a == b {
                    cell.fill(pack(a));
                } else {
                    // Scaled accumulators: px i = a + (b - a) * i / GX, one add per channel per
                    // pixel (never negative: the values lie between a and b, so `/` is a shift).
                    let gxi = GX as i32;
                    let (dr, dg, db) = (b.0 - a.0, b.1 - a.1, b.2 - a.2);
                    let (mut r, mut g, mut bl) = (a.0 * gxi, a.1 * gxi, a.2 * gxi);
                    for px in cell.iter_mut() {
                        *px = pack_q8(r / gxi, g / gxi, bl / gxi);
                        r += dr;
                        g += dg;
                        bl += db;
                    }
                }
            }
            for k in full_segs..n_grid - 1 {
                let (xa, xb) = (gx(k), gx(k + 1));
                let (a, b) = (s[k], s[k + 1]);
                out[xa] = pack(a);
                if xb - xa <= 1 {
                    continue;
                }
                let inner = &mut out[xa + 1..xb];
                if crosses_row(k, y_q8) {
                    for (i, px) in inner.iter_mut().enumerate() {
                        *px = pack(sample(xa + 1 + i, y_q8, bg));
                    }
                } else {
                    let span = (xb - xa) as i32;
                    for (i, px) in inner.iter_mut().enumerate() {
                        let (t, u) = (i as i32 + 1, span - 1 - i as i32);
                        *px = pack_q8((a.0 * u + b.0 * t) / span, (a.1 * u + b.1 * t) / span, (a.2 * u + b.2 * t) / span);
                    }
                }
            }
            out[iw - 1] = pack(s[n_grid - 1]);
        };

        // Rows [y0, y1) of the ribbon band (y0 a multiple of GY). Every GY-th row is
        // sampled, the rows between are blended from the two sampled rows around them (the sampled
        // row past the chunk is computed, never stored). The last < GY rows of the screen,
        // with no sampled row below, are sampled row by row.
        let render_chunk = |y0: usize, y1: usize, chunk: &mut [u8]| {
            let stride = iw * 4;
            let mut s_prev = Vec::with_capacity(n_grid);
            let mut s_next = Vec::with_capacity(n_grid);
            let mut s_mid = Vec::with_capacity(n_grid);
            let mut scratch = Vec::new();
            let mut write = |y: usize, s: &[Q8]| {
                let row = &mut chunk[(y - y0) * stride..(y - y0 + 1) * stride];
                with_row_px(row, &mut scratch, |px| expand(y, s, px));
            };
            grid_samples(y0, &mut s_prev);
            write(y0, &s_prev);
            let mut ys = y0;
            while ys + 1 < y1 {
                let yn = ys + GY;
                if yn < ih {
                    grid_samples(yn, &mut s_next);
                    for t in 1..GY.min(y1 - ys) {
                        mid_samples(ys, t, &s_prev, &s_next, &mut s_mid);
                        write(ys + t, &s_mid);
                    }
                    if yn < y1 {
                        write(yn, &s_next);
                    }
                    std::mem::swap(&mut s_prev, &mut s_next);
                } else {
                    for y in ys + 1..y1 {
                        grid_samples(y, &mut s_mid);
                        write(y, &s_mid);
                    }
                }
                ys = yn;
            }
        };

        let full = !incremental || self.prev_band.is_none();
        let prev = self.prev_band.unwrap_or((0, 0));
        // Backdrop rows to (re)fill: everything outside the band on a full frame, otherwise only
        // the rows the previous band covered and the current one no longer does.
        let mut bg_ranges: Vec<(usize, usize)> = Vec::with_capacity(2);
        let (top, bot) = if full { ((0, cur.0), (cur.1, ih)) } else { (prev, prev) };
        let push_clip = |v: &mut Vec<(usize, usize)>, (a, b): (usize, usize), lo: usize, hi: usize| {
            let (a, b) = (a.max(lo), b.min(hi));
            if a < b {
                v.push((a, b));
            }
        };
        if cur.1 > cur.0 {
            push_clip(&mut bg_ranges, top, 0, cur.0);
            push_clip(&mut bg_ranges, bot, cur.1, ih);
        } else if full {
            bg_ranges.push((0, ih));
        } else {
            push_clip(&mut bg_ranges, prev, 0, ih);
        }

        // Split the ribbon band evenly (boundaries on sampled rows) across the pool's workers.
        let pool = live_pool();
        let band_rows = cur.1 - cur.0;
        let parts = if band_rows == 0 {
            0
        } else if ih < 256 {
            1
        } else {
            pool.workers().min(band_rows.div_ceil(16)).max(1)
        };
        let per = band_rows.div_ceil(parts.max(1)).div_ceil(GY) * GY;
        let mut ranges: Vec<(usize, usize, bool)> = bg_ranges.iter().map(|&(a, b)| (a, b, false)).collect();
        let mut y = cur.0;
        while y < cur.1 {
            let e = (y + per.max(GY)).min(cur.1);
            ranges.push((y, e, true));
            y = e;
        }
        ranges.sort_unstable_by_key(|r| r.0);
        let kinds: Vec<bool> = ranges.iter().map(|r| r.2).collect();
        let spans: Vec<(usize, usize)> = ranges.iter().map(|r| (r.0, r.1)).collect();
        let stride = iw * 4;
        let bg_rows = &self.bg_rows;
        let jobs = split_rows(&mut dst[..ih * stride], stride, &spans);
        let job = |i: usize| {
            let mut g = lock(&jobs[i]);
            let (y0, y1, ref mut chunk) = *g;
            if kinds[i] {
                render_chunk(y0, y1, chunk);
            } else {
                for (dy, row) in chunk.chunks_exact_mut(stride).enumerate() {
                    fill_row(row, bg_rows[y0 + dy]);
                }
            }
        };
        if ih < 256 {
            (0..jobs.len()).for_each(job);
        } else {
            pool.run(jobs.len(), &job);
        }
        drop(jobs);

        self.prev_band = Some(cur);
        if full {
            LiveDirty::Full
        } else {
            let (a, b) = if prev.1 > prev.0 && cur.1 > cur.0 {
                (prev.0.min(cur.0), prev.1.max(cur.1))
            } else if cur.1 > cur.0 {
                cur
            } else {
                prev
            };
            LiveDirty::Band { y0: a as u32, y1: b as u32 }
        }
    }
}

// ---------------------------------------------------------------------------
// Procedural Scene 2: `starfield` (Minimal Deep-Space Parallax Drift, dirty-rect incremental)
// ---------------------------------------------------------------------------

struct Star {
    x_norm: f32,
    y_norm: f32,
    speed: f32,
    radius: i32,
    rgb: (u8, u8, u8),
    /// Tint class (index into the four star tints) and layer dimming of `rgb`.
    class: u8,
    dim: f32,
}

/// Signature star tints: cool blue-white, warm white, cyan, soft gold.
const STAR_TINTS: [(u8, u8, u8); 4] = [(235, 244, 255), (255, 252, 240), (180, 220, 255), (255, 224, 170)];

pub struct StarfieldEngine {
    stars: Vec<Star>,
    size: (u32, u32),
    /// Packed backdrop colour of each row (the gradient is constant along a row).
    bg_rows: Vec<u32>,
    /// Star boxes of the frame the surface holds (one per star, clipped, maybe empty).
    prev_boxes: Vec<DirtyRect>,
    color: LiveColor,
    accent: [u8; 3],
}

impl Default for StarfieldEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl StarfieldEngine {
    pub fn new() -> Self {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next_u32 = || -> u32 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 32) as u32
        };
        let tints = STAR_TINTS;
        let mut stars = Vec::with_capacity(320);
        for i in 0..320 {
            let layer = i % 3;
            let x_norm = (next_u32() as f32) / (u32::MAX as f32);
            let y_norm = (next_u32() as f32) / (u32::MAX as f32);
            let speed = match layer {
                0 => 0.004,
                1 => 0.009,
                _ => 0.017,
            };
            let radius = match layer {
                0 => 1,
                1 => 2,
                _ => 3,
            };
            let class = (next_u32() as usize) % tints.len();
            let base = tints[class];
            let dim = match layer {
                0 => 0.55,
                1 => 0.80,
                _ => 1.0,
            };
            stars.push(Star {
                x_norm,
                y_norm,
                speed,
                radius,
                rgb: (
                    (base.0 as f32 * dim) as u8,
                    (base.1 as f32 * dim) as u8,
                    (base.2 as f32 * dim) as u8,
                ),
                class: class as u8,
                dim,
            });
        }
        Self {
            stars,
            size: (0, 0),
            bg_rows: Vec::new(),
            prev_boxes: Vec::new(),
            color: LiveColor::Default,
            accent: [0, 120, 215],
        }
    }

    /// Select the colour theme (`wallpaper.live_color`): the white stars take a faint wash of it,
    /// the cyan / gold ones become its glow / core colours; deep space stays as dark.
    pub fn set_color(&mut self, color: LiveColor, accent: [u8; 3]) {
        self.color = color;
        self.accent = accent;
    }

    /// The four star tints of this frame (`None` = the signature tints baked into `Star::rgb`).
    fn tints(&self, phase: f32) -> Option<[palette::Rgb; 4]> {
        let t = palette::tones(self.color, self.accent, phase)?;
        let white = |c: (u8, u8, u8)| palette::mix([c.0, c.1, c.2].map(f32::from), t.core, 0.22);
        Some([
            white(STAR_TINTS[0]),
            white(STAR_TINTS[1]),
            palette::mix(t.glow, [255.0; 3], 0.25),
            palette::mix(t.second, [255.0; 3], 0.3),
        ])
    }

    fn ensure_size(&mut self, w: u32, h: u32) {
        if self.size == (w, h) && self.bg_rows.len() == h as usize {
            return;
        }
        self.size = (w, h);
        self.prev_boxes.clear();
        let ih = h as usize;
        self.bg_rows = (0..ih)
            .map(|py| {
                let r = (5 + (py * 6) / ih) as u32;
                let g = (7 + (py * 8) / ih) as u32;
                let b = (14 + (py * 16) / ih) as u32;
                0xFF00_0000 | (r << 16) | (g << 8) | b
            })
            .collect();
    }

    fn star_center(st: &Star, w: u32, h: u32, phase: f32) -> (i32, i32) {
        let sx = ((st.x_norm + phase * st.speed).fract() * w as f32) as i32;
        let sy = (st.y_norm * h as f32) as i32;
        (sx, sy)
    }

    fn star_box(st: &Star, w: u32, h: u32, phase: f32) -> DirtyRect {
        let (sx, sy) = Self::star_center(st, w, h, phase);
        let r = st.radius;
        DirtyRect {
            x0: (sx - r).clamp(0, w as i32),
            y0: (sy - r).clamp(0, h as i32),
            x1: (sx + r + 1).clamp(0, w as i32),
            y1: (sy + r + 1).clamp(0, h as i32),
        }
    }

    /// Stamp every star (with its subtle 1-pixel halo) at `phase`.
    fn draw_stars(&self, dst: &mut [u8], w: u32, h: u32, phase: f32) {
        let iw = w as usize;
        let tints = self.tints(phase);
        for st in &self.stars {
            let rgb = match &tints {
                None => st.rgb,
                Some(t) => {
                    let c = t[st.class as usize].map(|v| (v * st.dim).clamp(0.0, 255.0) as u8);
                    (c[0], c[1], c[2])
                }
            };
            let (sx, sy) = Self::star_center(st, w, h, phase);
            let r = st.radius;
            for oy in -r..=r {
                let py = sy + oy;
                if py < 0 || py >= h as i32 {
                    continue;
                }
                for ox in -r..=r {
                    let px = sx + ox;
                    if px < 0 || px >= w as i32 {
                        continue;
                    }
                    let dist2 = ox * ox + oy * oy;
                    if dist2 > r * r {
                        continue;
                    }
                    let off = ((py as usize) * iw + (px as usize)) * 4;
                    let scale_num = if dist2 == 0 { 255u32 } else { 110u32 };
                    dst[off] = ((rgb.2 as u32 * scale_num) >> 8).max(dst[off] as u32) as u8;
                    dst[off + 1] = ((rgb.1 as u32 * scale_num) >> 8).max(dst[off + 1] as u32) as u8;
                    dst[off + 2] = ((rgb.0 as u32 * scale_num) >> 8).max(dst[off + 2] as u32) as u8;
                    dst[off + 3] = 255;
                }
            }
        }
    }

    /// Render a full frame into BGRA32.
    pub fn render_bgra(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32) {
        let _ = self.render_bgra_dirty(dst, w, h, phase, false);
    }

    /// Render a frame. With `incremental` (the surface still holds this engine's previous frame,
    /// untouched apart from the same icon overlay) only the previous and new star boxes are
    /// restored from the cached backdrop and redrawn, returned as non-overlapping
    /// `LiveDirty::Rects`; otherwise the whole frame (`Full`).
    pub fn render_bgra_dirty(&mut self, dst: &mut [u8], w: u32, h: u32, phase: f32, incremental: bool) -> LiveDirty {
        let iw = w as usize;
        let ih = h as usize;
        if iw == 0 || ih == 0 || dst.len() < iw * ih * 4 {
            return LiveDirty::Full;
        }
        self.ensure_size(w, h);
        let stride = iw * 4;
        let new_boxes: Vec<DirtyRect> = self.stars.iter().map(|s| Self::star_box(s, w, h, phase)).collect();

        let mut rects = Vec::new();
        let mut incremental = incremental && self.prev_boxes.len() == new_boxes.len();
        if incremental {
            rects.reserve(new_boxes.len() * 2);
            for (o, n) in self.prev_boxes.iter().zip(&new_boxes) {
                match (o.is_empty(), n.is_empty()) {
                    (false, false) if o.near(n, 1) => rects.push(o.union(n)),
                    _ => {
                        rects.push(*o);
                        rects.push(*n);
                    }
                }
            }
            incremental = merge_rects(&mut rects, 2);
        }

        if incremental {
            let bg = &self.bg_rows;
            for r in &rects {
                for y in r.y0 as usize..r.y1 as usize {
                    let row = &mut dst[y * stride + r.x0 as usize * 4..y * stride + r.x1 as usize * 4];
                    fill_row(row, bg[y]);
                }
            }
        } else {
            // Full backdrop restore from the cached gradient rows, split across the pool.
            let pool = live_pool();
            let parts = if ih < 256 { 1 } else { pool.workers() };
            let per = ih.div_ceil(parts);
            let spans: Vec<(usize, usize)> = (0..parts).map(|i| (i * per, ((i + 1) * per).min(ih))).collect();
            let bg = &self.bg_rows;
            let jobs = split_rows(&mut dst[..ih * stride], stride, &spans);
            let job = |i: usize| {
                let mut g = lock(&jobs[i]);
                let (y0, _, ref mut chunk) = *g;
                for (dy, row) in chunk.chunks_exact_mut(stride).enumerate() {
                    fill_row(row, bg[y0 + dy]);
                }
            };
            pool.run(jobs.len(), &job);
        }
        self.draw_stars(dst, w, h, phase);
        self.prev_boxes = new_boxes;
        if incremental {
            LiveDirty::Rects(rects)
        } else {
            LiveDirty::Full
        }
    }
}

// ---------------------------------------------------------------------------
// Hardware-Decoded `mpv` Video Wallpaper Controller (RAII Leak-Proof!)
// ---------------------------------------------------------------------------

pub struct MpvWallpaperGuard {
    child: Child,
    video_path: PathBuf,
    paused: bool,
}

const ALLOWED_VIDEO_EXTS: &[&str] = &["mp4", "webm", "mkv", "mov", "m4v", "avi", "ogv"];

fn is_allowed_video_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| ALLOWED_VIDEO_EXTS.iter().any(|a| e.eq_ignore_ascii_case(a)))
}

/// Validate a video wallpaper path before spawning `mpv`:
/// must exist, must NOT be a symlink, must be a regular file, must canonicalize to a regular
/// file, and must carry an allowlisted video file extension.
pub fn validate_mpv_video_path(video_path: &Path) -> Result<PathBuf, String> {
    let sm = fs::symlink_metadata(video_path)
        .map_err(|_| format!("video file not found: {}", video_path.display()))?;
    if sm.file_type().is_symlink() {
        return Err(format!("video path must not be a symlink: {}", video_path.display()));
    }
    if !sm.file_type().is_file() {
        return Err(format!("video path is not a regular file: {}", video_path.display()));
    }
    if !is_allowed_video_ext(video_path) {
        return Err(format!("unsupported video extension: {}", video_path.display()));
    }
    let canon = fs::canonicalize(video_path)
        .map_err(|e| format!("cannot canonicalize video path {}: {e}", video_path.display()))?;
    let cmeta = fs::symlink_metadata(&canon)
        .map_err(|e| format!("cannot stat canonical video path {}: {e}", canon.display()))?;
    if cmeta.file_type().is_symlink() || !cmeta.file_type().is_file() {
        return Err(format!("canonical video path is not a regular file: {}", canon.display()));
    }
    if !is_allowed_video_ext(&canon) {
        return Err(format!("unsupported canonical video extension: {}", canon.display()));
    }
    Ok(canon)
}

impl MpvWallpaperGuard {
    pub fn spawn(wid: u32, video_path: &Path, _runtime_dir: &Path) -> Result<Self, String> {
        let canon = validate_mpv_video_path(video_path)?;
        let child = Command::new("mpv")
            .args([
                &format!("--wid={wid}"),
                "--no-config",
                "--load-scripts=no",
                "--load-auto-profiles=no",
                "--loop-file=inf",
                "--no-audio",
                "--hwdec=auto-safe",
                "--framedrop=vo",
                "--panscan=1.0",
                "--really-quiet",
                "--no-terminal",
                "--no-osc",
                "--no-input-default-bindings",
                "--",
            ])
            .arg(&canon)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn mpv: {e}"))?;
        Ok(Self {
            child,
            video_path: video_path.to_path_buf(),
            paused: false,
        })
    }

    pub fn is_alive(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_none()
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn video_path(&self) -> &Path {
        &self.video_path
    }

    /// Strict 0.00% CPU/GPU auto-pause via `SIGSTOP`/`SIGCONT` (no unrestricted mpv IPC socket).
    pub fn set_paused(&mut self, want_paused: bool) {
        if self.paused == want_paused {
            return;
        }
        let pid = self.child.id() as libc::pid_t;
        if want_paused {
            unsafe {
                libc::kill(pid, libc::SIGSTOP);
            }
        } else {
            unsafe {
                libc::kill(pid, libc::SIGCONT);
            }
        }
        self.paused = want_paused;
    }
}

impl Drop for MpvWallpaperGuard {
    fn drop(&mut self) {
        let pid = self.child.id() as libc::pid_t;
        // Always resume before terminating so SIGTERM/SIGKILL is delivered immediately
        unsafe {
            libc::kill(pid, libc::SIGCONT);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_live_scenes_parse_and_render_non_empty() {
        assert_eq!(LiveScene::parse("aurora-silk", "off"), LiveScene::AuroraSilk);
        assert_eq!(LiveScene::parse("starfield", "off"), LiveScene::Starfield);
        for spec in ["polyhedra", "Kepler", " geometry "] {
            assert_eq!(LiveScene::parse(spec, "off"), LiveScene::Polyhedra);
        }
        assert_eq!(LiveScene::Polyhedra.label(), "polyhedra");
        assert_eq!(LiveScene::parse(&LiveScene::Polyhedra.label(), "slow"), LiveScene::Polyhedra);
        assert_eq!(LiveScene::parse("off", "slow"), LiveScene::HueShift);
        assert_eq!(
            LiveScene::parse("video:/tmp/demo.mp4", "off"),
            LiveScene::Video(PathBuf::from("/tmp/demo.mp4"))
        );

        let mut buf = vec![0u8; 64 * 36 * 4];
        AuroraEngine::new().render_bgra(&mut buf, 64, 36, 1.0);
        assert!(buf.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        assert!(buf.iter().any(|&b| b > 40));

        buf.fill(0);
        StarfieldEngine::new().render_bgra(&mut buf, 64, 36, 2.5);
        assert!(buf.iter().any(|&b| b > 100));

        assert!(MpvWallpaperGuard::spawn(1, Path::new("/nonexistent/loop.mp4"), Path::new("/tmp")).is_err());

        let wave6 = [
            ("cozy-embers", LiveScene::CozyEmbers),
            ("synthwave-grid", LiveScene::SynthwaveGrid),
            ("bioluminescent", LiveScene::Bioluminescent),
            ("digital-rain", LiveScene::DigitalRain),
            ("constellation", LiveScene::Constellation),
            ("solar-system", LiveScene::SolarSystem),
        ];
        let mut engines = LiveEngines::new();
        engines.set_color(LiveColor::Gold, [220, 140, 40]);
        engines.set_pointer(0.65, 0.42, true);
        let mut wbuf = vec![0u8; 160 * 90 * 4];
        for (key, scene) in wave6 {
            assert_eq!(LiveScene::parse(key, "off"), scene);
            assert_eq!(scene.label(), key);
            assert!(scene.is_procedural());
            wbuf.fill(0);
            assert!(engines.render_bgra(&scene, &mut wbuf, 160, 90, 4.0));
            assert!(wbuf.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
            assert!(wbuf.iter().any(|&b| b > 40), "{key} must draw visible content");
        }
    }
    /// Exact per-pixel aurora (no subgrid) for parity checks.
    fn aurora_reference(w: usize, h: usize, phase: f32) -> Vec<u8> {
        let tau = std::f32::consts::TAU;
        let (t1, t2, t3) = (phase * (86.0 * tau / 1000.0), phase * (57.0 * tau / 1000.0), phase * (39.0 * tau / 1000.0));
        let (hf, hi) = (h as f32, h as i32);
        let bs = [((hi / 9).max(32)) << 8, ((hi / 11).max(28)) << 8, ((hi / 13).max(24)) << 8];
        let mut out = vec![0u8; w * h * 4];
        for x in 0..w {
            let xf = x as f32 * tau / w as f32;
            let (s1, s2, s3, sh) = ((xf + t1).sin(), (xf * 2.0 - t2).sin(), (xf * 3.0 + t3).sin(), (xf * 2.0 + t1 * 2.0).sin());
            let wv = [
                ((0.46 * hf + 0.125 * s1 * hf + 0.0625 * s2 * hf) * 256.0).round() as i32,
                ((0.56 * hf + 0.125 * s2 * hf - 0.0625 * s1 * hf) * 256.0).round() as i32,
                ((0.64 * hf + 0.0625 * s3 * hf + 0.0625 * s1 * hf) * 256.0).round() as i32,
            ];
            let shim = (((sh + 1.0) * 256.0).round() as i32).clamp(0, 512);
            for y in 0..h {
                let (mut r, mut g, mut b) = AuroraEngine::bg_q8(&AURORA_SKY, y as i32, hi);
                let yq = (y as i32) << 8;
                let cols = [(24, 168, 212), (78, 62, 210), (225, 155, 28)];
                for i in 0..3 {
                    let d = (yq - wv[i]).abs();
                    if d < bs[i] {
                        let inv = (1i64 << 20) / bs[i] as i64;
                        let f = 4096 - (((d as i64 * inv) >> 8) as i32);
                        let mut k = (f * f) >> 12;
                        if i == 2 {
                            k = (k * (160 + shim)) >> 10;
                        }
                        r += (k * cols[i].0) >> 4;
                        g += (k * cols[i].1) >> 4;
                        b += (k * cols[i].2) >> 4;
                    }
                }
                let px = pack_q8(r, g, b).to_le_bytes();
                out[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&px);
            }
        }
        out
    }

    #[test]
    fn test_aurora_8x4_subgrid_matches_exact_render() {
        // (w, h, max channel diff, mean diff) against the exact per-pixel render. From 720 px tall
        // the coarse 8×4 grid is used: 1 level at 1080p, 2 at 720p / 768p (ribbons ≥ 55 px, so
        // the error is the soft falloff's curvature, never a step). Below 720 px the fine 4×2 grid
        // keeps real screens within 2 (old full-rate renderer: 3 at 4K, 5 at 1080p, 14 at
        // 640×360); only toy sizes, where a ribbon spans a few px, drift more. Odd sizes exercise
        // the tail span and the bottom rows below the last sampled row.
        for &(w, h, max_ok, mean_ok) in &[
            (1920usize, 1080usize, 1, 0.03),
            (1366, 768, 2, 0.05),
            (1281, 723, 2, 0.06),
            (1024, 600, 1, 0.03),
            (640, 360, 2, 0.06),
            (333, 300, 4, 0.15),
            (65, 37, 12, 0.9),
        ] {
            for &phase in &[0.0f32, 3.7, 41.2] {
                let mut buf = vec![0u8; w * h * 4];
                AuroraEngine::new().render_bgra(&mut buf, w as u32, h as u32, phase);
                let reference = aurora_reference(w, h, phase);
                let max_diff = buf.iter().zip(&reference).map(|(a, b)| (*a as i32 - *b as i32).abs()).max().unwrap();
                let mean = buf.iter().zip(&reference).map(|(a, b)| (*a as i32 - *b as i32).abs() as f64).sum::<f64>()
                    / buf.len() as f64;
                assert!(max_diff <= max_ok, "{w}x{h} phase {phase}: max channel diff {max_diff}");
                assert!(mean < mean_ok, "{w}x{h} phase {phase}: mean diff {mean}");
                assert!(buf.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
            }
        }
    }

    #[test]
    fn test_aurora_incremental_band_equals_full_frame() {
        let (w, h) = (480u32, 300u32);
        let len = (w * h * 4) as usize;
        let mut inc = AuroraEngine::new();
        let mut a = vec![0u8; len];
        assert_eq!(inc.render_bgra_dirty(&mut a, w, h, 5.0, true), LiveDirty::Full, "first frame is full");
        let before = a.clone();
        let mut phase = 5.0;
        for _ in 0..6 {
            phase += 0.9;
            let dirty = inc.render_bgra_dirty(&mut a, w, h, phase, true);
            let LiveDirty::Band { y0, y1 } = dirty else { panic!("expected band, got {dirty:?}") };
            assert!(y0 < y1 && y1 <= h);
            assert!(y1 - y0 < h, "backdrop rows outside the ribbons must not be redrawn");
            let mut full = vec![0u8; len];
            AuroraEngine::new().render_bgra(&mut full, w, h, phase);
            assert!(a == full, "incremental frame differs from full render at phase {phase}");
        }
        // Every changed row lies inside the union of the bands.
        let stride = (w * 4) as usize;
        let changed: Vec<usize> = (0..h as usize).filter(|&y| a[y * stride..(y + 1) * stride] != before[y * stride..(y + 1) * stride]).collect();
        assert!(!changed.is_empty());
        // Non-incremental call or a resize is always a full frame.
        assert_eq!(inc.render_bgra_dirty(&mut a, w, h, phase, false), LiveDirty::Full);
        let mut small = vec![0u8; 100 * 80 * 4];
        assert_eq!(inc.render_bgra_dirty(&mut small, 100, 80, phase, true), LiveDirty::Full);
    }

    #[test]
    fn test_aurora_dirty_band_covers_every_changed_row() {
        let (w, h) = (320u32, 270u32);
        let stride = (w * 4) as usize;
        let mut eng = AuroraEngine::new();
        let mut buf = vec![0u8; stride * h as usize];
        eng.render_bgra(&mut buf, w, h, 0.0);
        for step in 1..8 {
            let before = buf.clone();
            let LiveDirty::Band { y0, y1 } = eng.render_bgra_dirty(&mut buf, w, h, step as f32 * 2.3, true) else {
                panic!("expected band")
            };
            for y in 0..h as usize {
                if buf[y * stride..(y + 1) * stride] != before[y * stride..(y + 1) * stride] {
                    assert!((y0 as usize..y1 as usize).contains(&y), "row {y} changed outside band {y0}..{y1}");
                }
            }
        }
    }

    /// Summed RGB the ribbons add over the sky (pixels brighter than the backdrop).
    fn ribbon_tint(buf: &[u8]) -> [u64; 3] {
        let mut sum = [0u64; 3];
        for p in buf.as_chunks::<4>().0 {
            if u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2]) > 120 {
                for (k, s) in sum.iter_mut().enumerate() {
                    *s += u64::from(p[2 - k]);
                }
            }
        }
        sum
    }

    fn aurora_frame(color: LiveColor, w: u32, h: u32, phase: f32) -> Vec<u8> {
        let mut eng = AuroraEngine::new();
        eng.set_color(color, [0, 120, 215]);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        eng.render_bgra(&mut buf, w, h, phase);
        buf
    }

    #[test]
    fn test_aurora_northern_lights_and_themes() {
        let (w, h) = (480u32, 270u32);
        let def = aurora_frame(LiveColor::Default, w, h, 3.0);
        assert!(def == aurora_reference_or_engine(w, h, 3.0), "default theme is the signature silk");
        let bor = aurora_frame(LiveColor::Borealis, w, h, 3.0);
        assert!(def != bor);
        // Deep arctic midnight zenith `#020610` (dithered exactly onto its levels).
        assert_eq!(&bor[0..3], &[0x10, 0x06, 0x02]);
        // Emerald curtains lead, with a violet-crimson crown above them.
        let [r, g, b] = ribbon_tint(&bor);
        assert!(g > r && g > b, "borealis {r} {g} {b}");
        let (mut emerald, mut violet) = (0, 0);
        for p in bor.as_chunks::<4>().0 {
            let (b, g, r) = (i32::from(p[0]), i32::from(p[1]), i32::from(p[2]));
            if g > 120 && g > r + 60 && g > b {
                emerald += 1;
            }
            if b > g + 10 && r > g && b > 30 {
                violet += 1;
            }
        }
        assert!(emerald > 200 && violet > 50, "emerald {emerald}, violet {violet}");
        let [r, g, b] = ribbon_tint(&def);
        assert!(b > r && g > r / 2, "default silk is cyan / indigo / gold {r} {g} {b}");
        let [r, g, b] = ribbon_tint(&aurora_frame(LiveColor::Crimson, w, h, 3.0));
        assert!(r > g && r > b, "crimson {r} {g} {b}");
        let [r, g, b] = ribbon_tint(&aurora_frame(LiveColor::Emerald, w, h, 3.0));
        assert!(g > r && g > b, "emerald {r} {g} {b}");
    }

    /// The signature frame a fresh engine renders (the `Default` theme must match it exactly).
    fn aurora_reference_or_engine(w: u32, h: u32, phase: f32) -> Vec<u8> {
        let mut buf = vec![0u8; (w * h * 4) as usize];
        AuroraEngine::new().render_bgra(&mut buf, w, h, phase);
        buf
    }

    #[test]
    fn test_aurora_hue_shift_turns_smoothly_with_exact_bands() {
        let (w, h) = (320u32, 270u32);
        let deg = |d: f32| d / (360.0 * 12.0 / 1000.0);
        let a = ribbon_tint(&aurora_frame(LiveColor::HueShift, w, h, 0.0));
        let near = ribbon_tint(&aurora_frame(LiveColor::HueShift, w, h, deg(0.5)));
        let far = ribbon_tint(&aurora_frame(LiveColor::HueShift, w, h, deg(120.0)));
        // At 0° it is the signature palette; a third of a turn later the balance has moved on.
        let rb = |ph: f32| AuroraEngine::ribbons(LiveColor::HueShift, [0; 3], ph);
        assert_eq!(rb(0.0), rb(1000.0), "seamless at the clock wrap");
        for (x, y) in rb(0.0).iter().flatten().zip(AURORA_RIBBONS.iter().flatten()) {
            assert!((x - y).abs() <= 1, "starts on the signature ribbons");
        }
        let share = |s: [u64; 3]| s.map(|c| c as f64 / (s[0] + s[1] + s[2]).max(1) as f64);
        let (sa, sn, sf) = (share(a), share(near), share(far));
        let dist = |x: [f64; 3], y: [f64; 3]| (0..3).map(|k| (x[k] - y[k]).abs()).sum::<f64>();
        assert!(dist(sa, sn) < 0.05, "smooth: {sa:?} vs {sn:?}");
        assert!(dist(sa, sf) > 0.15, "turned: {sa:?} vs {sf:?}");
        // The sky stays put, so incremental frames still only touch the ribbon band.
        let stride = (w * 4) as usize;
        let mut eng = AuroraEngine::new();
        eng.set_color(LiveColor::HueShift, [0; 3]);
        let mut buf = vec![0u8; stride * h as usize];
        eng.render_bgra(&mut buf, w, h, 0.0);
        let mut full = AuroraEngine::new();
        full.set_color(LiveColor::HueShift, [0; 3]);
        let mut want = buf.clone();
        for step in 1..8 {
            let phase = step as f32 * 2.3;
            let before = buf.clone();
            let LiveDirty::Band { y0, y1 } = eng.render_bgra_dirty(&mut buf, w, h, phase, true) else {
                panic!("expected band")
            };
            full.render_bgra(&mut want, w, h, phase);
            assert!(buf == want, "incremental == full at {phase}");
            for y in 0..h as usize {
                if buf[y * stride..(y + 1) * stride] != before[y * stride..(y + 1) * stride] {
                    assert!((y0 as usize..y1 as usize).contains(&y), "row {y} changed outside band {y0}..{y1}");
                }
            }
        }
        // Switching to Northern Lights changes the sky: the next frame is a full one.
        eng.set_color(LiveColor::Borealis, [0; 3]);
        assert_eq!(eng.render_bgra_dirty(&mut buf, w, h, 20.0, true), LiveDirty::Full);
    }

    #[test]
    fn test_starfield_tints_stars_but_keeps_space_dark() {
        let (w, h) = (640u32, 360u32);
        let render = |c: LiveColor, phase: f32| {
            let mut e = StarfieldEngine::new();
            e.set_color(c, [0; 3]);
            let mut buf = vec![0u8; (w * h * 4) as usize];
            e.render_bgra(&mut buf, w, h, phase);
            buf
        };
        let def = render(LiveColor::Default, 2.0);
        let mut plain = vec![0u8; def.len()];
        StarfieldEngine::new().render_bgra(&mut plain, w, h, 2.0);
        assert!(def == plain, "default stars unchanged");
        let crim = render(LiveColor::Crimson, 2.0);
        assert!(crim != def);
        assert_eq!(&crim[0..4], &def[0..4], "same deep-space backdrop");
        let warm = |b: &[u8]| b.as_chunks::<4>().0.iter().filter(|p| p[2] > 150 && u32::from(p[2]) > u32::from(p[1]) + 60).count();
        assert!(warm(&crim) > warm(&def) + 20, "crimson stars appear");
        assert!(render(LiveColor::HueShift, 2.0) != render(LiveColor::HueShift, 2.0 + 120.0 / (360.0 * 86.0 / 1000.0)));
    }

    #[test]
    fn test_starfield_incremental_dirty_rects() {
        let (w, h) = (1280u32, 720u32);
        let (iw, len) = (w as usize, (w * h * 4) as usize);
        let mut inc = StarfieldEngine::new();
        let mut a = vec![0u8; len];
        assert_eq!(inc.render_bgra_dirty(&mut a, w, h, 1.0, true), LiveDirty::Full, "first frame is full");
        let mut phase = 1.0f32;
        for i in 0..12 {
            // Includes large jumps so stars wrap around the right edge.
            phase += if i % 4 == 3 { 23.0 } else { 0.37 };
            let before = a.clone();
            let LiveDirty::Rects(rects) = inc.render_bgra_dirty(&mut a, w, h, phase, true) else {
                panic!("expected dirty rects")
            };
            let mut full = vec![0u8; len];
            StarfieldEngine::new().render_bgra(&mut full, w, h, phase);
            assert!(a == full, "incremental starfield differs from full render at phase {phase}");
            for (k, r) in rects.iter().enumerate() {
                assert!(!r.is_empty() && r.x0 >= 0 && r.y0 >= 0 && r.x1 <= w as i32 && r.y1 <= h as i32);
                for o in &rects[k + 1..] {
                    assert!(!r.near(o, 0), "dirty rects overlap: {r:?} {o:?}");
                }
            }
            let area: i64 = rects.iter().map(DirtyRect::area).sum();
            assert!(area < i64::from(w * h) / 4, "dirty area {area} should be a small part of the frame");
            for y in 0..h as usize {
                if a[y * iw * 4..(y + 1) * iw * 4] == before[y * iw * 4..(y + 1) * iw * 4] {
                    continue;
                }
                for x in 0..iw {
                    let o = (y * iw + x) * 4;
                    if a[o..o + 4] != before[o..o + 4] {
                        let (xi, yi) = (x as i32, y as i32);
                        assert!(
                            rects.iter().any(|r| xi >= r.x0 && xi < r.x1 && yi >= r.y0 && yi < r.y1),
                            "pixel {x},{y} changed outside the dirty rects"
                        );
                    }
                }
            }
        }
        // Not incremental / resized -> full redraw.
        assert_eq!(inc.render_bgra_dirty(&mut a, w, h, phase, false), LiveDirty::Full);
        let mut other = vec![0u8; 50 * 40 * 4];
        assert_eq!(inc.render_bgra_dirty(&mut other, 50, 40, phase, true), LiveDirty::Full);
    }

    #[test]
    fn test_coalesce_present_strips_bounds_and_covers() {
        let (w, h) = (1920i32, 1080u32);
        // ~320 scattered star boxes, like a real incremental Starfield frame.
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut rects = Vec::new();
        for _ in 0..320 {
            let x0 = (next() % (w as u32 - 8)) as i32;
            let y0 = (next() % (h - 8)) as i32;
            let s = 1 + (next() % 7) as i32;
            rects.push(DirtyRect { x0, y0, x1: x0 + s, y1: y0 + s });
        }
        // Edge cases: touching the bottom edge, an empty rect, a tall rect crossing bands.
        rects.push(DirtyRect { x0: 10, y0: h as i32 - 3, x1: 14, y1: h as i32 });
        rects.push(DirtyRect { x0: 5, y0: 5, x1: 5, y1: 9 });
        rects.push(DirtyRect { x0: 700, y0: 50, x1: 703, y1: 400 });

        let strips = coalesce_present_rects(&rects, w as u32, h, MAX_PRESENT_STRIPS);
        assert!(!strips.is_empty());
        assert!(strips.len() <= MAX_PRESENT_STRIPS, "{} strips", strips.len());
        let pixel_covered = |x: i32, y: i32| {
            strips.iter().any(|s| x >= s.x0 && x < s.x1 && y >= s.y0 && y < s.y1)
        };
        for r in rects.iter().filter(|r| !r.is_empty()) {
            // Sample corners & center to verify full pixel coverage across every tile boundary.
            for &(px, py) in &[
                (r.x0, r.y0),
                (r.x1 - 1, r.y0),
                (r.x0, r.y1 - 1),
                (r.x1 - 1, r.y1 - 1),
                ((r.x0 + r.x1) / 2, (r.y0 + r.y1) / 2),
            ] {
                assert!(pixel_covered(px, py), "({px},{py}) of {r:?} not covered");
            }
        }
        // Output rects are strictly pairwise disjoint, inside screen bounds, and <= screen area.
        let mut total_area = 0i64;
        for (i, s) in strips.iter().enumerate() {
            assert!(!s.is_empty());
            assert!(s.x0 >= 0 && s.y0 >= 0 && s.x1 <= w && s.y1 <= h as i32, "{s:?}");
            total_area += i64::from(s.x1 - s.x0) * i64::from(s.y1 - s.y0);
            for o in &strips[i + 1..] {
                assert!(
                    !(s.x0 < o.x1 && o.x0 < s.x1 && s.y0 < o.y1 && o.y0 < s.y1),
                    "overlapping output rects {s:?} and {o:?}"
                );
            }
        }
        assert!(total_area <= i64::from(w) * i64::from(h), "area bloat: {total_area}");
        // Column-heavy DigitalRain pattern at 4K: must stay well below 100% screen area (never 653%!).
        let rain_cols: Vec<DirtyRect> = (0..40)
            .map(|c| {
                let x = c * 96 + 8;
                let y0 = (c * 137) % 500;
                let y1 = 2160 - ((c * 83) % 300);
                DirtyRect { x0: x, y0, x1: x + 16, y1 }
            })
            .collect();
        let rain_out = coalesce_present_rects(&rain_cols, 3840, 2160, MAX_PRESENT_STRIPS);
        assert!(rain_out.len() <= MAX_PRESENT_STRIPS);
        let rain_area: i64 = rain_out.iter().map(|s| i64::from(s.x1 - s.x0) * i64::from(s.y1 - s.y0)).sum();
        assert!(
            rain_area <= 3840 * 2160 && rain_area * 100 <= 3840 * 2160 * 75,
            "DigitalRain area too large: {rain_area}"
        );
        for (i, a) in rain_out.iter().enumerate() {
            for b in &rain_out[i + 1..] {
                assert!(!(a.x0 < b.x1 && b.x0 < a.x1 && a.y0 < b.y1 && b.y0 < a.y1));
            }
        }
        // Few rects pass through untouched (minus empties).
        let few = [DirtyRect { x0: 1, y0: 1, x1: 4, y1: 4 }, DirtyRect { x0: 0, y0: 0, x1: 0, y1: 3 }];
        assert_eq!(coalesce_present_strips(&few, h, MAX_PRESENT_STRIPS), vec![few[0]]);
        assert!(coalesce_present_strips(&[], h, MAX_PRESENT_STRIPS).is_empty());
    }

    #[test]
    fn test_merge_rects_never_overlap() {
        let mut rects = vec![
            DirtyRect { x0: 0, y0: 0, x1: 10, y1: 10 },
            DirtyRect { x0: 5, y0: 5, x1: 15, y1: 15 },
            DirtyRect { x0: 14, y0: 0, x1: 30, y1: 6 },
            DirtyRect { x0: 100, y0: 100, x1: 104, y1: 104 },
            DirtyRect { x0: 3, y0: 3, x1: 3, y1: 9 },
        ];
        assert!(merge_rects(&mut rects, 0));
        assert_eq!(rects.len(), 2);
        assert!(rects.contains(&DirtyRect { x0: 0, y0: 0, x1: 30, y1: 15 }));
        assert!(rects.contains(&DirtyRect { x0: 100, y0: 100, x1: 104, y1: 104 }));
    }

    #[test]
    fn test_overlay_row_band_and_rect_compositing() {
        let (w, h) = (37usize, 23usize);
        let stride = w * 4;
        let mut seed = 12345u32;
        let mut rnd = || {
            seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
            (seed >> 16) as u8
        };
        let mut px = Vec::new();
        for y in 0..h {
            for x in 0..w {
                if rnd() % 3 == 0 {
                    px.push(OverlayPx { off: (y * stride + x * 4) as u32, pb: rnd() / 2, pg: rnd() / 2, pr: rnd() / 2, inv_a: rnd() });
                }
            }
        }
        let idx = build_overlay_row_index(&px, stride, h);
        assert_eq!(idx.len(), h + 1);
        assert_eq!(idx[h] as usize, px.len());
        let base: Vec<u8> = (0..stride * h).map(|i| (i * 7 % 251) as u8).collect();
        let mut all = base.clone();
        composite_overlay_all(&mut all, &px);

        // Rows band: identical to the full composite inside, untouched outside.
        let (y0, y1) = (5usize, 17usize);
        let mut band = base.clone();
        composite_overlay_rows(&mut band, &px, &idx, y0, y1);
        for y in 0..h {
            let row = y * stride..(y + 1) * stride;
            let want = if (y0..y1).contains(&y) { &all[row.clone()] } else { &base[row.clone()] };
            assert_eq!(&band[row], want, "row {y}");
        }

        // Rects: identical inside, untouched outside.
        let rects = [DirtyRect { x0: 3, y0: 2, x1: 11, y1: 9 }, DirtyRect { x0: 20, y0: 10, x1: 37, y1: 23 }];
        let mut part = base.clone();
        for r in rects {
            composite_overlay_rect(&mut part, &px, &idx, stride, r);
        }
        for y in 0..h {
            for x in 0..w {
                let o = y * stride + x * 4;
                let inside = rects.iter().any(|r| (x as i32) >= r.x0 && (x as i32) < r.x1 && (y as i32) >= r.y0 && (y as i32) < r.y1);
                let want = if inside { &all[o..o + 4] } else { &base[o..o + 4] };
                assert_eq!(&part[o..o + 4], want, "pixel {x},{y}");
            }
        }
    }

    #[test]
    fn test_adaptive_fps_backs_off_and_recovers() {
        let mut a = AdaptiveFps::new();
        assert_eq!(a.fps(60), 60);
        // Cheap frames: stay at the configured rate.
        for _ in 0..50 {
            a.record(1.0, 60);
        }
        assert_eq!(a.fps(60), 60);
        // 30 ms frames at 60 FPS (budget 6.7 ms): ease down, never below the 10 FPS floor.
        let mut last = 60;
        for _ in 0..200 {
            a.record(30.0, 60);
            let f = a.fps(60);
            assert!(f <= last && f >= 10);
            last = f;
        }
        assert!(last <= 14, "should settle near 400/30 ≈ 13 FPS, got {last}");
        for _ in 0..200 {
            a.record(200.0, 60);
        }
        assert_eq!(a.fps(60), 10, "potato floor");
        // Load drops: recover smoothly back to the configured rate.
        let mut prev = a.fps(60);
        for _ in 0..400 {
            a.record(1.0, 60);
            assert!(a.fps(60) >= prev);
            prev = a.fps(60);
        }
        assert_eq!(a.fps(60), 60);
        // A configured rate below the floor is never raised.
        let mut low = AdaptiveFps::new();
        for _ in 0..20 {
            low.record(500.0, 5);
        }
        assert_eq!(low.fps(5), 5);
    }

    #[test]
    fn test_worker_pool_runs_every_part_once_and_reuses_threads() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let pool = WorkerPool::new(4);
        for round in 0..50 {
            let hits: Vec<AtomicUsize> = (0..13).map(|_| AtomicUsize::new(0)).collect();
            pool.run(hits.len(), &|i| {
                hits[i].fetch_add(round + 1, Ordering::Relaxed);
            });
            assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == round + 1));
        }
        assert_eq!(lock(&pool.threads).as_ref().map(Vec::len), Some(3));
        assert_eq!(live_pool().workers(), live_worker_count());
    }

    /// `cargo test --release -p nfua-desktop-rs --lib bench_live_scenes_4k -- --ignored --nocapture`
    #[test]
    fn test_physical_cores_counts_unique_package_core_pairs() {
        let root = std::env::temp_dir().join(format!("nfua-desktop-cpu-topo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // i3-3110M: 2 cores x 2 Hyper-Threads (cpu0/cpu2 and cpu1/cpu3 are siblings), cpu4 offline.
        for (cpu, core) in [(0, 0), (1, 1), (2, 0), (3, 1), (4, 2)] {
            let t = root.join(format!("cpu{cpu}")).join("topology");
            fs::create_dir_all(&t).unwrap();
            fs::write(t.join("physical_package_id"), "0\n").unwrap();
            fs::write(t.join("core_id"), format!("{core}\n")).unwrap();
        }
        fs::write(root.join("online"), "0-3\n").unwrap();
        assert_eq!(physical_cores_in(&root), Some(2));
        fs::remove_file(root.join("online")).unwrap();
        assert_eq!(physical_cores_in(&root), Some(3), "no online list: every cpuN dir counts");
        assert_eq!(physical_cores_in(&root.join("missing")), None);
        assert_eq!(parse_cpu_list("0-2, 5,7-8\n"), vec![0, 1, 2, 5, 7, 8]);
        let _ = fs::remove_dir_all(&root);
        assert!((1..=8).contains(&live_worker_count()));
    }

    #[test]
    #[ignore]
    fn bench_live_scenes_4k() {
        let (w, h) = (3840u32, 2160u32);
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let time = |f: &mut dyn FnMut(f32)| {
            let mut best = f64::MAX;
            for i in 0..30 {
                let t = std::time::Instant::now();
                f(10.0 + i as f32 * 0.05);
                best = best.min(t.elapsed().as_secs_f64() * 1000.0);
            }
            best
        };
        let mut a = AuroraEngine::new();
        let full_ms = time(&mut |p| { let _ = a.render_bgra_dirty(&mut buf, w, h, p, false); });
        let mut band = 0;
        let inc_ms = time(&mut |p| { if let LiveDirty::Band { y0, y1 } = a.render_bgra_dirty(&mut buf, w, h, p, true) { band = y1 - y0; } });
        let mut s = StarfieldEngine::new();
        let sf_full = time(&mut |p| { let _ = s.render_bgra_dirty(&mut buf, w, h, p, false); });
        let mut area = 0;
        let mut n = 0;
        let sf_inc = time(&mut |p| { if let LiveDirty::Rects(r) = s.render_bgra_dirty(&mut buf, w, h, p, true) { area = r.iter().map(DirtyRect::area).sum::<i64>(); n = r.len(); } });
        eprintln!("BENCH live pool: {} workers ({} logical CPUs)", live_pool().workers(), std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1));
        eprintln!("BENCH aurora full {full_ms:.2} ms | incremental {inc_ms:.2} ms, band {band}/{h} rows");
        eprintln!("BENCH starfield full {sf_full:.2} ms | incremental {sf_inc:.3} ms, {n} rects, {area} px of {}", w * h);
        let mut bor = AuroraEngine::new();
        bor.set_color(LiveColor::Borealis, [0; 3]);
        let bor_full = time(&mut |p| { let _ = bor.render_bgra_dirty(&mut buf, w, h, p, false); });
        let bor_inc = time(&mut |p| { if let LiveDirty::Band { y0, y1 } = bor.render_bgra_dirty(&mut buf, w, h, p, true) { band = y1 - y0; } });
        eprintln!("BENCH borealis full {bor_full:.2} ms | incremental {bor_inc:.2} ms, band {band}/{h} rows");
        for scene in [LiveScene::MidnightRain, LiveScene::SakuraNight, LiveScene::TwilightComets] {
            let mut e = LiveEngines::new();
            let full = time(&mut |p| { let _ = e.render_bgra_dirty(&scene, &mut buf, w, h, p, false); });
            let inc = time(&mut |p| {
                if let LiveDirty::Rects(r) = e.render_bgra_dirty(&scene, &mut buf, w, h, p * 0.1, true) {
                    area = r.iter().map(DirtyRect::area).sum::<i64>();
                    n = coalesce_present_strips(&r, h, MAX_PRESENT_STRIPS).len();
                }
            });
            eprintln!("BENCH {} full {full:.2} ms | incremental {inc:.3} ms, {n} strips, {:.1} % dirty", scene.label(), area as f64 * 100.0 / f64::from(w * h));
        }
    }

    #[test]
    fn aurora_and_borealis_wrap_seamlessly_at_phase_1000() {
        let (w, h) = (320u32, 180u32);
        let len = (w * h * 4) as usize;
        for color in [LiveColor::Default, LiveColor::Borealis] {
            let mut e0 = AuroraEngine::new();
            let mut e1 = AuroraEngine::new();
            e0.set_color(color, [0, 120, 215]);
            e1.set_color(color, [0, 120, 215]);
            let mut b0 = vec![0u8; len];
            let mut b1 = vec![0u8; len];
            e0.render_bgra(&mut b0, w, h, 0.0);
            e1.render_bgra(&mut b1, w, h, 1000.0);
            let max_diff = b0.iter().zip(&b1).map(|(a, b)| (*a as i32 - *b as i32).abs()).max().unwrap();
            assert!(
                max_diff <= 1,
                "{color:?} jumped on phase=1000 wrap: max channel diff {max_diff}"
            );
        }
    }

    #[test]
    fn mpv_video_path_validation_rejects_symlinks_and_non_video_exts() {
        let dir = std::env::temp_dir().join(format!("nfua-mpv-sec3-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let good = dir.join("loop.mp4");
        fs::write(&good, b"fake mp4 bytes").unwrap();
        assert!(validate_mpv_video_path(&good).is_ok());

        let sym = dir.join("link.mp4");
        std::os::unix::fs::symlink(&good, &sym).unwrap();
        assert!(validate_mpv_video_path(&sym).is_err(), "symlink must be rejected");

        let bad_ext = dir.join("script.lua");
        fs::write(&bad_ext, b"os.execute('id')").unwrap();
        assert!(validate_mpv_video_path(&bad_ext).is_err(), "non-video ext must be rejected");

        assert!(validate_mpv_video_path(&dir).is_err(), "directory must be rejected");
        assert!(validate_mpv_video_path(&dir.join("missing.mp4")).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_battery_detection_ignores_peripheral_device_batteries() {
        let root = std::env::temp_dir().join(format!(
            "nfua-desktop-ps-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // Empty power_supply dir -> no system battery.
        assert!(!has_system_battery_in(&root));
        assert!(!probe_on_battery_power_sync_in(&root));

        // Desktop PC with Logitech wireless mouse (`hidpp_battery_0`, scope=Device, Discharging):
        // must NOT count as a system battery and must NOT report on-battery power!
        let mouse = root.join("hidpp_battery_0");
        fs::create_dir_all(&mouse).unwrap();
        fs::write(mouse.join("type"), "Battery\n").unwrap();
        fs::write(mouse.join("scope"), "Device\n").unwrap();
        fs::write(mouse.join("status"), "Discharging\n").unwrap();
        assert!(!has_system_battery_in(&root));
        assert!(!probe_on_battery_power_sync_in(&root));

        // Mains-only supply (no battery) -> still no system battery.
        let ac = root.join("AC");
        fs::create_dir_all(&ac).unwrap();
        fs::write(ac.join("type"), "Mains\n").unwrap();
        fs::write(ac.join("online"), "0\n").unwrap();
        assert!(!has_system_battery_in(&root));
        assert!(!probe_on_battery_power_sync_in(&root));

        // Real laptop system battery (scope=System, Discharging) -> detected!
        let bat = root.join("BAT0");
        fs::create_dir_all(&bat).unwrap();
        fs::write(bat.join("type"), "Battery\n").unwrap();
        fs::write(bat.join("scope"), "System\n").unwrap();
        fs::write(bat.join("status"), "Discharging\n").unwrap();
        assert!(has_system_battery_in(&root));
        assert!(probe_on_battery_power_sync_in(&root));

        // AC plugged back in -> still has system battery, but not discharging on battery.
        fs::write(ac.join("online"), "1\n").unwrap();
        assert!(has_system_battery_in(&root));
        assert!(!probe_on_battery_power_sync_in(&root));

        // Missing `scope` file on BAT0 (older kernels) still counts as system battery.
        let _ = fs::remove_file(bat.join("scope"));
        fs::write(ac.join("online"), "0\n").unwrap();
        assert!(has_system_battery_in(&root));
        assert!(probe_on_battery_power_sync_in(&root));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn worker_pool_small_part_counts_use_selective_wake() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let pool = WorkerPool::new(4);
        for parts in [1usize, 2, 3, 4, 7] {
            for round in 0..20 {
                let hits: Vec<AtomicUsize> = (0..parts).map(|_| AtomicUsize::new(0)).collect();
                pool.run(parts, &|i| {
                    hits[i].fetch_add(round + 1, Ordering::Relaxed);
                });
                assert!(
                    hits.iter().all(|h| h.load(Ordering::Relaxed) == round + 1),
                    "parts={parts} round={round}"
                );
            }
        }
    }
}
