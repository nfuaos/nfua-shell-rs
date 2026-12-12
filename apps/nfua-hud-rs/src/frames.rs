//! Present-thread frame accounting, lock-free and allocation-free.
//!
//! - **Per-swapchain slots** (segmented, grows to 2048 swapchains without a lock): present
//!   timestamps, the FPS limiter state and the VSync override state of every swapchain.
//! - **Primary swapchain**: only one swapchain per process feeds the HUD/benchmark rings, so a
//!   game with two presenting windows never reads as double FPS. The largest active swapchain
//!   wins; a primary that stopped presenting for 250 ms is replaced by the next presenter.
//! - **Live ring**: 16,384 `(timestamp, frametime)` entries published with a per-entry sequence
//!   (seqlock). AVG / 1% / 0.1% lows are computed over an exact 15 s wall-clock window, so the
//!   numbers mean the same thing at 60 FPS and at 1000 FPS.
//! - **Recording ring**: 131,072 entries drained by the background thread while a benchmark
//!   runs, so a 300 s capture at 1000 FPS is never cut short.
//! - **FPS limiter**: integer period plus a carried fractional remainder (zero drift at
//!   141/144/240/360/500/1000 Hz). A frame that arrives at or after its deadline re-anchors the
//!   schedule to "now" and is released immediately (never an extra period of sleep).

use std::sync::atomic::{fence, AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

// ---------------------------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------------------------

pub const LIVE_RING: usize = 16_384;
pub const LIVE_WINDOW_NS: u64 = 15_000_000_000;
pub const INSTANT_WINDOW_NS: u64 = 100_000_000;
/// No present for this long: the game is paused/minimized, live FPS reads 0.
pub const STALL_NS: u64 = 1_000_000_000;
/// A primary swapchain silent for this long hands over to the next presenter.
pub const PRIMARY_STALE_NS: u64 = 250_000_000;
/// Frametimes at or above this are pauses (alt-tab, loading), not frames, for the live stats.
pub const LIVE_MAX_DT_NS: u64 = 5_000_000_000;
pub const REC_RING: usize = 131_072;

const SEG: usize = 64;
const MAX_SEGS: usize = 32;

// ---------------------------------------------------------------------------------------------
// Swapchain slots
// ---------------------------------------------------------------------------------------------

/// Everything the present thread tracks for one swapchain. All fields are atomics; a swapchain
/// is presented by one thread at a time (Vulkan external synchronization), so the limiter and
/// timing fields are effectively single-writer.
pub struct ScSlot {
    key: AtomicU64,
    pub last_ns: AtomicU64,
    pub presents: AtomicU64,
    /// `w << 32 | h`.
    extent: AtomicU64,
    lim_last: AtomicU64,
    lim_acc: AtomicU64,
    lim_target: AtomicU32,
    /// Last VSync generation this swapchain has seen (monotonic).
    vs_gen: AtomicU64,
    /// Present mode the application asked for.
    app_mode: AtomicI32,
    /// Present mode the swapchain really runs with.
    active_mode: AtomicI32,
    /// Bit `m` set = surface supports present mode `m` (0..=3).
    supported: AtomicU32,
    /// `false` for shared-present swapchains and swapchains whose create chain pins the mode
    /// (`VkSwapchainPresentModesCreateInfoKHR`): never force a recreate for those.
    override_ok: AtomicBool,
}

impl ScSlot {
    const fn new() -> Self {
        Self {
            key: AtomicU64::new(0),
            last_ns: AtomicU64::new(0),
            presents: AtomicU64::new(0),
            extent: AtomicU64::new(0),
            lim_last: AtomicU64::new(0),
            lim_acc: AtomicU64::new(0),
            lim_target: AtomicU32::new(0),
            vs_gen: AtomicU64::new(0),
            app_mode: AtomicI32::new(-1),
            active_mode: AtomicI32::new(-1),
            supported: AtomicU32::new(0),
            override_ok: AtomicBool::new(false),
        }
    }

    pub fn key(&self) -> u64 {
        self.key.load(Ordering::Acquire)
    }

    pub fn extent(&self) -> (u32, u32) {
        let e = self.extent.load(Ordering::Relaxed);
        ((e >> 32) as u32, e as u32)
    }

    fn area(&self) -> u64 {
        let (w, h) = self.extent();
        w as u64 * h as u64
    }

    pub fn active_mode(&self) -> i32 {
        self.active_mode.load(Ordering::Relaxed)
    }

    /// Per-present mode switch (`VkSwapchainPresentModeInfoKHR`): keep the heartbeat honest.
    pub fn set_active_mode(&self, mode: i32) {
        self.active_mode.store(mode, Ordering::Relaxed);
    }

    fn reset(&self) {
        self.last_ns.store(0, Ordering::Relaxed);
        self.presents.store(0, Ordering::Relaxed);
        self.extent.store(0, Ordering::Relaxed);
        self.lim_last.store(0, Ordering::Relaxed);
        self.lim_acc.store(0, Ordering::Relaxed);
        self.lim_target.store(0, Ordering::Relaxed);
        self.vs_gen.store(0, Ordering::Relaxed);
        self.app_mode.store(-1, Ordering::Relaxed);
        self.active_mode.store(-1, Ordering::Relaxed);
        self.supported.store(0, Ordering::Relaxed);
        self.override_ok.store(false, Ordering::Relaxed);
    }
}

static SEGS: [AtomicPtr<ScSlot>; MAX_SEGS] = [const { AtomicPtr::new(std::ptr::null_mut()) }; MAX_SEGS];
/// Slots ever handed out (lookups scan only this prefix).
static HIGH_WATER: AtomicUsize = AtomicUsize::new(0);
/// `&'static ScSlot` of the primary swapchain as an address (0 = none yet).
static PRIMARY: AtomicUsize = AtomicUsize::new(0);

fn seg(i: usize) -> Option<&'static [ScSlot; SEG]> {
    let p = SEGS[i].load(Ordering::Acquire);
    // Segments are leaked on purpose: a slot address stays valid forever (the layer library is
    // linked `-z nodelete`), so a stale primary pointer can never dangle.
    (!p.is_null()).then(|| unsafe { &*(p as *const [ScSlot; SEG]) })
}

