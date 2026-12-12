//! Background thread `nfua-hud-bg` + the present-thread entry points it serves.
//!
//! The present thread only touches lock-free state ([`crate::frames`]): a few atomics per frame,
//! one syscall per process lifetime (the very first present wakes this thread).
//!
//! The background thread:
//! - runs on the CPUs the game does NOT use (the other LLC/CCD, see [`pick_bg_cpus`]) as
//!   `SCHED_IDLE` with 1 ms timer slack, so HUD rasterizing, NVML and `/proc` reads never take
//!   a cycle from the game's cores;
//! - sleeps in `ppoll` on one `eventfd` (first present, new texture, shutdown) and one
//!   `inotify` fd watching ONLY its own `cmd/<pid>/` directory and the config file's directory.
//!   While the HUD is hidden and nothing is recorded it blocks with no timeout: zero wakeups,
//!   even while other games or the settings app write their own files;
//! - rasterizes the HUD, then writes it straight into the GPU staging rings
//!   ([`crate::upload`]); identical frames are not republished;
//! - drains the benchmark ring every 250 ms into memory and writes the CSV at the end, so a
//!   300 s capture at 1000 FPS is complete (or flagged `truncated=1`);
//! - is owned (`JoinHandle`) and joined, outside every dispatch lock, when the last device goes.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::config::{config_mtime, default_config_path, ensure_private_dir, HudConfig, HudPreset, VsyncMode};
use crate::frames::{self, LiveStats, RecReader, ScSlot};
use crate::hud_draw::{graph_samples, plan_hud, render_hud_scaled, HudSnapshot};
use crate::ipc::{self, HeartbeatFields};
use crate::telemetry::{
    default_logs_dir, format_local_clock_hm, proc_name_clean, read_active_scheduler, HostMeta,
    TelemetryCollector, TelemetrySnap,
};
use crate::upload::{self, pack_layout, HudLayoutInfo};

pub use crate::frames::INSTANT_WINDOW_NS;

/// Frames kept for one benchmark (300 s at 4000 FPS); more is reported as `truncated=1`.
pub const MAX_BENCH_FRAMES: usize = 1_200_000;
/// NVML / CPU / scheduler sampling period, decoupled from the HUD repaint.
const TELEMETRY_PERIOD_NS: u64 = 500_000_000;
/// `live.<pid>` heartbeat period while the HUD is visible or a benchmark is running.
const HEARTBEAT_PERIOD_NS: u64 = 1_000_000_000;
/// Benchmark ring drain period (the ring holds 131 s even at 1000 FPS).
const REC_DRAIN_PERIOD_NS: u64 = 250_000_000;
/// Retry delay when every staging region was busy.
const PUBLISH_RETRY_NS: u64 = 10_000_000;
/// Bounded wait for the bg thread at shutdown (it never touches Vulkan objects, and the library
/// is `-z nodelete`, so a thread that is still parked after this is harmless).
const JOIN_TIMEOUT_NS: u64 = 3_000_000_000;

/// Hidden by default: a freshly launched `NFUA_HUD=1` game does zero overlay work until `show`.
static HUD_VISIBLE: AtomicBool = AtomicBool::new(false);
/// The capture daemon's Alt+Z bar or a toast is showing (drawn instead of the HUD).
static MENU_VISIBLE: AtomicBool = AtomicBool::new(false);
/// Last published `upload::pack_layout` bits (texture sizing hint for new swapchains).
static HUD_LAYOUT_BITS: AtomicU64 = AtomicU64::new(0);
static TOTAL_PRESENTS: AtomicU64 = AtomicU64::new(0);
/// 0 = unlimited.
static FPS_LIMIT_TARGET: AtomicU32 = AtomicU32::new(0);
/// Live VSync override (`VsyncMode::to_u8`) + generation bumped on every live change.
static VSYNC_MODE: AtomicU8 = AtomicU8::new(0);
static VSYNC_GEN: AtomicU64 = AtomicU64::new(0);
/// Graphics API of the presenting instance (`ApiKind as u8`, 0 = unknown).
static API_KIND: AtomicU8 = AtomicU8::new(0);

static LIVE_DEVICES: AtomicUsize = AtomicUsize::new(0);
static WAKE_FD: AtomicI32 = AtomicI32::new(-1);
static SEED: OnceLock<()> = OnceLock::new();

/// Per-worker run state. Only the worker moves `STOP -> EXIT`; only the controller moves
/// `RUN -> STOP` and (revival) `STOP -> RUN`. The CAS between the two makes "a stopping worker
/// is either revived or definitely leaves its loop" exact, so two workers never run the loop.
const W_RUN: u8 = 0;
const W_STOP: u8 = 1;
const W_EXIT: u8 = 2;

/// Shared between the controller and one bg worker.
pub struct WorkerToken {
    state: AtomicU8,
    done: AtomicBool,
    tid: AtomicI32,
}

impl WorkerToken {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: AtomicU8::new(W_RUN),
            done: AtomicBool::new(false),
            tid: AtomicI32::new(0),
        })
    }

    /// Worker side, at its loop's check point: `true` = leave the loop now (never revived).
    fn should_exit(&self) -> bool {
        match self.state.compare_exchange(W_STOP, W_EXIT, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => true,
            Err(cur) => cur == W_EXIT,
        }
    }

    fn running(&self) -> bool {
        self.state.load(Ordering::Acquire) == W_RUN
    }

    fn request_stop(&self) {
        let _ = self.state.compare_exchange(W_RUN, W_STOP, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Controller side: take back a stop request the worker has not acted on yet.
    fn try_revive(&self) -> bool {
        self.state
            .compare_exchange(W_STOP, W_RUN, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

struct Worker {
    handle: JoinHandle<()>,
    token: Arc<WorkerToken>,
}

#[derive(Default)]
struct BgCtl {
    live: Option<Worker>,
    /// Stopped workers whose join timed out: owned (never detached) until they finish.
    stopping: Vec<Worker>,
}

impl BgCtl {
    /// Join every stopping worker that has finished (never blocks).
    fn reap(&mut self) {
        let (done, busy): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.stopping).into_iter().partition(|w| w.token.done.load(Ordering::Acquire));
        for w in done {
            let _ = w.handle.join();
        }
        self.stopping = busy;
    }
}

fn bg_ctl() -> &'static Mutex<BgCtl> {
    static C: OnceLock<Mutex<BgCtl>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(BgCtl::default()))
}

// ---------------------------------------------------------------------------------------------
// Small accessors used by the layer entry points
// ---------------------------------------------------------------------------------------------

#[inline]
pub fn hud_visible() -> bool {
    HUD_VISIBLE.load(Ordering::Relaxed)
}

#[inline]
pub fn menu_visible() -> bool {
    MENU_VISIBLE.load(Ordering::Relaxed)
}

pub fn set_menu_visible(v: bool) {
    MENU_VISIBLE.store(v, Ordering::Relaxed);
}

/// `VULKAN` / `DXVK` / `VKD3D` / `GL` of the presenting API.
pub fn presenting_api_name() -> &'static str {
    api_name()
}

#[inline]
pub fn hud_layout_bits() -> u64 {
    HUD_LAYOUT_BITS.load(Ordering::Acquire)
}

#[inline]
pub fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

#[inline]
pub fn vsync_mode() -> VsyncMode {
    VsyncMode::from_u8(VSYNC_MODE.load(Ordering::Acquire))
}

#[inline]
pub fn vsync_generation() -> u64 {
    VSYNC_GEN.load(Ordering::Acquire)
}

fn seed_vsync_mode(mode: VsyncMode) {
    VSYNC_MODE.store(mode.to_u8(), Ordering::Release);
}

/// Change the live mode. Returns `true` if it changed (generation bumped).
pub fn set_vsync_mode_live(mode: VsyncMode) -> bool {
    let old = VSYNC_MODE.swap(mode.to_u8(), Ordering::AcqRel);
    if old == mode.to_u8() {
        return false;
    }
    VSYNC_GEN.fetch_add(1, Ordering::AcqRel);
    true
}

/// Graphics API family of the presenting `VkInstance`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiKind {
    Vulkan = 1,
    Dxvk = 2,
    Vkd3d = 3,
    Gl = 4,
}

impl ApiKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vulkan => "VULKAN",
            Self::Dxvk => "DXVK",
            Self::Vkd3d => "VKD3D",
            Self::Gl => "GL",
        }
    }

    fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Vulkan),
            2 => Some(Self::Dxvk),
            3 => Some(Self::Vkd3d),
            4 => Some(Self::Gl),
            _ => None,
        }
    }
}

/// `VkApplicationInfo.pEngineName` -> API family. DXVK reports `"DXVK"`, vkd3d-proton
/// `"vkd3d"`, Zink `"mesa zink"`; any other engine name is a native Vulkan application.
pub fn classify_engine(engine: Option<&str>) -> ApiKind {
    let e = engine.unwrap_or("").trim().to_ascii_lowercase();
    if e.starts_with("dxvk") {
        ApiKind::Dxvk
    } else if e.starts_with("vkd3d") {
        ApiKind::Vkd3d
    } else if e.contains("zink") {
        ApiKind::Gl
    } else {
        ApiKind::Vulkan
    }
}

/// The instance behind the first presenting swapchain decides the HUD's API label.
pub fn note_presenting_api(kind: Option<ApiKind>) {
    if let Some(k) = kind {
        let _ = API_KIND.compare_exchange(0, k as u8, Ordering::AcqRel, Ordering::Relaxed);
    }
}