fn ensure_seg(i: usize) -> Option<&'static [ScSlot; SEG]> {
    if let Some(s) = seg(i) {
        return Some(s);
    }
    let fresh: Box<[ScSlot; SEG]> = Box::new([const { ScSlot::new() }; SEG]);
    let raw = Box::into_raw(fresh) as *mut ScSlot;
    match SEGS[i].compare_exchange(std::ptr::null_mut(), raw, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => seg(i),
        Err(_) => {
            drop(unsafe { Box::from_raw(raw as *mut [ScSlot; SEG]) });
            seg(i)
        }
    }
}

fn slot_at(idx: usize) -> Option<&'static ScSlot> {
    seg(idx / SEG).map(|s| &s[idx % SEG])
}

/// Present-path lookup: a scan of the slots ever used (normally 1-3).
#[inline]
pub fn lookup(sc: u64) -> Option<&'static ScSlot> {
    if sc == 0 {
        return None;
    }
    let n = HIGH_WATER.load(Ordering::Acquire);
    (0..n).filter_map(slot_at).find(|s| s.key.load(Ordering::Acquire) == sc)
}

/// What `vkCreateSwapchainKHR` decided for a new swapchain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScInfo {
    pub w: u32,
    pub h: u32,
    pub app_mode: i32,
    pub active_mode: i32,
    pub supported_mask: u32,
    pub override_ok: bool,
}

/// Track a freshly created swapchain as already being on VSync generation `gen`.
/// Returns `None` only if 2048 swapchains are alive at once (it then simply isn't tracked).
pub fn register(sc: u64, info: ScInfo, gen: u64) -> Option<&'static ScSlot> {
    if sc == 0 {
        return None;
    }
    let slot = lookup(sc).or_else(|| claim(sc))?;
    slot.extent.store(((info.w as u64) << 32) | info.h as u64, Ordering::Relaxed);
    slot.app_mode.store(info.app_mode, Ordering::Relaxed);
    slot.active_mode.store(info.active_mode, Ordering::Relaxed);
    slot.supported.store(info.supported_mask, Ordering::Relaxed);
    slot.override_ok.store(info.override_ok, Ordering::Relaxed);
    slot.vs_gen.store(gen, Ordering::Release);
    Some(slot)
}