fn api_name() -> &'static str {
    if let Some(k) = ApiKind::from_u8(API_KIND.load(Ordering::Acquire)) {
        return k.as_str();
    }
    static MAPS: OnceLock<&'static str> = OnceLock::new();
    MAPS.get_or_init(|| {
        fs::read_to_string("/proc/self/maps")
            .map(|maps| classify_graphics_api(&maps))
            .unwrap_or("VULKAN")
    })
}

// ---------------------------------------------------------------------------------------------
// Present-thread hooks
// ---------------------------------------------------------------------------------------------

/// Per-present accounting (~a dozen relaxed atomics). Only the primary swapchain feeds the
/// live and benchmark rings.
#[inline]
pub fn on_present(slot: &'static ScSlot, now: u64) {
    if TOTAL_PRESENTS.fetch_add(1, Ordering::Relaxed) == 0 {
        wake_bg();
    }
    if let Some(dt) = frames::note_present(slot, now) {
        frames::live_push(now, dt);
        frames::rec_push(now, dt);
    }
}

/// Untracked swapchain (2048 alive at once): still count the present for activation.
#[inline]
pub fn on_present_untracked() {
    if TOTAL_PRESENTS.fetch_add(1, Ordering::Relaxed) == 0 {
        wake_bg();
    }
}

/// FPS cap for `slot`'s stream. Returns immediately when the cap is off (one relaxed load) or
/// the frame is late; otherwise sleeps to the deadline (`clock_nanosleep(TIMER_ABSTIME)` to
/// 150 µs before it, then a short spin for µs accuracy).
#[inline]
pub fn pace(slot: &ScSlot) {
    let target = FPS_LIMIT_TARGET.load(Ordering::Relaxed);
    let now = monotonic_ns();
    let Some(deadline) = frames::limiter_step_slot(slot, target, now) else {
        return;
    };
    sleep_until(deadline);
}

fn sleep_until(deadline: u64) {
    const SPIN_NS: u64 = 150_000;
    let wake = deadline.saturating_sub(SPIN_NS);
    if wake > monotonic_ns() {
        let req = libc::timespec {
            tv_sec: (wake / 1_000_000_000) as libc::time_t,
            tv_nsec: (wake % 1_000_000_000) as libc::c_long,
        };
        loop {
            let rc = unsafe {
                libc::clock_nanosleep(libc::CLOCK_MONOTONIC, libc::TIMER_ABSTIME, &req, std::ptr::null_mut())
            };
            if rc != libc::EINTR || monotonic_ns() >= wake {
                break;
            }
        }
    }
    while monotonic_ns() < deadline {
        std::hint::spin_loop();
    }
}

// ---------------------------------------------------------------------------------------------
// Background thread lifecycle
// ---------------------------------------------------------------------------------------------

fn wake_fd() -> i32 {
    let cur = WAKE_FD.load(Ordering::Acquire);
    if cur >= 0 {
        return cur;
    }
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
    if fd < 0 {
        return -1;
    }
    match WAKE_FD.compare_exchange(-1, fd, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => fd,
        Err(other) => {
            unsafe { libc::close(fd) };
            other
        }
    }
}

/// Wake the bg thread (first present, new staging ring, shutdown). One `write(2)`.
pub fn wake_bg() {
    let fd = WAKE_FD.load(Ordering::Acquire);
    if fd >= 0 {
        let one: u64 = 1;
        unsafe {
            libc::write(fd, &one as *const u64 as *const libc::c_void, 8);
        }
    }
}

/// Initial state from the config, applied synchronously on the device-creating thread so the
/// game's first swapchain already sees the right VSync mode and FPS cap.
fn seed_from_config() {
    SEED.get_or_init(|| {
        let cfg = HudConfig::load_from(&default_config_path());
        seed_vsync_mode(cfg.vsync);
        FPS_LIMIT_TARGET.store(cfg.fps_limit, Ordering::Relaxed);
        let env_hidden = std::env::var("NFUA_HUD_HIDDEN").ok().as_deref() == Some("1");
        let env_shown = std::env::var("NFUA_HUD_SHOW").ok().as_deref() == Some("1");
        let vis = !env_hidden && (env_shown || cfg.hud_visible);
        HUD_VISIBLE.store(vis, Ordering::Relaxed);
    });
}

/// `vkCreateDevice` for every device the overlay tracks.
pub fn device_created() {
    seed_from_config();
    LIVE_DEVICES.fetch_add(1, Ordering::SeqCst);
    let Ok(mut ctl) = bg_ctl().lock() else { return };
    ctl.reap();
    if ctl.live.is_some() || wake_fd() < 0 {
        return;
    }
    // A worker that was told to stop but has not left its loop yet is taken back instead of
    // starting a second one next to it.
    if let Some(i) = ctl.stopping.iter().position(|w| w.token.try_revive()) {
        let w = ctl.stopping.swap_remove(i);
        let tid = w.token.tid.load(Ordering::Acquire);
        if tid > 0 {
            tune_bg_thread(tid);
        }
        ctl.live = Some(w);
        return;
    }
    // Any other stopping worker is past its loop (only its cleanup is left): a fresh one is safe.
    let token = WorkerToken::new();
    let t = token.clone();
    match std::thread::Builder::new().name("nfua-hud-bg".into()).spawn(move || bg_thread_main(t)) {
        Ok(handle) => ctl.live = Some(Worker { handle, token }),
        Err(_) => token.done.store(true, Ordering::SeqCst),
    }
}

/// `vkDestroyDevice` (no dispatch lock held). The last device stops and joins the bg thread
/// before any of its GPU objects are freed. A worker that does not finish in time stays owned
/// (`BgCtl::stopping`) and is joined later; it was given a normal CPU share so any staging write
/// it is in the middle of completes promptly (the device teardown waits for that write).
pub fn device_destroyed() {
    if LIVE_DEVICES.fetch_sub(1, Ordering::SeqCst) != 1 {
        return;
    }
    let Ok(mut ctl) = bg_ctl().lock() else { return };
    // A device created meanwhile keeps the thread alive.
    if LIVE_DEVICES.load(Ordering::SeqCst) != 0 {
        return;
    }
    ctl.reap();
    let Some(w) = ctl.live.take() else { return };
    w.token.request_stop();
    wake_bg();
    // A SCHED_IDLE thread pinned to a busy CCD may not get a CPU soon: let it run anywhere.
    let tid = w.token.tid.load(Ordering::Acquire);
    if tid > 0 {
        boost_bg_thread(tid);
    }
    let t0 = monotonic_ns();
    while !w.token.done.load(Ordering::Acquire) && monotonic_ns() - t0 < JOIN_TIMEOUT_NS {
        std::thread::sleep(Duration::from_micros(200));
    }
    if w.token.done.load(Ordering::Acquire) {
        let _ = w.handle.join();
    } else {
        ctl.stopping.push(w);
    }
    if ctl.stopping.is_empty() {
        let fd = WAKE_FD.swap(-1, Ordering::AcqRel);
        if fd >= 0 {
            unsafe { libc::close(fd) };
        }
    }
}

fn bg_thread_main(token: Arc<WorkerToken>) {
    token.tid.store(unsafe { libc::gettid() }, Ordering::Release);
    tune_bg_thread(0);
    bg_session(&token);
    token.done.store(true, Ordering::Release);
}

/// Undo the background tuning of `tid`: normal policy, every allowed CPU.
fn boost_bg_thread(tid: i32) {
    unsafe {
        let p = libc::sched_param { sched_priority: 0 };
        libc::sched_setscheduler(tid, libc::SCHED_OTHER, &p);
    }
    if let Some(all) = current_affinity() {
        set_affinity(tid, &all);
    }
}

/// `SCHED_IDLE`, 1 ms timer slack, pinned off the game's LLC (if the machine has more than one).
/// `tid` 0 = the calling thread (the timer slack can only be set from the thread itself).
fn tune_bg_thread(tid: i32) {
    unsafe {
        if tid == 0 {
            libc::prctl(libc::PR_SET_TIMERSLACK, 1_000_000 as libc::c_ulong, 0, 0, 0);
        }
        let p = libc::sched_param { sched_priority: 0 };
        libc::sched_setscheduler(tid, libc::SCHED_IDLE, &p);
    }
    if let (Some(groups), Some(allowed)) = (llc_groups(), current_affinity()) {
        if let Some(cpus) = pick_bg_cpus(&groups, &allowed) {
            set_affinity(tid, &cpus);
        }
    }
}

/// CPUs grouped by shared L3 (`cache/index3/shared_cpu_list`), online CPUs only.
fn llc_groups() -> Option<Vec<Vec<usize>>> {
    let online = parse_cpu_list(fs::read_to_string("/sys/devices/system/cpu/online").ok()?.trim());
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for &c in &online {
        let l = fs::read_to_string(format!("/sys/devices/system/cpu/cpu{c}/cache/index3/shared_cpu_list")).ok()?;
        let g: Vec<usize> = parse_cpu_list(l.trim()).into_iter().filter(|x| online.contains(x)).collect();
        if !g.is_empty() && !groups.contains(&g) {
            groups.push(g);
        }
    }
    Some(groups)
}