fn claim(sc: u64) -> Option<&'static ScSlot> {
    for si in 0..MAX_SEGS {
        let s = ensure_seg(si)?;
        for (j, slot) in s.iter().enumerate() {
            if slot.key.compare_exchange(0, sc, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                slot.reset();
                HIGH_WATER.fetch_max(si * SEG + j + 1, Ordering::AcqRel);
                return Some(slot);
            }
        }
    }
    None
}

/// `vkDestroySwapchainKHR` / device teardown.
pub fn forget(sc: u64) {
    if let Some(slot) = lookup(sc) {
        let addr = slot as *const ScSlot as usize;
        let _ = PRIMARY.compare_exchange(addr, 0, Ordering::AcqRel, Ordering::Relaxed);
        slot.reset();
        slot.key.store(0, Ordering::Release);
    }
}

/// Primary swapchain slot, if any.
pub fn primary() -> Option<&'static ScSlot> {
    let p = PRIMARY.load(Ordering::Acquire);
    if p == 0 {
        return None;
    }
    let s = unsafe { &*(p as *const ScSlot) };
    (s.key() != 0).then_some(s)
}

/// Record one present of `slot` at `now`. Returns the frametime if `slot` is (or just became)
/// the primary swapchain, `None` for secondary swapchains and the very first frame.
#[inline]
pub fn note_present(slot: &'static ScSlot, now: u64) -> Option<u64> {
    let prev = slot.last_ns.swap(now, Ordering::Relaxed);
    slot.presents.fetch_add(1, Ordering::Relaxed);
    let me = slot as *const ScSlot as usize;
    let prim = PRIMARY.load(Ordering::Acquire);
    if prim != me {
        let take = prim == 0 || {
            let p = unsafe { &*(prim as *const ScSlot) };
            p.key.load(Ordering::Relaxed) == 0
                || now.saturating_sub(p.last_ns.load(Ordering::Relaxed)) > PRIMARY_STALE_NS
                || slot.area() > p.area()
        };
        if !take || PRIMARY.compare_exchange(prim, me, Ordering::AcqRel, Ordering::Relaxed).is_err() {
            return None;
        }
    }
    (prev != 0 && now > prev).then(|| now - prev)
}

/// Monotonic ns of the primary swapchain's last present (0 = never).
pub fn primary_last_present() -> u64 {
    primary().map(|s| s.last_ns.load(Ordering::Relaxed)).unwrap_or(0)
}

/// Primary swapchain extent (0, 0 = none).
pub fn primary_extent() -> (u32, u32) {
    primary().map(|s| s.extent()).unwrap_or((0, 0))
}

/// Present mode the primary swapchain really uses (`-1` = unknown).
pub fn primary_active_mode() -> i32 {
    primary().map(|s| s.active_mode()).unwrap_or(-1)
}

// ---------------------------------------------------------------------------------------------
// VSync recreate latch
// ---------------------------------------------------------------------------------------------

/// Called once per present per swapchain while any live VSync change ever happened.
/// Latches `cur` monotonically (`applied < cur` only, never backwards) and returns `true`
/// exactly when a swapchain recreate would actually change the present mode: the wanted mode
/// (`want`, `None` = the game's own) is supported by the surface, allowed for this swapchain
/// and differs from the mode it runs with.
#[inline]
pub fn vsync_take_recreate(slot: &ScSlot, cur: u64, want: Option<i32>) -> bool {
    if cur == 0 {
        return false;
    }
    let mut applied = slot.vs_gen.load(Ordering::Acquire);
    loop {
        if applied >= cur {
            return false;
        }
        match slot.vs_gen.compare_exchange_weak(applied, cur, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(now) => applied = now,
        }
    }
    let target = want.unwrap_or_else(|| slot.app_mode.load(Ordering::Relaxed));
    let active = slot.active_mode.load(Ordering::Relaxed);
    slot.override_ok.load(Ordering::Relaxed)
        && (0..=3).contains(&target)
        && slot.supported.load(Ordering::Relaxed) & (1 << target) != 0
        && target != active
}

// ---------------------------------------------------------------------------------------------
// FPS limiter
// ---------------------------------------------------------------------------------------------

/// Limiter state of one stream: last release deadline and the carried fractional remainder
/// (in units of `1 / target` ns).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LimiterState {
    pub last: u64,
    pub acc: u64,
}

/// Pure limiter step with an injected clock. Returns `Some(deadline)` to sleep until, or `None`
/// to release the frame immediately (limiter off, first frame, or a late frame, which
/// re-anchors the schedule to `now`).
pub fn limiter_step(st: &mut LimiterState, target: u32, now: u64) -> Option<u64> {
    if target == 0 {
        *st = LimiterState::default();
        return None;
    }
    let t = target as u64;
    let period = 1_000_000_000 / t;
    let rem = 1_000_000_000 % t;
    if st.last == 0 {
        *st = LimiterState { last: now, acc: 0 };
        return None;
    }
    let mut acc = st.acc + rem;
    let mut next = st.last + period;
    if acc >= t {
        acc -= t;
        next += 1;
    }
    if next <= now {
        *st = LimiterState { last: now, acc: 0 };
        return None;
    }
    *st = LimiterState { last: next, acc };
    Some(next)
}

/// Limiter step on a swapchain slot (resets itself when the target changes).
#[inline]
pub fn limiter_step_slot(slot: &ScSlot, target: u32, now: u64) -> Option<u64> {
    if slot.lim_target.swap(target, Ordering::Relaxed) != target {
        slot.lim_last.store(0, Ordering::Relaxed);
        slot.lim_acc.store(0, Ordering::Relaxed);
    }
    let mut st = LimiterState {
        last: slot.lim_last.load(Ordering::Relaxed),
        acc: slot.lim_acc.load(Ordering::Relaxed),
    };
    let r = limiter_step(&mut st, target, now);
    slot.lim_last.store(st.last, Ordering::Relaxed);
    slot.lim_acc.store(st.acc, Ordering::Relaxed);
    r
}

// ---------------------------------------------------------------------------------------------
// Live ring (16,384 entries, 15 s window)
// ---------------------------------------------------------------------------------------------

struct LiveEntry {
    seq: AtomicU64,
    ts: AtomicU64,
    dt: AtomicU64,
}

static LIVE: [LiveEntry; LIVE_RING] = [const {
    LiveEntry {
        seq: AtomicU64::new(0),
        ts: AtomicU64::new(0),
        dt: AtomicU64::new(0),
    }
}; LIVE_RING];
static LIVE_HEAD: AtomicU64 = AtomicU64::new(0);

/// Publish one primary-swapchain frame (seqlock writer: invalidate, write, publish).
#[inline]
pub fn live_push(ts: u64, dt: u64) {
    let i = LIVE_HEAD.fetch_add(1, Ordering::Relaxed);
    let e = &LIVE[(i as usize) & (LIVE_RING - 1)];
    e.seq.store(0, Ordering::Relaxed);
    fence(Ordering::Release);
    e.ts.store(ts, Ordering::Relaxed);
    e.dt.store(dt, Ordering::Relaxed);
    e.seq.store(i + 1, Ordering::Release);
}

/// Frametimes (ns, oldest first) of every published frame with `ts >= now - window_ns`.
/// Entries being written or already overwritten are skipped, never torn.
pub fn live_window(now: u64, window_ns: u64, out: &mut Vec<u64>) {
    out.clear();
    let head = LIVE_HEAD.load(Ordering::Acquire);
    let floor = now.saturating_sub(window_ns);
    let lowest = head.saturating_sub(LIVE_RING as u64);
    let mut i = head;
    while i > lowest {
        i -= 1;
        let e = &LIVE[(i as usize) & (LIVE_RING - 1)];
        let s1 = e.seq.load(Ordering::Acquire);
        let ts = e.ts.load(Ordering::Relaxed);
        let dt = e.dt.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        let s2 = e.seq.load(Ordering::Relaxed);
        if s1 != i + 1 || s2 != s1 {
            if s1 > i + 1 {
                break; // lapped by the writer: everything older is gone too
            }
            continue; // being written right now
        }
        if ts < floor {
            break;
        }
        if dt > 0 && dt < LIVE_MAX_DT_NS {
            out.push(dt);
        }
    }
    out.reverse();
}