/// `"0-7,16"` -> `[0..=7, 16]`.
pub fn parse_cpu_list(s: &str) -> Vec<usize> {
    let mut v = Vec::new();
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.parse::<usize>(), b.parse::<usize>()) {
                    v.extend(a..=b.min(a + 4096));
                }
            }
            None => {
                if let Ok(a) = part.parse() {
                    v.push(a);
                }
            }
        }
    }
    v
}

/// The bg thread's CPUs: every allowed CPU outside the game's LLC (the one holding CPU 0, the
/// CCD `nfua-sched` isolates games on). `None` on single-LLC machines (laptops) or if that would
/// leave nothing.
pub fn pick_bg_cpus(groups: &[Vec<usize>], allowed: &[usize]) -> Option<Vec<usize>> {
    if groups.len() < 2 {
        return None;
    }
    let game = groups.iter().find(|g| g.contains(&0)).unwrap_or(&groups[0]);
    let v: Vec<usize> = allowed.iter().copied().filter(|c| !game.contains(c)).collect();
    (!v.is_empty()).then_some(v)
}

fn current_affinity() -> Option<Vec<usize>> {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return None;
        }
        Some((0..libc::CPU_SETSIZE as usize).filter(|&c| libc::CPU_ISSET(c, &set)).collect())
    }
}

fn set_affinity(tid: i32, cpus: &[usize]) {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        for &c in cpus.iter().filter(|&&c| c < libc::CPU_SETSIZE as usize) {
            libc::CPU_SET(c, &mut set);
        }
        libc::sched_setaffinity(tid, std::mem::size_of::<libc::cpu_set_t>(), &set);
    }
}

// ---------------------------------------------------------------------------------------------
// Benchmark summary + CSV (frametime-weighted math shared with `ow_ab_compare.py`)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct FrameSummary {
    pub frames: usize,
    pub duration_s: f64,
    pub avg_fps: f64,
    pub low_1_fps: f64,
    pub low_01_fps: f64,
    pub p03_ms: f64,
    pub min_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub p999_ms: f64,
    pub max_ms: f64,
    pub h8: usize,
    pub h10: usize,
    pub h16: usize,
}

/// Exact same frametime-weighted math as `ow_ab_compare.py`.
pub fn compute_summary(fts_ms: &[f64]) -> FrameSummary {
    let n = fts_ms.len();
    if n == 0 {
        return FrameSummary {
            frames: 0,
            duration_s: 0.0,
            avg_fps: 0.0,
            low_1_fps: 0.0,
            low_01_fps: 0.0,
            p03_ms: 0.0,
            min_ms: 0.0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            p999_ms: 0.0,
            max_ms: 0.0,
            h8: 0,
            h10: 0,
            h16: 0,
        };
    }
    let total_ms: f64 = fts_ms.iter().sum();
    let avg_fps = if total_ms > 0.0 {
        (n as f64) * 1000.0 / total_ms
    } else {
        0.0
    };
    let mut sorted = fts_ms.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));

    let k1 = ((n as f64) * 0.01).ceil().max(1.0) as usize;
    let k01 = ((n as f64) * 0.001).ceil().max(1.0) as usize;
    let mean_w1 = sorted[n - k1..].iter().sum::<f64>() / (k1 as f64);
    let mean_w01 = sorted[n - k01..].iter().sum::<f64>() / (k01 as f64);
    let pct = |p: f64| -> f64 {
        let idx = ((n as f64) * p).ceil().max(1.0) as usize - 1;
        sorted[idx.min(n - 1)]
    };

    FrameSummary {
        frames: n,
        duration_s: total_ms / 1000.0,
        avg_fps,
        low_1_fps: if mean_w1 > 0.0 { 1000.0 / mean_w1 } else { 0.0 },
        low_01_fps: if mean_w01 > 0.0 { 1000.0 / mean_w01 } else { 0.0 },
        p03_ms: pct(0.03),
        min_ms: sorted[0],
        p50_ms: pct(0.50),
        p95_ms: pct(0.95),
        p99_ms: pct(0.99),
        p999_ms: pct(0.999),
        max_ms: sorted[n - 1],
        h8: fts_ms.iter().filter(|&&x| x > 8.0).count(),
        h10: fts_ms.iter().filter(|&&x| x > 10.0).count(),
        h16: fts_ms.iter().filter(|&&x| x > 16.67).count(),
    }
}

fn format_timestamp_ymd_hms() -> String {
    let mut t: libc::time_t = 0;
    unsafe { libc::time(&mut t) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Strictly sanitize any command-supplied tag into a single safe filename stem (zero traversal!).
pub fn sanitize_tag(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        .take(64)
        .collect();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

fn create_unique_file(dir: &Path, stem: &str, ext: &str) -> std::io::Result<(PathBuf, File)> {
    let pid = std::process::id();
    for attempt in 0..32u32 {
        let name = if attempt == 0 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem}_{pid}_{attempt}.{ext}")
        };
        let p = dir.join(name);
        match OpenOptions::new().write(true).create_new(true).mode(0o644).open(&p) {
            Ok(f) => return Ok((p, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate unique benchmark output file",
    ))
}

pub fn write_mangohud_csv(
    out_dir: &Path,
    tag: &str,
    meta: &HostMeta,
    frames: &[(u64, u64)],
    snaps: &[(u64, TelemetrySnap)],
) -> std::io::Result<(PathBuf, FrameSummary)> {
    write_mangohud_csv_ext(out_dir, tag, meta, frames, snaps, false)
}

/// Like [`write_mangohud_csv`]; `truncated` adds a `Truncated` column to the summary file.
pub fn write_mangohud_csv_ext(
    out_dir: &Path,
    tag: &str,
    meta: &HostMeta,
    frames: &[(u64, u64)],
    snaps: &[(u64, TelemetrySnap)],
    truncated: bool,
) -> std::io::Result<(PathBuf, FrameSummary)> {
    fs::create_dir_all(out_dir)?;
    let safe_tag = sanitize_tag(tag, "vulkan_app");
    let ts = format_timestamp_ymd_hms();
    let stem = format!("{safe_tag}_{ts}");
    let (csv_path, f) = create_unique_file(out_dir, &stem, "csv")?;
    let sum_stem = csv_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&stem)
        .to_string();
    let sum_path = out_dir.join(format!("{sum_stem}_summary.csv"));

    let mut fts_ms = Vec::with_capacity(frames.len());
    {
        let mut w = BufWriter::with_capacity(256 * 1024, f);
        writeln!(w, "os,cpu,gpu,ram,kernel,driver,cpuscheduler")?;
        writeln!(
            w,
            "{},{},{},{},{},{},{}",
            meta.os_name.replace(',', " "),
            meta.cpu_name.replace(',', " "),
            meta.gpu_name.replace(',', " "),
            meta.ram_kib,
            meta.kernel.replace(',', " "),
            meta.driver.replace(',', " "),
            meta.governor.replace(',', " ")
        )?;
        writeln!(
            w,
            "fps,frametime,cpu_load,cpu_power,gpu_load,cpu_temp,gpu_temp,gpu_core_clock,gpu_mem_clock,gpu_vram_used,gpu_power,ram_used,swap_used,process_rss,cpu_mhz,elapsed"
        )?;

        let mut snap_idx = 0usize;
        let mut cur_snap = snaps.first().map(|s| s.1).unwrap_or_default();
        for &(dt_ns, elapsed_ns) in frames {
            while snap_idx + 1 < snaps.len() && snaps[snap_idx + 1].0 <= elapsed_ns {
                snap_idx += 1;
                cur_snap = snaps[snap_idx].1;
            }
            let ft_ms = (dt_ns as f64) / 1_000_000.0;
            let fps = if ft_ms > 0.0 { 1000.0 / ft_ms } else { 0.0 };
            fts_ms.push(ft_ms);
            writeln!(
                w,
                "{:.3},{:.5},{:.2},{:.2},{},{:.0},{},{},{},{:.4},{:.2},{:.4},0,0,{},{}",
                fps,
                ft_ms,
                cur_snap.cpu_load,
                if cur_snap.cpu_power_w.is_finite() { cur_snap.cpu_power_w } else { 0.0 },
                cur_snap.gpu_load,
                cur_snap.cpu_temp,
                cur_snap.gpu_temp,
                cur_snap.gpu_core_clock,
                cur_snap.gpu_mem_clock,
                cur_snap.gpu_vram_gib,
                cur_snap.gpu_power_w,
                cur_snap.ram_used_gib,
                cur_snap.cpu_mhz,
                elapsed_ns / 1000
            )?;
        }
        w.flush()?;
    }

    let summary = compute_summary(&fts_ms);
    let (avg_gpu_load, avg_cpu_load) = if snaps.is_empty() {
        (0.0, 0.0)
    } else {
        let g: f64 = snaps.iter().map(|s| s.1.gpu_load as f64).sum::<f64>() / (snaps.len() as f64);
        let c: f64 = snaps.iter().map(|s| s.1.cpu_load as f64).sum::<f64>() / (snaps.len() as f64);
        (g, c)
    };
    if let Ok(mut sf) = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&sum_path)
    {
        let _ = writeln!(sf, "0.1%,1%,97%,Min,Avg,Max,GPU_Load,CPU_Load,Frametime,Truncated");
        let _ = writeln!(
            sf,
            "{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.1},{:.1},{:.2},{}",
            summary.low_01_fps,
            summary.low_1_fps,
            if summary.p03_ms > 0.0 { 1000.0 / summary.p03_ms } else { 0.0 },
            if summary.max_ms > 0.0 { 1000.0 / summary.max_ms } else { 0.0 },
            summary.avg_fps,
            if summary.min_ms > 0.0 { 1000.0 / summary.min_ms } else { 0.0 },
            avg_gpu_load,
            avg_cpu_load,
            summary.p50_ms,
            u8::from(truncated)
        );
    }

    Ok((csv_path, summary))
}

fn format_status_done(path: &Path, sum: &FrameSummary, nvml: u8, nonce: &str, truncated: bool, lost: u64) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!(
        "DONE\tpath={}\tframes={}\tavg={:.2}\tlow1={:.2}\tlow01={:.2}\tp50={:.2}\tp95={:.2}\tp99={:.2}\tp999={:.2}\tmax={:.2}\th8={}\th10={}\th16={}\tnvml={}\ttruncated={}\tlost={}\tnonce={}\tts={}\n",
        path.display(),
        sum.frames,
        sum.avg_fps,
        sum.low_1_fps,
        sum.low_01_fps,
        sum.p50_ms,
        sum.p95_ms,
        sum.p99_ms,
        sum.p999_ms,
        sum.max_ms,
        sum.h8,
        sum.h10,
        sum.h16,
        nvml,
        u8::from(truncated),
        lost,
        nonce,
        ts
    )
}