/// Live HUD numbers.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LiveStats {
    /// Raw instant FPS / frametime over the newest 100 ms (0 while stalled).
    pub fps: f64,
    pub ft_ms: f64,
    /// Over the 15 s window.
    pub avg_fps: f64,
    pub low_1_fps: f64,
    pub low_01_fps: f64,
    pub min_ms: f64,
    pub max_ms: f64,
    pub frames: usize,
}

/// Mean of the `k` largest values (O(n) selection, reorders `scratch`).
fn mean_top_k(scratch: &mut [u64], k: usize) -> f64 {
    let n = scratch.len();
    let k = k.clamp(1, n);
    if k < n {
        scratch.select_nth_unstable(n - k);
    }
    scratch[n - k..].iter().map(|&v| v as f64).sum::<f64>() / k as f64
}

/// Compute live stats from window frametimes (ns, oldest first). `stalled` forces the instant
/// FPS to 0 (no present for [`STALL_NS`]).
pub fn live_stats(dts: &[u64], stalled: bool, scratch: &mut Vec<u64>) -> LiveStats {
    let n = dts.len();
    if n == 0 {
        return LiveStats::default();
    }
    let total: u64 = dts.iter().sum();
    let (mut fps, mut ft_ms) = (0.0, 0.0);
    if !stalled {
        let mut acc = 0u64;
        let mut cnt = 0u64;
        for &d in dts.iter().rev() {
            acc += d;
            cnt += 1;
            if acc >= INSTANT_WINDOW_NS {
                break;
            }
        }
        let ft = acc as f64 / cnt as f64;
        ft_ms = ft / 1e6;
        fps = 1e9 / ft;
    }
    scratch.clear();
    scratch.extend_from_slice(dts);
    let k1 = ((n as f64) * 0.01).ceil().max(1.0) as usize;
    let k01 = ((n as f64) * 0.001).ceil().max(1.0) as usize;
    let w1 = mean_top_k(scratch, k1);
    // The 0.1% set is a subset of the 1% set: select within the top-k1 tail.
    let tail_start = n - k1.min(n);
    let w01 = mean_top_k(&mut scratch[tail_start..], k01);
    let min = *dts.iter().min().unwrap_or(&0);
    let max = *dts.iter().max().unwrap_or(&0);
    LiveStats {
        fps,
        ft_ms,
        avg_fps: n as f64 * 1e9 / total as f64,
        low_1_fps: if w1 > 0.0 { 1e9 / w1 } else { 0.0 },
        low_01_fps: if w01 > 0.0 { 1e9 / w01 } else { 0.0 },
        min_ms: min as f64 / 1e6,
        max_ms: max as f64 / 1e6,
        frames: n,
    }
}

// ---------------------------------------------------------------------------------------------
// Recording ring
// ---------------------------------------------------------------------------------------------

struct RecEntry {
    seq: AtomicU64,
    dt: AtomicU64,
    /// `elapsed_ns` (low 48 bits) | `epoch` (high 16 bits).
    el_epoch: AtomicU64,
}

static REC: [RecEntry; REC_RING] = [const {
    RecEntry {
        seq: AtomicU64::new(0),
        dt: AtomicU64::new(0),
        el_epoch: AtomicU64::new(0),
    }
}; REC_RING];
static REC_HEAD: AtomicU64 = AtomicU64::new(0);
static RECORDING: AtomicBool = AtomicBool::new(false);
static REC_EPOCH: AtomicU64 = AtomicU64::new(0);
static REC_START_NS: AtomicU64 = AtomicU64::new(0);

const EL_MASK: u64 = (1 << 48) - 1;

#[inline]
pub fn recording() -> bool {
    RECORDING.load(Ordering::Acquire)
}

pub fn rec_start_ns() -> u64 {
    REC_START_NS.load(Ordering::Relaxed)
}

/// Present thread: append a primary frame to the benchmark ring if a recording runs.
#[inline]
pub fn rec_push(now: u64, dt: u64) {
    if !RECORDING.load(Ordering::Acquire) {
        return;
    }
    let epoch = REC_EPOCH.load(Ordering::Acquire) & 0xFFFF;
    let el = now.saturating_sub(REC_START_NS.load(Ordering::Relaxed)) & EL_MASK;
    let i = REC_HEAD.fetch_add(1, Ordering::Relaxed);
    let e = &REC[(i as usize) & (REC_RING - 1)];
    e.seq.store(0, Ordering::Relaxed);
    fence(Ordering::Release);
    e.dt.store(dt, Ordering::Relaxed);
    e.el_epoch.store(el | (epoch << 48), Ordering::Relaxed);
    e.seq.store(i + 1, Ordering::Release);
}