/// DXVK (`d3d11`) is checked before `d3d12`: Proton DX11 games often map vkd3d's `d3d12.dll`
/// just to probe for D3D12 support.
pub fn classify_graphics_api(maps: &str) -> &'static str {
    let lower = maps.to_ascii_lowercase();
    if lower.contains("dxvk") || lower.contains("d3d11.dll") {
        return "DXVK";
    }
    if lower.contains("vkd3d") || lower.contains("d3d12") {
        return "VKD3D";
    }
    if lower.contains("zink") {
        return "GL";
    }
    "VULKAN"
}

// ---------------------------------------------------------------------------------------------
// inotify: own command directory + the config file
// ---------------------------------------------------------------------------------------------

/// A command arrives as a finished rename into our own directory.
const CMD_MASK: u32 = libc::IN_MOVED_TO;
/// Config: atomic replace (rename) or an in-place editor save.
const CFG_MASK: u32 = libc::IN_CLOSE_WRITE | libc::IN_MOVED_TO;

struct DirWatch {
    fd: i32,
    cmd_dir: Option<PathBuf>,
    cfg_dir: PathBuf,
    cfg_name: Vec<u8>,
    cmd_wd: i32,
    cfg_wd: i32,
}

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub struct WatchHits {
    pub cmd: bool,
    pub cfg: bool,
}

impl DirWatch {
    fn new(cfg_path: &Path) -> Option<Self> {
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if fd < 0 {
            return None;
        }
        let cfg_dir = cfg_path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
        let cfg_name = cfg_path.file_name().map(|n| n.as_bytes().to_vec()).unwrap_or_default();
        let mut w = Self {
            fd,
            cmd_dir: None,
            cfg_dir,
            cfg_name,
            cmd_wd: -1,
            cfg_wd: -1,
        };
        w.rewatch();
        Some(w)
    }

    fn add(fd: i32, dir: &Path, mask: u32) -> i32 {
        let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
            return -1;
        };
        unsafe { libc::inotify_add_watch(fd, c.as_ptr(), mask | libc::IN_ONLYDIR | libc::IN_DONT_FOLLOW) }
    }

    fn set_cmd_dir(&mut self, dir: Option<PathBuf>) {
        if self.cmd_wd >= 0 {
            unsafe { libc::inotify_rm_watch(self.fd, self.cmd_wd) };
            self.cmd_wd = -1;
        }
        self.cmd_dir = dir;
        self.rewatch();
    }

    fn rewatch(&mut self) {
        if self.cmd_wd < 0 {
            if let Some(d) = &self.cmd_dir {
                if ensure_private_dir(d) {
                    self.cmd_wd = Self::add(self.fd, d, CMD_MASK);
                }
            }
        }
        if self.cfg_wd < 0 && ensure_private_dir(&self.cfg_dir) {
            self.cfg_wd = Self::add(self.fd, &self.cfg_dir, CFG_MASK);
        }
    }

    fn healthy(&self) -> bool {
        self.cfg_wd >= 0 && (self.cmd_dir.is_none() || self.cmd_wd >= 0)
    }

    fn drain(&mut self) -> WatchHits {
        let mut hits = WatchHits::default();
        let mut buf = [0u64; 512]; // 4 KiB, 8-byte aligned for inotify_event
        loop {
            let n = unsafe { libc::read(self.fd, buf.as_mut_ptr() as *mut libc::c_void, std::mem::size_of_val(&buf)) };
            if n <= 0 {
                break;
            }
            let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, n as usize) };
            let h = parse_inotify_events(bytes, self.cmd_wd, self.cfg_wd, &self.cfg_name);
            hits.cmd |= h.cmd;
            hits.cfg |= h.cfg;
            if h_ignored(bytes, self.cmd_wd) {
                self.cmd_wd = -1;
            }
            if h_ignored(bytes, self.cfg_wd) {
                self.cfg_wd = -1;
            }
        }
        if !self.healthy() {
            self.rewatch();
            hits.cmd = true;
            hits.cfg = true;
        }
        hits
    }
}

impl Drop for DirWatch {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

const INOTIFY_HDR: usize = 16; // wd:i32, mask:u32, cookie:u32, len:u32

fn for_each_inotify_event(bytes: &[u8], mut f: impl FnMut(i32, u32, &[u8])) {
    let mut off = 0usize;
    while off + INOTIFY_HDR <= bytes.len() {
        let wd = i32::from_ne_bytes(bytes[off..off + 4].try_into().unwrap_or([0; 4]));
        let mask = u32::from_ne_bytes(bytes[off + 4..off + 8].try_into().unwrap_or([0; 4]));
        let len = u32::from_ne_bytes(bytes[off + 12..off + 16].try_into().unwrap_or([0; 4])) as usize;
        let name_end = (off + INOTIFY_HDR + len).min(bytes.len());
        let raw = &bytes[off + INOTIFY_HDR..name_end];
        let name = match raw.iter().position(|&b| b == 0) {
            Some(p) => &raw[..p],
            None => raw,
        };
        f(wd, mask, name);
        off += INOTIFY_HDR + len;
    }
}

/// Classify a raw inotify read buffer. Exposed for unit tests. Any finished `*.cmd` file in
/// our own command directory is a command; only the exact config file name counts as config.
pub fn parse_inotify_events(bytes: &[u8], cmd_wd: i32, cfg_wd: i32, cfg_name: &[u8]) -> WatchHits {
    let mut hits = WatchHits::default();
    for_each_inotify_event(bytes, |wd, mask, name| {
        if mask & libc::IN_Q_OVERFLOW != 0 {
            hits.cmd = true;
            hits.cfg = true;
            return;
        }
        if wd == cmd_wd && mask & CMD_MASK != 0 && name.ends_with(b".cmd") && !name.starts_with(b".") {
            hits.cmd = true;
        }
        if wd == cfg_wd && mask & CFG_MASK != 0 && name == cfg_name {
            hits.cfg = true;
        }
    });
    hits
}

fn h_ignored(bytes: &[u8], wd: i32) -> bool {
    let mut gone = false;
    for_each_inotify_event(bytes, |ewd, mask, _| {
        if ewd == wd && mask & libc::IN_IGNORED != 0 {
            gone = true;
        }
    });
    gone
}

/// `ppoll` timeout for the bg loop. `None` = block forever (0 wakeups/s).
#[derive(Clone, Copy, Debug, Default)]
pub struct WakePlan {
    pub active: bool,
    pub visible: bool,
    pub recording: bool,
    pub degraded_poll: bool,
    pub next_hud_ns: u64,
    pub next_tel_ns: u64,
    pub next_hb_ns: u64,
    pub rec_end_ns: u64,
    pub next_drain_ns: u64,
    pub toast_until_ns: u64,
    /// Staging was busy / a ring is missing the current frame (0 = nothing pending).
    pub retry_publish_ns: u64,
}

impl WakePlan {
    pub fn deadline(&self, now: u64) -> Option<u64> {
        let mut d: Option<u64> = None;
        let mut take = |t: u64| d = Some(d.map_or(t, |c: u64| c.min(t)));
        if self.active {
            if self.visible {
                take(self.next_hud_ns);
                take(self.next_tel_ns);
                take(self.next_hb_ns);
                if self.toast_until_ns != 0 {
                    take(self.toast_until_ns);
                }
                if self.retry_publish_ns != 0 {
                    take(self.retry_publish_ns);
                }
            }
            if self.recording {
                take(self.next_tel_ns);
                take(self.next_hb_ns);
                take(self.rec_end_ns);
                take(self.next_drain_ns);
            }
        }
        if self.degraded_poll {
            take(now.saturating_add(250_000_000));
        }
        d
    }
}

/// Block until a fd is readable or `deadline` passes. EINTR just returns early.
fn wait_events(fds: &mut [libc::pollfd], deadline: Option<u64>) {
    for p in fds.iter_mut() {
        p.revents = 0;
    }
    let ts;
    let tsp = match deadline {
        None => std::ptr::null(),
        Some(d) => {
            let rel = d.saturating_sub(monotonic_ns());
            ts = libc::timespec {
                tv_sec: (rel / 1_000_000_000) as libc::time_t,
                tv_nsec: (rel % 1_000_000_000) as libc::c_long,
            };
            &ts as *const libc::timespec
        }
    };
    unsafe {
        libc::ppoll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, tsp, std::ptr::null());
    }
}

fn drain_eventfd(fd: i32) {
    let mut v: u64 = 0;
    unsafe {
        libc::read(fd, &mut v as *mut u64 as *mut libc::c_void, 8);
    }
}

// ---------------------------------------------------------------------------------------------
// Background session
// ---------------------------------------------------------------------------------------------

struct Recording {
    reader: RecReader,
    frames: Vec<(u64, u64)>,
    snaps: Vec<(u64, TelemetrySnap)>,
    end_ns: u64,
    secs: u32,
    out_dir: PathBuf,
    tag: String,
    nonce: String,
    last_drain_ns: u64,
}

struct Bg {
    cache: Option<PathBuf>,
    cmd_dir: Option<PathBuf>,
    /// While active without a command directory: earliest time to try creating it again.
    cmd_retry_ns: u64,
    cfg_path: PathBuf,
    proc_tag: String,
    pid: u32,
    start_ticks: u64,

    cfg: HudConfig,
    last_cfg_mtime: Option<(i64, i64, u64, u64)>,
    collector: Option<TelemetryCollector>,
    last_tel: TelemetrySnap,
    sched_name: String,
    last_ack: String,

    /// Last rasterized frame (published) + the one being built.
    frame: Vec<u8>,
    spare: Vec<u8>,
    frame_bits: u64,
    gen: u64,
    dts: Vec<u64>,
    scratch: Vec<u64>,

    active: bool,
    rec: Option<Recording>,
    last_snap_ns: u64,
    last_hud_ns: u64,
    last_hb_ns: u64,
    last_extent: (u32, u32),
    toast_text: String,
    toast_until_ns: u64,
    retry_publish_ns: u64,
    capture: crate::capture_client::Client,
    /// `UiState::seq` + work bits of the last painted menu/toast frame.
    menu_key: Option<(u32, u32, u64)>,
}

impl Bg {
    fn new() -> Self {
        Self::with_paths(ipc::verified_cache_dir(), default_config_path())
    }

    fn with_paths(cache: Option<PathBuf>, cfg_path: PathBuf) -> Self {
        let cfg = HudConfig::load_from(&cfg_path);
        let pid = std::process::id();
        Self {
            cache,
            cmd_dir: None,
            cmd_retry_ns: 0,
            last_cfg_mtime: config_mtime(&cfg_path),
            cfg_path,
            proc_tag: proc_name_clean(),
            pid,
            start_ticks: ipc::proc_start_ticks(pid).unwrap_or(0),
            cfg,
            collector: None,
            last_tel: TelemetrySnap::default(),
            sched_name: String::new(),
            last_ack: String::new(),
            frame: Vec::new(),
            spare: Vec::new(),
            frame_bits: 0,
            gen: 0,
            dts: Vec::with_capacity(frames::LIVE_RING),
            scratch: Vec::with_capacity(frames::LIVE_RING),
            active: false,
            rec: None,
            last_snap_ns: 0,
            last_hud_ns: 0,
            last_hb_ns: 0,
            last_extent: (0, 0),
            toast_text: String::new(),
            toast_until_ns: 0,
            retry_publish_ns: 0,
            capture: crate::capture_client::Client::default(),
            menu_key: None,
        }
    }

    fn collector(&mut self) -> &mut TelemetryCollector {
        self.collector.get_or_insert_with(TelemetryCollector::new)
    }

    fn sample_telemetry(&mut self, now: u64) {
        self.last_tel = self.collector().sample();
        self.sched_name = read_active_scheduler();
        self.last_snap_ns = now;
    }

    fn live_stats(&mut self, now: u64, window_ns: u64) -> LiveStats {
        frames::live_window(now, window_ns, &mut self.dts);
        let last = frames::primary_last_present();
        let stalled = last == 0 || now.saturating_sub(last) > frames::STALL_NS;
        frames::live_stats(&self.dts, stalled, &mut self.scratch)
    }

    fn snapshot(&mut self, now: u64) -> HudSnapshot {
        let st = self.live_stats(now, frames::LIVE_WINDOW_NS);
        // At least two refresh intervals: every frame reaches the graph in some repaint.
        let graph_ms = graph_samples(&self.dts, 2 * self.cfg.refresh_interval_ns());
        let (sw, sh) = frames::primary_extent();
        let tel = self.last_tel;
        let (rec, el, total) = match &self.rec {
            Some(r) => (true, (now.saturating_sub(frames::rec_start_ns()) / 1_000_000_000) as u32, r.secs),
            None => (false, 0, self.cfg.bench_duration_s),
        };
        HudSnapshot {
            fps: st.fps as f32,
            avg_fps: st.avg_fps as f32,
            ft_ms: st.ft_ms as f32,
            min_ft_ms: st.min_ms as f32,
            max_ft_ms: st.max_ms as f32,
            low_1_fps: st.low_1_fps as f32,
            low_01_fps: st.low_01_fps as f32,
            api_name: api_name().to_string(),
            gpu_temp: tel.gpu_temp,
            gpu_load: tel.gpu_load,
            gpu_mhz: tel.gpu_core_clock,
            gpu_mem_mhz: tel.gpu_mem_clock,
            gpu_watts: tel.gpu_power_w,
            gpu_vram_gib: tel.gpu_vram_gib,
            gpu_vram_total_gib: tel.gpu_vram_total_gib,
            gpu_fan_pct: tel.gpu_fan_pct,
            cpu_temp: tel.cpu_temp.round().max(0.0) as u32,
            cpu_load: tel.cpu_load.round().clamp(0.0, 100.0) as u32,
            cpu_mhz: tel.cpu_mhz,
            cpu_watts: tel.cpu_power_w,
            ram_used_gib: tel.ram_used_gib,
            ram_total_gib: tel.ram_total_gib,
            scheduler: self.sched_name.clone(),
            resolution: format!("{sw}x{sh}"),
            clock_hm: format_local_clock_hm(),
            recording: rec,
            rec_elapsed_s: el,
            rec_total_s: total,
            toast_text: self.toast_text.clone(),
            graph_ms,
        }
    }

    /// Rasterize, then publish into the staging rings if the pixels or geometry changed.
    fn repaint(&mut self, now: u64) {
        self.last_hud_ns = now;
        let snap = self.snapshot(now);
        let (sw, sh) = frames::primary_extent();
        let plan = plan_hud(&self.cfg, &snap, sw, sh);
        let need = plan.w as usize * plan.h as usize * 4;
        self.spare.clear();
        self.spare.resize(need, 0);
        render_hud_scaled(&mut self.spare, plan.scale, &snap, &plan.cfg);
        let layout = HudLayoutInfo {
            w: plan.w,
            h: plan.h,
            rep: plan.scale.rep(),
            position: self.cfg.position,
            off_x_px: plan.scale.offset_px(self.cfg.offset_x),
            off_y_px: plan.scale.offset_px(self.cfg.offset_y),
        };
        let bits = pack_layout(layout);
        if self.gen == 0 || bits != self.frame_bits || self.spare != self.frame {
            std::mem::swap(&mut self.frame, &mut self.spare);
            self.frame_bits = bits;
            self.gen += 1;
            HUD_LAYOUT_BITS.store(bits, Ordering::Release);
        }
        self.publish(now);
    }

    /// Paint the Alt+Z bar or a toast (instead of the HUD) when the daemon shows one.
    /// Returns `true` while the menu owns the overlay texture.
    fn paint_menu(&mut self, now: u64) -> bool {
        let Some(page) = crate::capture::ctl() else {
            if self.menu_key.take().is_some() {
                self.gen += 1;
                self.repaint_or_clear(now);
            }
            return false;
        };
        let work = page.present_work.load(Ordering::Acquire);
        let toast = page.toast().filter(|(t, until)| !t.is_empty() && *until > now);
        let menu = work & nfua_capture_proto::ctl::WORK_MENU != 0;
        if !menu && toast.is_none() {
            if self.menu_key.take().is_some() {
                set_menu_visible(false);
                // Back to the HUD (or nothing): force a fresh generation.
                self.gen += 1;
                self.repaint_or_clear(now);
            }
            return false;
        }
        set_menu_visible(true);
        let seq = page.ui.seq.load(Ordering::Acquire);
        // The record timer changes once a second.
        let rec_s = page.ui.rec_start_ns.load(Ordering::Relaxed);
        let tick = if rec_s != 0 { now.saturating_sub(rec_s) / 1_000_000_000 } else { 0 };
        let key = (seq, work & (nfua_capture_proto::ctl::WORK_MENU | nfua_capture_proto::ctl::WORK_TOAST), tick);
        if self.menu_key == Some(key) && self.gen != 0 && !upload::lagging(self.gen) {
            return true;
        }
        self.menu_key = Some(key);
        let (sw, sh) = frames::primary_extent();
        let title = crate::menu_draw::title_line(&self.proc_tag, api_name(), sw, sh);
        let frame = if menu {
            crate::menu_draw::render_menu(page, sw, sh, &title, now)
        } else {
            let (t, _) = toast.unwrap_or_default();
            crate::menu_draw::render_toast(&t, sw, sh)
        };
        self.frame = frame.rgba;
        self.frame_bits = pack_layout(frame.layout);
        self.gen += 1;
        HUD_LAYOUT_BITS.store(self.frame_bits, Ordering::Release);
        self.publish(now);
        true
    }