/// Background-thread cursor of one recording.
#[derive(Debug, Default)]
pub struct RecReader {
    next: u64,
    epoch: u64,
    /// Frames the writer overwrote before they could be drained.
    pub lost: u64,
}

/// Start a recording at `start_ns`. Returns the reader that drains it.
pub fn rec_begin(start_ns: u64) -> RecReader {
    let epoch = REC_EPOCH.fetch_add(1, Ordering::AcqRel).wrapping_add(1) & 0xFFFF;
    REC_START_NS.store(start_ns, Ordering::Relaxed);
    let next = REC_HEAD.load(Ordering::Acquire);
    RECORDING.store(true, Ordering::Release);
    RecReader { next, epoch, lost: 0 }
}

pub fn rec_stop() {
    RECORDING.store(false, Ordering::Release);
}

/// Move every published frame of this recording into `out` as `(dt_ns, elapsed_ns)`.
/// `finish`: also skip entries a descheduled writer reserved but never published.
pub fn rec_drain(r: &mut RecReader, out: &mut Vec<(u64, u64)>, max_frames: usize, finish: bool) {
    let head = REC_HEAD.load(Ordering::Acquire);
    let oldest = head.saturating_sub(REC_RING as u64);
    if r.next < oldest {
        r.lost += oldest - r.next;
        r.next = oldest;
    }
    while r.next < head {
        let i = r.next;
        let e = &REC[(i as usize) & (REC_RING - 1)];
        let s1 = e.seq.load(Ordering::Acquire);
        let dt = e.dt.load(Ordering::Relaxed);
        let ee = e.el_epoch.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        let s2 = e.seq.load(Ordering::Relaxed);
        if s1 == i + 1 && s2 == s1 {
            if ee >> 48 == r.epoch && dt > 0 {
                if out.len() < max_frames {
                    out.push((dt, ee & EL_MASK));
                } else {
                    r.lost += 1;
                }
            }
            r.next += 1;
        } else if s1 > i + 1 {
            r.lost += 1; // overwritten
            r.next += 1;
        } else if finish || head - i > 4096 {
            r.next += 1; // reserved by a writer that never published (descheduled straggler)
        } else {
            break; // being written right now: pick it up next drain
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS: u64 = 1_000_000_000;

    #[test]
    fn limiter_on_time_pacing_has_zero_drift() {
        for hz in [141u32, 144, 240, 360, 500, 1000, 237, 59] {
            let mut st = LimiterState::default();
            let t0 = 10 * NS;
            assert_eq!(limiter_step(&mut st, hz, t0), None, "first frame is released at once");
            let frames = 100_000u64;
            let mut now = t0;
            for n in 1..=frames {
                // Game finishes each frame 0.5 ms after the previous release: always early.
                now += 500_000.min(NS / hz as u64 / 2);
                let d = limiter_step(&mut st, hz, now).expect("early frame sleeps");
                let exact = t0 + (n * NS) / hz as u64;
                assert_eq!(d, exact, "{hz} Hz frame {n}: deadline must be floor(n*1e9/hz)");
                now = d;
            }
            assert_eq!(now - t0, frames * NS / hz as u64);
        }
    }

    #[test]
    fn limiter_late_by_100us_releases_immediately_without_halving() {
        let hz = 141u32;
        let p = NS / hz as u64;
        let mut st = LimiterState::default();
        let mut now = NS;
        limiter_step(&mut st, hz, now);
        // A game that needs period + 0.1 ms every frame: never sleeps, runs at its own rate.
        for _ in 0..1000 {
            now += p + 100_000;
            assert_eq!(limiter_step(&mut st, hz, now), None);
            assert_eq!(st.last, now, "re-anchored to the late frame");
        }
        // Back under the cap: paced from the re-anchored point, one period later.
        now += p / 2;
        assert_eq!(limiter_step(&mut st, hz, now), Some(st.last));
    }

    #[test]
    fn limiter_late_by_three_periods_reanchors_once() {
        let hz = 240u32;
        let p = NS / hz as u64;
        let mut st = LimiterState::default();
        let t0 = 5 * NS;
        limiter_step(&mut st, hz, t0);
        let late = t0 + 3 * p + 17;
        assert_eq!(limiter_step(&mut st, hz, late), None, "hitch: no extra sleep");
        let d = limiter_step(&mut st, hz, late + 1_000).unwrap();
        assert_eq!(d, late + p + u64::from((NS % hz as u64) >= hz as u64), "next deadline = anchor + period");
        assert!(d - late <= p + 1);
        // Exactly on the deadline counts as on time (no sleep, no extra period).
        let mut st2 = LimiterState::default();
        limiter_step(&mut st2, hz, t0);
        assert_eq!(limiter_step(&mut st2, hz, t0 + p), None);
        // Turning the limiter off resets it.
        assert_eq!(limiter_step(&mut st, 0, late), None);
        assert_eq!(st, LimiterState::default());
    }

    #[test]
    fn live_stats_15s_window_identical_from_60_to_1000_fps() {
        let mut scratch = Vec::new();
        for fps in [60u64, 144, 240, 500, 1000] {
            let dt = NS / fps;
            let n = (15 * fps) as usize;
            let mut dts = vec![dt; n];
            // Exactly 1% of frames are 4x hitches, 0.1% are 10x.
            let k1 = n / 100;
            for (j, d) in dts.iter_mut().enumerate().take(k1) {
                *d = if j < (n / 1000).max(1) { dt * 10 } else { dt * 4 };
            }
            let s = live_stats(&dts, false, &mut scratch);
            assert_eq!(s.frames, n);
            // Bit-for-bit the same lows as the offline benchmark summary math.
            let ms: Vec<f64> = dts.iter().map(|&d| d as f64 / 1e6).collect();
            let r = crate::recorder::compute_summary(&ms);
            assert!((s.low_1_fps - r.low_1_fps).abs() < 1e-6 * r.low_1_fps, "{fps}: 1%");
            assert!((s.low_01_fps - r.low_01_fps).abs() < 1e-6 * r.low_01_fps, "{fps}: 0.1%");
            assert!((s.avg_fps - r.avg_fps).abs() < 1e-6 * r.avg_fps, "{fps}: avg");
            let ratio = s.low_1_fps / fps as f64;
            assert!(ratio > 0.15 && ratio < 0.3, "{fps}: 1% low ratio {ratio}");
            assert!((s.fps - fps as f64).abs() < 0.5, "instant {fps}: {}", s.fps);
        }
    }

    #[test]
    fn live_stats_match_reference_summary_math() {
        // Same data as `summary_matches_frametime_weighted_math` (ms -> ns).
        let mut dts = vec![3_000_000u64; 990];
        dts.extend(std::iter::repeat_n(6_000_000, 9));
        dts.push(10_000_000);
        let s = live_stats(&dts, false, &mut Vec::new());
        assert!((s.low_1_fps - 156.25).abs() < 1e-6);
        assert!((s.low_01_fps - 100.0).abs() < 1e-6);
        assert!((s.max_ms - 10.0).abs() < 1e-9 && (s.min_ms - 3.0).abs() < 1e-9);
    }

    #[test]
    fn stall_expiry_reports_zero_fps() {
        let dts = vec![7_000_000u64; 100];
        let s = live_stats(&dts, true, &mut Vec::new());
        assert_eq!((s.fps, s.ft_ms), (0.0, 0.0));
        assert!(s.avg_fps > 100.0, "window stats remain until they age out of 15 s");
        assert_eq!(live_stats(&[], false, &mut Vec::new()), LiveStats::default());
    }

    #[test]
    fn live_ring_window_is_time_bounded_and_wraps() {
        // The live ring is process-global: run all ring assertions in one test.
        let mut out = Vec::new();
        let base = 1_000 * NS;
        for i in 0..(LIVE_RING as u64 + 5000) {
            live_push(base + i * 1_000_000, 1_000_000);
        }
        let now = base + (LIVE_RING as u64 + 4999) * 1_000_000;
        live_window(now, LIVE_WINDOW_NS, &mut out);
        assert_eq!(out.len(), 15_001, "15 s at 1000 FPS, inclusive");
        live_window(now, 100_000_000, &mut out);
        assert_eq!(out.len(), 101);
        // A 20 s gap: nothing in the window any more.
        live_window(now + 20 * NS, LIVE_WINDOW_NS, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn swapchain_slots_primary_vsync_and_growth() {
        let base = 0x5C00_0000u64;
        // More than the old 32-slot table, more than one segment.
        let n = 150u64;
        for k in 0..n {
            let info = ScInfo { w: 100, h: 100, app_mode: 2, active_mode: 2, supported_mask: 0b1111, override_ok: true };
            assert!(register(base + k, info, 0).is_some());
        }
        for k in 0..n {
            assert_eq!(lookup(base + k).map(|s| s.key()), Some(base + k));
        }
        let small = lookup(base).unwrap();
        let big = register(base + 1, ScInfo { w: 1920, h: 1080, app_mode: 2, active_mode: 2, supported_mask: 0b1111, override_ok: true }, 0).unwrap();
        let t = 50 * NS;
        assert_eq!(note_present(small, t), None);
        assert_eq!(note_present(small, t + 7_000_000), Some(7_000_000), "first presenter is primary");
        assert_eq!(note_present(big, t + 8_000_000), None, "first frame of the bigger one has no dt");
        assert_eq!(primary().map(|s| s.key()), Some(base + 1), "larger swapchain takes over");
        assert_eq!(note_present(small, t + 14_000_000), None, "secondary never feeds the ring");
        assert_eq!(note_present(big, t + 15_000_000), Some(7_000_000));
        // VSync: monotonic latch, only fire when the mode would really change.
        assert!(!vsync_take_recreate(big, 3, Some(2)), "FIFO -> FIFO: no recreate");
        assert!(!vsync_take_recreate(big, 3, Some(0)), "generation 3 already latched");
        assert!(vsync_take_recreate(big, 4, Some(0)), "FIFO -> IMMEDIATE: recreate once");
        assert!(!vsync_take_recreate(big, 2, Some(0)), "older generation never goes backwards");
        assert!(!vsync_take_recreate(big, 4, Some(0)));
        big.supported.store(0b0100, Ordering::Relaxed);
        assert!(!vsync_take_recreate(big, 5, Some(1)), "unsupported MAILBOX: no recreate");
        big.set_active_mode(0);
        big.supported.store(0b1111, Ordering::Relaxed);
        assert!(vsync_take_recreate(big, 6, None), "Auto after override reverts to the app's FIFO");
        big.override_ok.store(false, Ordering::Relaxed);
        assert!(!vsync_take_recreate(big, 7, Some(1)), "pinned/shared swapchains are never forced");
        for k in 0..n {
            forget(base + k);
        }
        assert!(lookup(base).is_none() && primary().is_none());
    }

    #[test]
    fn recording_ring_streams_more_than_capacity() {
        let start = 2_000 * NS;
        let mut r = rec_begin(start);
        let mut out = Vec::new();
        let total = REC_RING as u64 * 2 + 777;
        let mut now = start;
        for i in 0..total {
            now += 1_000_000;
            rec_push(now, 1_000_000);
            if i % 50_000 == 0 {
                rec_drain(&mut r, &mut out, usize::MAX, false);
            }
        }
        rec_stop();
        rec_push(now + 1, 1); // after stop: ignored
        rec_drain(&mut r, &mut out, usize::MAX, true);
        assert_eq!(out.len() as u64, total, "300 s at 1000 FPS style capture is complete");
        assert_eq!(r.lost, 0);
        assert_eq!(out.last().unwrap().1, total * 1_000_000);
        // A reader that never drains loses the overwritten part and says so.
        let mut r2 = rec_begin(now);
        for _ in 0..(REC_RING as u64 + 10) {
            now += 1_000;
            rec_push(now, 1_000);
        }
        rec_stop();
        let mut out2 = Vec::new();
        rec_drain(&mut r2, &mut out2, usize::MAX, true);
        assert_eq!(r2.lost, 10);
        assert_eq!(out2.len(), REC_RING);
        // Frames of an older epoch are never mixed into a new recording.
        let mut r3 = rec_begin(now);
        rec_stop();
        let mut out3 = Vec::new();
        rec_drain(&mut r3, &mut out3, usize::MAX, true);
        assert!(out3.is_empty());
    }
}