    /// Next time the menu/toast frame must change on its own (toast expiry, record timer).
    fn menu_deadline(&self) -> Option<u64> {
        let page = crate::capture::ctl()?;
        self.menu_key?;
        let until = page.ui.toast_until_ns.load(Ordering::Relaxed);
        let now = monotonic_ns();
        let rec = page.ui.rec_start_ns.load(Ordering::Relaxed);
        let mut d = if until > now { Some(until) } else { None };
        if rec != 0 && page.present_work.load(Ordering::Relaxed) & nfua_capture_proto::ctl::WORK_MENU != 0 {
            let next_s = now + 1_000_000_000 - (now.saturating_sub(rec) % 1_000_000_000);
            d = Some(d.map_or(next_s, |x: u64| x.min(next_s)));
        }
        d
    }

    /// After the menu closes: repaint the HUD if it is visible, else publish an empty frame.
    fn repaint_or_clear(&mut self, now: u64) {
        if hud_visible() {
            self.repaint(now);
        } else {
            set_menu_visible(false);
        }
    }

    fn publish(&mut self, now: u64) {
        if self.gen == 0 {
            return;
        }
        let l = upload::unpack_layout(self.frame_bits).unwrap_or(HudLayoutInfo {
            w: 0,
            h: 0,
            rep: 1,
            position: self.cfg.position,
            off_x_px: 0,
            off_y_px: 0,
        });
        let rep = upload::publish(&self.frame, l.w, l.h, self.frame_bits, self.gen);
        self.retry_publish_ns = if rep.busy || upload::lagging(self.gen) { now + PUBLISH_RETRY_NS } else { 0 };
    }

    fn write_live(&mut self, state: &'static str) {
        let now = monotonic_ns();
        // The heartbeat deadline advances even when there is nowhere to write it (cache dir not
        // private, e.g. owned by root): otherwise it stays in the past and the bg loop never sleeps.
        self.last_hb_ns = now;
        let Some(cache) = self.cache.clone() else { return };
        let fps = self.live_stats(now, 1_000_000_000).fps;
        let (sw, sh) = frames::primary_extent();
        let mode = frames::primary_active_mode();
        let hb = ipc::format_heartbeat(&HeartbeatFields {
            state,
            pid: self.pid,
            start: self.start_ticks,
            proc_name: self.proc_tag.clone(),
            api: api_name(),
            fps,
            nvml: self.collector.as_ref().map(|c| c.has_nvml()).unwrap_or(false),
            hud: hud_visible(),
            rec: self.rec.is_some(),
            preset: self.cfg.preset,
            limit: FPS_LIMIT_TARGET.load(Ordering::Relaxed),
            presents: TOTAL_PRESENTS.load(Ordering::Relaxed),
            sw,
            sh,
            s2: self.cfg.resolve_scale2(sw, sh),
            zoom: crate::config::snap_zoom(self.cfg.zoom_pct),
            build: crate::BUILD_ID,
            vsync: vsync_mode(),
            vsync_active: if mode < 0 { "app" } else { VsyncMode::present_mode_name(mode) },
            ack: self.last_ack.clone(),
        });
        let _ = ipc::write_atomic_private(&ipc::live_path(&cache, self.pid), &hb);
    }

    fn write_status(&self, body: &str) {
        if let Some(cache) = &self.cache {
            let _ = ipc::write_atomic_private(&ipc::status_path(cache, self.pid), body);
        }
    }

    fn set_visible(&mut self, vis: bool, now: u64) {
        let was = HUD_VISIBLE.swap(vis, Ordering::AcqRel);
        if vis && !was {
            // Fresh numbers immediately, then the configured cadence takes over.
            self.sample_telemetry(now);
            self.repaint(now);
        }
    }

    fn apply_config(&mut self, new_cfg: HudConfig, now: u64) {
        let old_vis_cfg = self.cfg.hud_visible;
        FPS_LIMIT_TARGET.store(new_cfg.fps_limit, Ordering::Relaxed);
        set_vsync_mode_live(new_cfg.vsync);
        let vis_edge = new_cfg.hud_visible != old_vis_cfg;
        self.cfg = new_cfg;
        if vis_edge {
            self.set_visible(self.cfg.hud_visible, now);
        }
        if hud_visible() {
            self.repaint(now);
        }
    }

    fn reload_config_if_changed(&mut self, now: u64, force: bool) -> bool {
        let cur = config_mtime(&self.cfg_path);
        if !force && cur == self.last_cfg_mtime {
            return false;
        }
        self.last_cfg_mtime = cur;
        if let Some(new_cfg) = HudConfig::try_load_from(&self.cfg_path) {
            self.apply_config(new_cfg, now);
            return true;
        }
        false
    }

    /// Persist one field change under the config lock, then apply it.
    fn update_config(&mut self, now: u64, f: impl FnOnce(&mut HudConfig)) {
        match HudConfig::update_locked(&self.cfg_path, f) {
            Ok(saved) => {
                self.last_cfg_mtime = config_mtime(&self.cfg_path);
                self.apply_config(saved, now);
            }
            Err(e) => eprintln!("nfua-hud: config update failed: {e}"),
        }
    }

    fn start_recording(&mut self, arg1: &str, arg2: &str, arg3: &str, nonce: &str) {
        if self.rec.is_some() {
            // Never silently replace a running capture (its nonce would never complete).
            self.write_status(&format!("ERROR\tmsg=busy: a benchmark is already recording\tnonce={nonce}\n"));
            return;
        }
        let secs: u32 = arg1.parse().unwrap_or(self.cfg.bench_duration_s).clamp(1, 300);
        let out_dir = if arg2 == "-" && !self.cfg.bench_out_dir.is_empty() {
            PathBuf::from(&self.cfg.bench_out_dir)
        } else if arg2 == "-" {
            default_logs_dir()
        } else {
            PathBuf::from(arg2)
        };
        let tag = if arg3 == "-" { self.proc_tag.clone() } else { sanitize_tag(arg3, &self.proc_tag) };
        self.toast_text.clear();
        self.toast_until_ns = 0;
        self.collector().refresh_governor();
        let t0 = monotonic_ns();
        self.sample_telemetry(t0);
        let start = monotonic_ns();
        let reader = frames::rec_begin(start);
        self.rec = Some(Recording {
            reader,
            frames: Vec::with_capacity((secs as usize * 240).min(MAX_BENCH_FRAMES)),
            snaps: vec![(0, self.last_tel)],
            end_ns: start + secs as u64 * 1_000_000_000,
            secs,
            out_dir,
            tag: tag.clone(),
            nonce: nonce.to_string(),
            last_drain_ns: start,
        });
        self.last_snap_ns = start;
        if hud_visible() {
            self.repaint(start);
        }
        let nvml = u8::from(self.collector().has_nvml());
        self.write_status(&format!(
            "RECORDING\tpid={}\tproc={}\tsecs={}\tnvml={}\tnonce={}\n",
            self.pid, tag, secs, nvml, nonce
        ));
    }

    fn drain_recording(&mut self, now: u64, finish: bool) {
        if let Some(r) = self.rec.as_mut() {
            frames::rec_drain(&mut r.reader, &mut r.frames, MAX_BENCH_FRAMES, finish);
            r.last_drain_ns = now;
        }
    }

    fn finish_recording(&mut self) {
        frames::rec_stop();
        // Let an in-flight present publish its slot, then take everything.
        std::thread::sleep(Duration::from_millis(2));
        self.drain_recording(monotonic_ns(), true);
        let Some(r) = self.rec.take() else { return };
        let truncated = r.reader.lost > 0;
        let meta = self.collector().meta.clone();
        let nvml = u8::from(self.collector().has_nvml());
        let res = write_mangohud_csv_ext(&r.out_dir, &r.tag, &meta, &r.frames, &r.snaps, truncated);
        let now = monotonic_ns();
        match res {
            Ok((csv_path, sum)) => {
                if self.cfg.show_bench_toast {
                    self.toast_text = format!(
                        "AVG {:.0}  1% {:.0}  0.1% {:.0}  MAX {:.1}ms",
                        sum.avg_fps, sum.low_1_fps, sum.low_01_fps, sum.max_ms
                    );
                    self.toast_until_ns = now.saturating_add(8_000_000_000);
                }
                self.write_status(&format_status_done(&csv_path, &sum, nvml, &r.nonce, truncated, r.reader.lost));
            }
            Err(e) => self.write_status(&format!("ERROR\tmsg={e}\tnonce={}\n", r.nonce)),
        }
        if hud_visible() {
            self.repaint(now);
        }
    }

    /// Execute every queued command. Returns `true` if any ran.
    fn process_cmds(&mut self, now: u64) -> bool {
        let Some(dir) = self.cmd_dir.clone() else { return false };
        let cmds = ipc::drain_cmds(&dir);
        let any = !cmds.is_empty();
        for c in cmds {
            match c.action.as_str() {
                "toggle" => {
                    let vis = !hud_visible();
                    self.set_visible(vis, now);
                }
                "show" => self.set_visible(true, now),
                "hide" => self.set_visible(false, now),
                "ping" => {}
                // The capture daemon started: connect to it now.
                "capture-connect" => self.capture.request_connect(),
                "reload" => {
                    self.reload_config_if_changed(now, true);
                }
                "preset" => {
                    let next = HudPreset::parse_name(&c.arg1).unwrap_or_else(|| self.cfg.preset.next());
                    let next = if c.arg1 == "next" { self.cfg.preset.next() } else { next };
                    self.update_config(now, |cfg| cfg.apply_preset(next));
                }
                "fps-limit" | "limit" => {
                    if let Ok(val) = c.arg1.parse::<u32>() {
                        let lim = if val == 0 { 0 } else { val.clamp(24, 1000) };
                        self.update_config(now, |cfg| cfg.fps_limit = lim);
                    }
                }
                "vsync" => {
                    if let Some(mode) = VsyncMode::parse_name(&c.arg1) {
                        self.update_config(now, |cfg| cfg.vsync = mode);
                    }
                }
                "record-toggle" if self.rec.is_some() => {
                    if let Some(r) = self.rec.as_mut() {
                        r.end_ns = now;
                    }
                }
                "stop" => {
                    if let Some(r) = self.rec.as_mut() {
                        r.end_ns = now;
                    }
                }
                "record" | "record-toggle" => self.start_recording(&c.arg1, &c.arg2, &c.arg3, &c.nonce),
                _ => {}
            }
            self.last_ack = c.nonce;
        }
        any
    }

    fn plan(&self, degraded: bool) -> WakePlan {
        let interval = self.cfg.refresh_interval_ns();
        WakePlan {
            active: self.active,
            visible: hud_visible(),
            recording: self.rec.is_some(),
            degraded_poll: degraded,
            next_hud_ns: self.last_hud_ns.saturating_add(interval),
            next_tel_ns: self.last_snap_ns.saturating_add(TELEMETRY_PERIOD_NS),
            next_hb_ns: self.last_hb_ns.saturating_add(HEARTBEAT_PERIOD_NS),
            rec_end_ns: self.rec.as_ref().map(|r| r.end_ns).unwrap_or(0),
            next_drain_ns: self.rec.as_ref().map(|r| r.last_drain_ns + REC_DRAIN_PERIOD_NS).unwrap_or(0),
            toast_until_ns: if self.toast_text.is_empty() { 0 } else { self.toast_until_ns },
            retry_publish_ns: self.retry_publish_ns,
        }
    }

    /// Periodic work, only reached when the plan had a deadline (visible or recording).
    fn tick(&mut self, now: u64) {
        let vis = hud_visible();
        let rec = self.rec.is_some();
        if !(vis || rec) {
            return;
        }
        let mut dirty = false;
        if !self.toast_text.is_empty() && now >= self.toast_until_ns {
            self.toast_text.clear();
            self.toast_until_ns = 0;
            dirty = true;
        }
        let ext = frames::primary_extent();
        if ext != self.last_extent {
            self.last_extent = ext;
            dirty = true;
        }
        if now >= self.last_snap_ns.saturating_add(TELEMETRY_PERIOD_NS) {
            self.sample_telemetry(now);
            if let Some(r) = self.rec.as_mut() {
                r.snaps.push((now.saturating_sub(frames::rec_start_ns()), self.last_tel));
            }
        }
        if rec && self.rec.as_ref().is_some_and(|r| now >= r.last_drain_ns + REC_DRAIN_PERIOD_NS) {
            self.drain_recording(now, false);
        }
        if vis && (dirty || now >= self.last_hud_ns.saturating_add(self.cfg.refresh_interval_ns())) {
            self.repaint(now);
        } else if vis && self.retry_publish_ns != 0 && now >= self.retry_publish_ns {
            self.publish(now);
        }
        if now >= self.last_hb_ns.saturating_add(HEARTBEAT_PERIOD_NS) {
            self.write_live("READY");
        }
    }

    /// First present: create our private command directory, then announce ourselves.
    fn activate(&mut self, watch: Option<&mut DirWatch>) {
        self.active = true;
        let now = monotonic_ns();
        self.open_cmd_dir(watch, now);
        self.reload_config_if_changed(now, false);
        if hud_visible() {
            self.sample_telemetry(now);
            self.repaint(now);
        }
        self.write_live("READY");
    }

    /// Create our private `cmd/<pid>/` (replacing a legacy v3 `cmd` file) and watch it. On
    /// failure the next attempt rides on a later wake-up, at most once per heartbeat period, so a
    /// hidden idle HUD still never wakes just for this.
    fn open_cmd_dir(&mut self, watch: Option<&mut DirWatch>, now: u64) -> bool {
        let Some(cache) = &self.cache else { return false };
        let d = ipc::cmd_dir(cache, self.pid);
        let _ = ipc::remove_cmd_dir(&d); // a previous session's leftovers never replay
        if ipc::ensure_cmd_root(cache) && ensure_private_dir(&d) {
            self.cmd_dir = Some(d);
            self.cmd_retry_ns = 0;
        } else {
            self.cmd_retry_ns = now.saturating_add(HEARTBEAT_PERIOD_NS);
        }
        if let Some(w) = watch {
            w.set_cmd_dir(self.cmd_dir.clone());
        }
        self.cmd_dir.is_some()
    }

    /// Retry [`Self::open_cmd_dir`] if activation could not create the directory.
    fn retry_cmd_dir(&mut self, watch: Option<&mut DirWatch>, now: u64) -> bool {
        if !self.active || self.cmd_dir.is_some() || self.cache.is_none() || now < self.cmd_retry_ns {
            return false;
        }
        self.open_cmd_dir(watch, now)
    }

    fn park(&mut self) {
        if self.rec.is_some() {
            self.finish_recording();
        }
        if self.active {
            self.write_live("PARKED");
        }
        if let Some(d) = self.cmd_dir.take() {
            let _ = ipc::remove_cmd_dir(&d);
        }
    }
}

fn bg_session(token: &WorkerToken) {
    let wfd = wake_fd();
    if wfd < 0 {
        return;
    }
    let mut bg = Bg::new();
    // Config may have changed between the device-thread seed and now.
    set_vsync_mode_live(bg.cfg.vsync);
    FPS_LIMIT_TARGET.store(bg.cfg.fps_limit, Ordering::Relaxed);
    let mut watch = DirWatch::new(&bg.cfg_path);
    let mut pfds = [
        libc::pollfd { fd: wfd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: watch.as_ref().map(|w| w.fd).unwrap_or(-1), events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: -1, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: -1, events: libc::POLLIN, revents: 0 },
    ];

    loop {
        // Activate on the first present (pure Vulkan helper processes that never present stay silent).
        if !bg.active && TOTAL_PRESENTS.load(Ordering::Relaxed) > 0 && token.running() {
            bg.activate(watch.as_mut());
            bg.process_cmds(monotonic_ns());
            // First present: reach the capture daemon if one runs (no later wake-up is due).
            bg.capture.maintain();
        }
        let now = monotonic_ns();
        let degraded = watch.as_ref().is_none_or(|w| !w.healthy());
        let mut deadline = bg.plan(degraded).deadline(now);
        // A toast ends on its own: wake once at its expiry (only while one is showing).
        if let Some(t) = bg.menu_deadline() {
            deadline = Some(deadline.map_or(t, |d| d.min(t)));
        }
        // Layer-signalled copies still waiting for their fences: look again in 1 ms.
        if bg.capture.frames_pending() {
            let t = now + 1_000_000;
            deadline = Some(deadline.map_or(t, |d| d.min(t)));
        }
        let [sfd, ufd] = bg.capture.poll_fds();
        pfds[2].fd = sfd;
        pfds[3].fd = ufd;
        if deadline.is_none_or(|d| d > now) {
            wait_events(&mut pfds, deadline);
        }
        if pfds[2].fd >= 0 && pfds[2].revents != 0 {
            bg.capture.on_socket(pfds[2].revents);
        }
        if pfds[3].fd >= 0 && pfds[3].revents & libc::POLLIN != 0 {
            bg.capture.on_ui();
        }
        if pfds[0].revents & libc::POLLIN != 0 {
            drain_eventfd(wfd);
        }
        let hits = match watch.as_mut() {
            Some(w) if pfds[1].revents & libc::POLLIN != 0 || !w.healthy() => w.drain(),
            Some(_) => WatchHits::default(),
            // No inotify (fd limit): poll on the 250 ms degraded cadence.
            None => WatchHits { cmd: true, cfg: true },
        };

        if token.should_exit() {
            bg.park();
            return;
        }
        if !bg.active {
            continue;
        }
        let now = monotonic_ns();
        let mut announce = false;
        if bg.retry_cmd_dir(watch.as_mut(), now) {
            announce = true;
        }
        if hits.cfg && bg.reload_config_if_changed(now, false) {
            announce = true;
        }
        if hits.cmd && bg.process_cmds(now) {
            announce = true;
        }
        // After the commands: a `capture-connect` from a freshly started daemon connects now.
        bg.capture.maintain();
        // Frames copied on a driver without exportable timelines (rare): finish them here, a
        // few short rounds at most (a fence that never signals is polled again next wake-up).
        for _ in 0..4 {
            if !bg.capture.complete_frames() {
                break;
            }
        }
        // The daemon's Alt+Z bar / toast owns the overlay texture while it shows.
        let menu = bg.paint_menu(now);
        // A new staging ring (new swapchain / texture) wants the current frame right away.
        if (hud_visible() || menu) && bg.gen != 0 && upload::lagging(bg.gen) {
            bg.publish(now);
        }
        if !menu {
            bg.tick(now);
        }
        if bg.rec.as_ref().is_some_and(|r| now >= r.end_ns) {
            bg.finish_recording();
            announce = true;
        }
        if announce {
            bg.write_live("READY");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn stopping_worker_is_revived_or_exits_never_both() {
        // Revived before it reached its check point: keeps running, never exits.
        let t = WorkerToken::new();
        t.request_stop();
        assert!(!t.running());
        assert!(t.try_revive());
        assert!(t.running() && !t.should_exit());
        // Worker saw the stop first: revival fails, so a fresh worker may be started.
        let t = WorkerToken::new();
        t.request_stop();
        assert!(t.should_exit());
        assert!(!t.try_revive(), "an exiting worker is never revived");
        assert!(t.should_exit(), "exit is sticky");
        // A running worker is not revived (nothing to take back).
        let t = WorkerToken::new();
        assert!(!t.try_revive() && !t.should_exit());
    }

    #[test]
    fn heartbeat_without_cache_dir_still_advances_the_deadline() {
        // A root-owned / foreign cache dir makes `verified_cache_dir()` return `None`.
        let mut bg = Bg::with_paths(None, PathBuf::from("/nonexistent/nfua-hud-test/config.conf"));
        bg.write_live("READY");
        let now = monotonic_ns();
        assert!(bg.last_hb_ns > 0 && bg.last_hb_ns <= now, "deadline moved forward");
        assert!(bg.last_hb_ns.saturating_add(HEARTBEAT_PERIOD_NS) > now, "next heartbeat is in the future: the loop sleeps");
    }

    #[test]
    fn activation_migrates_a_legacy_cmd_file_and_receives_commands() {
        let cache = std::env::temp_dir().join(format!("nfua-hud-rec-legacy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&cache);
        assert!(ensure_private_dir(&cache));
        fs::write(ipc::cmd_root(&cache), "toggle\n").unwrap();
        let mut bg = Bg::with_paths(Some(cache.clone()), PathBuf::from("/nonexistent/nfua-hud-test/config.conf"));
        bg.activate(None);
        let dir = bg.cmd_dir.clone().expect("cmd dir after migrating the v3 file");
        assert_eq!(dir, ipc::cmd_dir(&cache, bg.pid));
        let m = fs::symlink_metadata(ipc::cmd_root(&cache)).unwrap();
        assert!(m.file_type().is_dir() && m.mode() & 0o777 == 0o700);
        let n = ipc::send_cmd(&cache, bg.pid, "ping", "-", "-", "-").unwrap();
        assert!(bg.process_cmds(monotonic_ns()));
        assert_eq!(bg.last_ack, n, "the command was executed");
        bg.park();
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn missing_cmd_dir_is_retried_on_a_later_wakeup() {
        let cache = std::env::temp_dir().join(format!("nfua-hud-rec-retry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&cache);
        assert!(ensure_private_dir(&cache));
        // Something we must not remove (a symlink) blocks `cmd/` at first.
        std::os::unix::fs::symlink("/nonexistent-nfua-hud-target", ipc::cmd_root(&cache)).unwrap();
        let mut bg = Bg::with_paths(Some(cache.clone()), PathBuf::from("/nonexistent/nfua-hud-test/config.conf"));
        bg.activate(None);
        assert!(bg.cmd_dir.is_none());
        let now = monotonic_ns();
        assert!(!bg.retry_cmd_dir(None, now), "rate limited to the heartbeat period");
        fs::remove_file(ipc::cmd_root(&cache)).unwrap();
        assert!(bg.retry_cmd_dir(None, now + HEARTBEAT_PERIOD_NS + 1));
        assert!(bg.cmd_dir.as_deref().is_some_and(Path::is_dir));
        assert!(!bg.retry_cmd_dir(None, now + 10 * HEARTBEAT_PERIOD_NS), "nothing to do once open");
        bg.park();
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn hidden_idle_plan_blocks_forever() {
        // Hidden + not recording -> no deadline at all (ppoll timeout = -1, 0 wakeups/s).
        let p = WakePlan {
            active: true,
            visible: false,
            recording: false,
            degraded_poll: false,
            next_hud_ns: 5,
            next_tel_ns: 5,
            next_hb_ns: 5,
            rec_end_ns: 5,
            next_drain_ns: 5,
            toast_until_ns: 5,
            retry_publish_ns: 5,
        };
        assert_eq!(p.deadline(1_000), None);
        let p2 = WakePlan { active: false, visible: true, ..p };
        assert_eq!(p2.deadline(1_000), None, "not presenting yet: silent");
        let p3 = WakePlan {
            active: true,
            visible: true,
            next_hud_ns: 100,
            next_tel_ns: 500,
            next_hb_ns: 1000,
            toast_until_ns: 0,
            retry_publish_ns: 0,
            ..p
        };
        assert_eq!(p3.deadline(0), Some(100));
        let p4 = WakePlan {
            active: true,
            visible: false,
            recording: true,
            next_hud_ns: 1,
            next_tel_ns: 500,
            next_hb_ns: 1000,
            rec_end_ns: 300,
            next_drain_ns: 250,
            ..p
        };
        assert_eq!(p4.deadline(0), Some(250), "hidden recording drains, never repaints");
    }

    #[test]
    fn default_state_is_hidden() {
        assert!(!HudConfig::default().hud_visible);
        assert!(!HUD_VISIBLE.load(Ordering::Relaxed) || SEED.get().is_some());
    }

    #[test]
    fn inotify_parser_only_counts_own_commands_and_config() {
        fn ev(wd: i32, mask: u32, name: &str) -> Vec<u8> {
            let mut nb = name.as_bytes().to_vec();
            nb.push(0);
            while !nb.len().is_multiple_of(16) {
                nb.push(0);
            }
            let mut v = Vec::new();
            v.extend_from_slice(&wd.to_ne_bytes());
            v.extend_from_slice(&mask.to_ne_bytes());
            v.extend_from_slice(&0u32.to_ne_bytes());
            v.extend_from_slice(&(nb.len() as u32).to_ne_bytes());
            v.extend_from_slice(&nb);
            v
        }
        // Temp file finished in the command dir, our own config temp: nothing.
        let mut buf = ev(1, libc::IN_CLOSE_WRITE, ".123.cmd.tmp.4.5");
        buf.extend(ev(2, libc::IN_CLOSE_WRITE, "config.conf.tmp.9.1"));
        buf.extend(ev(2, libc::IN_MOVED_TO, ".config.conf.lock"));
        assert_eq!(parse_inotify_events(&buf, 1, 2, b"config.conf"), WatchHits::default());
        buf.extend(ev(1, libc::IN_MOVED_TO, "00000001700000000000.cmd"));
        buf.extend(ev(2, libc::IN_MOVED_TO, "config.conf"));
        assert_eq!(parse_inotify_events(&buf, 1, 2, b"config.conf"), WatchHits { cmd: true, cfg: true });
        let ov = parse_inotify_events(&ev(-1, libc::IN_Q_OVERFLOW, ""), 1, 2, b"x");
        assert_eq!(ov, WatchHits { cmd: true, cfg: true });
    }

    #[test]
    fn engine_name_beats_dll_guessing() {
        assert_eq!(classify_engine(Some("DXVK")), ApiKind::Dxvk);
        assert_eq!(classify_engine(Some("vkd3d")), ApiKind::Vkd3d);
        assert_eq!(classify_engine(Some("mesa zink")), ApiKind::Gl);
        assert_eq!(classify_engine(Some("Source 2")), ApiKind::Vulkan);
        assert_eq!(classify_engine(None), ApiKind::Vulkan);
        // Fallback for processes whose instance info we never saw.
        let dx11 = "7f00 r-xp /x/files/lib/wine/dxvk/x86_64-windows/d3d11.dll\n7f01 r-xp /x/files/lib/vkd3d/x86_64-windows/d3d12.dll\n";
        assert_eq!(classify_graphics_api(dx11), "DXVK");
        assert_eq!(classify_graphics_api("/usr/lib/libvulkan.so.1\n"), "VULKAN");
    }

    #[test]
    fn bg_cpus_avoid_the_game_ccd() {
        assert_eq!(parse_cpu_list("0-3,8,10-11"), vec![0, 1, 2, 3, 8, 10, 11]);
        let groups = vec![(0..8).collect::<Vec<_>>(), (8..16).collect()];
        let all: Vec<usize> = (0..16).collect();
        assert_eq!(pick_bg_cpus(&groups, &all), Some((8..16).collect()));
        // Single LLC (laptop): no pinning.
        assert_eq!(pick_bg_cpus(&groups[..1], &all), None);
        // Process restricted to CCD0 only: no pinning rather than an empty mask.
        assert_eq!(pick_bg_cpus(&groups, &(0..8).collect::<Vec<_>>()), None);
    }

    #[test]
    fn done_status_reports_truncation() {
        let sum = compute_summary(&[1.0, 2.0]);
        let s = format_status_done(Path::new("/x/a.csv"), &sum, 1, "n1", true, 42);
        assert_eq!(ipc::parse_kv(&s, "truncated"), Some("1"));
        assert_eq!(ipc::parse_kv(&s, "lost"), Some("42"));
        assert_eq!(ipc::parse_kv(&s, "nonce"), Some("n1"));
    }
}
