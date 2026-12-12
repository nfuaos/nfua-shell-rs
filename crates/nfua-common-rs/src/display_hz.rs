//! Display refresh math shared by every NFUA app.
//!
//! There is no product ceiling anywhere in here: the only bounds reject corrupt EDID data and
//! modelines (zero, NaN, or faster than [`MAX_SANE_HZ`]). Periods are computed in exact integer
//! nanoseconds (`u128` intermediates) so 1024 Hz (976 562.5 ns) and 4000 Hz (250 000 ns) panels
//! pace without drift, and DoubleScan / Interlace modes report the same rate `xrandr` shows.
//!
//! RandR describes the pixel clock as a 32-bit Hz value, so modes faster than 4.29 GHz (4K above
//! ~480 Hz, 1080p above ~2000 Hz) wrap and yield a plausible but wrong rate. Consumers that see
//! real vblank timestamps feed them into [`MeasuredPeriod`], which overrides the RandR period when
//! the two disagree by more than 1 %.

use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as _, ModeFlag};
use x11rb::protocol::xproto::Window;

/// Sanity ceiling for corrupt input only, never a policy cap.
pub const MAX_SANE_HZ: u64 = 100_000;
/// Shortest period a sane mode can have (10 µs).
pub const MIN_PERIOD_NS: u64 = 1_000_000_000 / MAX_SANE_HZ;
/// Longest period a sane mode can have (1 Hz).
pub const MAX_PERIOD_NS: u64 = 1_000_000_000;

/// True for a finite, positive refresh rate no faster than [`MAX_SANE_HZ`].
#[inline]
pub fn sane_hz(hz: f64) -> bool {
    hz.is_finite() && hz > 0.0 && hz <= MAX_SANE_HZ as f64
}

/// True for a period inside `[MIN_PERIOD_NS, MAX_PERIOD_NS]`.
#[inline]
pub fn sane_period_ns(ns: u64) -> bool {
    (MIN_PERIOD_NS..=MAX_PERIOD_NS).contains(&ns)
}

/// Exact refresh period (ns, rounded to nearest) of a mode given its raw timings.
/// DoubleScan doubles the scanned lines; Interlace yields the field rate. `None` when corrupt.
pub fn period_ns_from_timings(dot_clock: u64, htotal: u64, vtotal: u64, flags: ModeFlag) -> Option<u64> {
    let mut lines = u128::from(vtotal);
    if flags.contains(ModeFlag::DOUBLE_SCAN) {
        lines *= 2;
    }
    // Any u64 timings: a numerator past u128 is a period far beyond MAX_PERIOD_NS.
    let mut num = u128::from(htotal).checked_mul(lines)?.checked_mul(1_000_000_000)?;
    if flags.contains(ModeFlag::INTERLACE) {
        num /= 2;
    }
    let clk = u128::from(dot_clock);
    if num == 0 || clk == 0 {
        return None;
    }
    let ns = num.checked_add(clk / 2)? / clk;
    (u128::from(MIN_PERIOD_NS)..=u128::from(MAX_PERIOD_NS))
        .contains(&ns)
        .then_some(ns as u64)
}

/// Exact refresh period (ns) of a RandR mode, as `xrandr` computes the rate. `None` when corrupt.
#[inline]
pub fn mode_period_ns(m: &randr::ModeInfo) -> Option<u64> {
    period_ns_from_timings(
        u64::from(m.dot_clock),
        u64::from(m.htotal),
        u64::from(m.vtotal),
        m.mode_flags,
    )
}

/// Refresh rate in Hz (f64, for UI text and `xrandr --rate {:.2}`). `None` when corrupt.
pub fn refresh_hz_from_timings(dot_clock: u64, htotal: u64, vtotal: u64, flags: ModeFlag) -> Option<f64> {
    let mut lines = vtotal as f64;
    if flags.contains(ModeFlag::DOUBLE_SCAN) {
        lines *= 2.0;
    }
    if flags.contains(ModeFlag::INTERLACE) {
        lines /= 2.0;
    }
    let dots = htotal as f64 * lines;
    if dots <= 0.0 || dot_clock == 0 {
        return None;
    }
    Some(dot_clock as f64 / dots).filter(|h| sane_hz(*h))
}

/// Refresh rate in Hz of a RandR mode (f64). `None` when corrupt.
#[inline]
pub fn mode_refresh_hz(m: &randr::ModeInfo) -> Option<f64> {
    refresh_hz_from_timings(
        u64::from(m.dot_clock),
        u64::from(m.htotal),
        u64::from(m.vtotal),
        m.mode_flags,
    )
}

/// Refresh rate in millihertz with exact integer math (map keys, equality). `None` when corrupt.
pub fn mode_refresh_mhz(m: &randr::ModeInfo) -> Option<u32> {
    let mut num = u64::from(m.dot_clock) * 1000;
    let mut den = u64::from(m.htotal) * u64::from(m.vtotal);
    if m.mode_flags.contains(ModeFlag::DOUBLE_SCAN) {
        den *= 2;
    }
    if m.mode_flags.contains(ModeFlag::INTERLACE) {
        num *= 2;
    }
    let mhz = (num + den / 2).checked_div(den)?;
    (1..=MAX_SANE_HZ * 1000).contains(&mhz).then_some(mhz as u32)
}

/// Nearest whole Hz of a period (976 563 ns → 1024).
#[inline]
pub fn hz_from_period(ns: u64) -> u64 {
    // ns / 2 <= 2^63, so the sum stays below u64::MAX.
    (1_000_000_000 + ns / 2) / ns.max(1)
}

/// Period of a refresh rate, rounded to the nanosecond. `None` for insane rates.
#[inline]
pub fn period_from_hz(hz: f64) -> Option<Duration> {
    sane_hz(hz).then(|| Duration::from_nanos((1e9 / hz).round() as u64))
}

/// One active CRTC: geometry plus its exact refresh period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrtcRate {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub period_ns: u64,
}

impl CrtcRate {
    /// True when the point lies inside this CRTC.
    #[inline]
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && i64::from(x) < i64::from(self.x) + i64::from(self.w)
            && i64::from(y) < i64::from(self.y) + i64::from(self.h)
    }

    /// Overlap area (px²) with a rectangle.
    pub fn overlap(&self, x: i32, y: i32, w: u32, h: u32) -> u64 {
        let x0 = i64::from(self.x).max(i64::from(x));
        let y0 = i64::from(self.y).max(i64::from(y));
        let x1 = (i64::from(self.x) + i64::from(self.w)).min(i64::from(x) + i64::from(w));
        let y1 = (i64::from(self.y) + i64::from(self.h)).min(i64::from(y) + i64::from(h));
        if x1 <= x0 || y1 <= y0 {
            0
        } else {
            // Each side fits u32, so the product fits u64 (but not always i64).
            ((x1 - x0) as u64).saturating_mul((y1 - y0) as u64)
        }
    }
}

/// Every active CRTC with a sane mode. Every reply is collected, so nothing is left pending.
pub fn active_crtcs<C: Connection>(c: &C, root: Window) -> Vec<CrtcRate> {
    let Some(res) = c
        .randr_get_screen_resources_current(root)
        .ok()
        .and_then(|r| r.reply().ok())
    else {
        return Vec::new();
    };
    let cookies: Vec<_> = res
        .crtcs
        .iter()
        .filter_map(|&crtc| c.randr_get_crtc_info(crtc, res.config_timestamp).ok())
        .collect();
    cookies
        .into_iter()
        .filter_map(|k| k.reply().ok())
        .filter(|ci| ci.mode != 0 && ci.width > 0 && ci.height > 0)
        .filter_map(|ci| {
            let m = res.modes.iter().find(|m| m.id == ci.mode)?;
            Some(CrtcRate {
                x: ci.x.into(),
                y: ci.y.into(),
                w: ci.width.into(),
                h: ci.height.into(),
                period_ns: mode_period_ns(m)?,
            })
        })
        .collect()
}

/// Period of the fastest active output (what a single-loop pacer follows).
pub fn fastest_period_ns<C: Connection>(c: &C, root: Window) -> Option<u64> {
    active_crtcs(c, root).iter().map(|r| r.period_ns).min()
}

/// Period of the CRTC under a point (e.g. a window centre), for per-monitor pacing.
pub fn period_ns_at<C: Connection>(c: &C, root: Window, x: i32, y: i32) -> Option<u64> {
    period_at(&active_crtcs(c, root), x, y)
}

/// Pure lookup: period of the CRTC under a point.
pub fn period_at(crtcs: &[CrtcRate], x: i32, y: i32) -> Option<u64> {
    crtcs.iter().find(|r| r.contains(x, y)).map(|r| r.period_ns)
}

/// Pure lookup: period of the CRTC with the largest overlap with a rectangle; ties pick the
/// faster output. `None` when the rectangle touches no CRTC.
pub fn period_for_rect(crtcs: &[CrtcRate], x: i32, y: i32, w: u32, h: u32) -> Option<u64> {
    crtcs
        .iter()
        .map(|r| (r.overlap(x, y, w, h), r.period_ns))
        .filter(|&(a, _)| a > 0)
        .max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)))
        .map(|(_, p)| p)
}

/// Robust vblank-period estimator: median of the last 64 single-MSC deltas.
///
/// Feed it XPresent `CompleteNotify` (`ust` µs → ns, `msc`), `GLX_SGI_video_sync`, or Vulkan
/// display-timing samples.
#[derive(Debug, Clone)]
pub struct MeasuredPeriod {
    last: Option<(u64, u64)>,
    ring: [u64; 64],
    n: usize,
}

impl Default for MeasuredPeriod {
    fn default() -> Self {
        Self { last: None, ring: [0; 64], n: 0 }
    }
}

impl MeasuredPeriod {
    /// Record one vblank sample (`t_ns` monotonic timestamp, `msc` media stream counter).
    pub fn note(&mut self, t_ns: u64, msc: u64) {
        if let Some((t0, m0)) = self.last {
            let dm = msc.wrapping_sub(m0);
            if (1..=16).contains(&dm) && t_ns > t0 {
                let per = (t_ns - t0) / dm;
                if (MIN_PERIOD_NS / 2..=MAX_PERIOD_NS).contains(&per) {
                    self.ring[self.n % 64] = per;
                    self.n += 1;
                }
            }
        }
        self.last = Some((t_ns, msc));
    }

    /// Forget all samples (mode change).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Median period once at least 16 samples exist.
    pub fn period_ns(&self) -> Option<u64> {
        let k = self.n.min(64);
        (k >= 16).then(|| {
            let mut v = self.ring[..k].to_vec();
            v.sort_unstable();
            v[k / 2]
        })
    }

    /// The period to trust: the measured one when it disagrees with RandR by more than 1 %.
    pub fn reconcile(&self, randr_ns: Option<u64>) -> Option<u64> {
        match (self.period_ns(), randr_ns) {
            (Some(m), Some(r)) if u128::from(m.abs_diff(r)) * 100 > u128::from(r) => Some(m),
            (Some(m), None) => Some(m),
            (_, r) => r,
        }
    }
}

/// `ppoll(2)` with a nanosecond timeout (`None` = wait forever). `EINTR` reports nothing ready.
pub fn ppoll_ns(fds: &mut [libc::pollfd], timeout: Option<Duration>) -> std::io::Result<usize> {
    let ts = timeout.map(|d| libc::timespec {
        tv_sec: d.as_secs().min(i64::MAX as u64) as libc::time_t,
        tv_nsec: d.subsec_nanos() as libc::c_long,
    });
    let tp = ts.as_ref().map_or(std::ptr::null(), |t| t as *const libc::timespec);
    // SAFETY: `fds` is a valid, exclusively borrowed slice; `tp` is null or points at a live
    // timespec; the signal mask pointer is null (keep the current mask).
    let rc = unsafe { libc::ppoll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, tp, std::ptr::null()) };
    if rc < 0 {
        let e = std::io::Error::last_os_error();
        return if e.kind() == std::io::ErrorKind::Interrupted { Ok(0) } else { Err(e) };
    }
    Ok(rc as usize)
}

/// Timer slack the calling thread should use for a pacing period: 1 ns while pacing sub-2 ms
/// frames, the kernel default (50 µs) otherwise. [`set_frame_timerslack`] restores the thread's
/// own earlier value instead of this default.
#[inline]
pub fn frame_timerslack_ns(period: Option<Duration>) -> u64 {
    match period {
        Some(p) if p < Duration::from_millis(2) => FAST_TIMERSLACK_NS,
        _ => 50_000,
    }
}

/// Slack while pacing sub-2 ms frames.
const FAST_TIMERSLACK_NS: u64 = 1;

/// Per-thread record of what [`set_frame_timerslack`] changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SlackState {
    /// The slack the thread had before fast pacing started; `Some` only while ours is applied.
    saved: Option<u64>,
}

impl SlackState {
    /// One call with injected `PR_GET_TIMERSLACK` (`None` on failure) and `PR_SET_TIMERSLACK`
    /// (`true` on success). Fast pacing saves the current slack first; leaving it puts that
    /// value back. Nothing is recorded unless the set call succeeded, so a failed call is
    /// simply tried again next time.
    fn step(&mut self, fast: bool, get: impl FnOnce() -> Option<u64>, set: impl FnOnce(u64) -> bool) {
        match (fast, self.saved) {
            (true, None) => {
                // 0 asks the kernel for the thread's default slack when the old value is unknown.
                let before = get().unwrap_or(0);
                if set(FAST_TIMERSLACK_NS) {
                    self.saved = Some(before);
                }
            }
            (false, Some(before)) if set(before) => self.saved = None,
            _ => {}
        }
    }
}

/// Apply the pacing slack to the calling thread: 1 ns while pacing sub-2 ms frames, and the
/// thread's own earlier slack once that stops. Idempotent and cheap (one thread-local compare);
/// call it when pacing starts and stops.
pub fn set_frame_timerslack(period: Option<Duration>) {
    thread_local! { static STATE: std::cell::Cell<SlackState> = const { std::cell::Cell::new(SlackState { saved: None }) }; }
    let fast = frame_timerslack_ns(period) == FAST_TIMERSLACK_NS;
    STATE.with(|c| {
        let mut st = c.get();
        st.step(
            fast,
            || {
                // SAFETY: PR_GET_TIMERSLACK only reads the calling thread's timer slack.
                let v = unsafe { libc::prctl(libc::PR_GET_TIMERSLACK, 0, 0, 0, 0) };
                u64::try_from(v).ok()
            },
            |ns| {
                // SAFETY: PR_SET_TIMERSLACK only changes the calling thread's timer slack.
                unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, ns as libc::c_ulong, 0, 0, 0) == 0 }
            },
        );
        c.set(st);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(dot: u32, h: u16, v: u16, f: ModeFlag) -> randr::ModeInfo {
        randr::ModeInfo { dot_clock: dot, htotal: h, vtotal: v, mode_flags: f, ..Default::default() }
    }

    #[test]
    fn exact_periods_any_hz() {
        let n = ModeFlag::from(0u32);
        assert_eq!(mode_period_ns(&mode(148_500_000, 2200, 1125, n)), Some(16_666_667));
        assert_eq!(mode_period_ns(&mode(1_425_600_000, 4000, 2227, n)), Some(6_248_597));
        assert_eq!(mode_period_ns(&mode(2_304_000_000, 2000, 1125, n)), Some(976_563)); // 1024 Hz
        assert_eq!(mode_period_ns(&mode(2_188_800_000, 1440, 760, n)), Some(500_000)); // 2000 Hz
        assert_eq!(mode_period_ns(&mode(1_680_000_000, 800, 525, n)), Some(250_000)); // 4000 Hz
        assert_eq!(mode_period_ns(&mode(0, 2000, 1125, n)), None);
        assert_eq!(mode_period_ns(&mode(u32::MAX, 1, 1, n)), None); // > 100 kHz
        assert_eq!(mode_period_ns(&mode(148_500_000, 0, 1125, n)), None);
        assert_eq!(mode_refresh_mhz(&mode(74_250_000, 2200, 1125, ModeFlag::INTERLACE)), Some(60_000));
        assert_eq!(mode_refresh_mhz(&mode(25_175_000, 800, 525, ModeFlag::DOUBLE_SCAN)), Some(29_970));
        assert_eq!(mode_period_ns(&mode(74_250_000, 2200, 1125, ModeFlag::INTERLACE)), Some(16_666_667));
        assert_eq!(hz_from_period(976_563), 1024);
        assert_eq!(hz_from_period(250_000), 4000);
        assert_eq!(hz_from_period(0), 1_000_000_000);
    }

    #[test]
    fn refresh_hz_respects_flags_and_bounds() {
        let n = ModeFlag::from(0u32);
        let hz = mode_refresh_hz(&mode(2_304_000_000, 2000, 1125, n)).unwrap();
        assert!((hz - 1024.0).abs() < 1e-9);
        let hz = mode_refresh_hz(&mode(74_250_000, 2200, 1125, ModeFlag::INTERLACE)).unwrap();
        assert!((hz - 60.0).abs() < 1e-9);
        assert_eq!(mode_refresh_hz(&mode(u32::MAX, 1, 1, n)), None);
        assert_eq!(mode_refresh_hz(&mode(0, 1, 1, n)), None);
        assert!(sane_hz(100_000.0));
        assert!(!sane_hz(100_000.5));
        assert!(!sane_hz(f64::NAN));
        assert!(!sane_hz(f64::INFINITY));
        assert!(!sane_hz(0.0));
    }

    #[test]
    fn period_from_hz_rounds_and_rejects() {
        assert_eq!(period_from_hz(1024.0), Some(Duration::from_nanos(976_563)));
        assert_eq!(period_from_hz(4000.0), Some(Duration::from_nanos(250_000)));
        assert_eq!(period_from_hz(100_000.0), Some(Duration::from_nanos(10_000)));
        assert_eq!(period_from_hz(200_000.0), None);
        assert_eq!(period_from_hz(-1.0), None);
    }

    #[test]
    fn measured_period_overrides_wrapped_randr() {
        let mut m = MeasuredPeriod::default();
        for i in 0..40u64 {
            m.note(i * 976_563, i);
        }
        assert_eq!(m.period_ns(), Some(976_563));
        assert_eq!(m.reconcile(Some(2_000_000)), Some(976_563)); // wrapped dot clock → wrong 500 Hz
        assert_eq!(m.reconcile(Some(976_000)), Some(976_000)); // within 1 %: keep RandR
        assert_eq!(m.reconcile(None), Some(976_563));
        m.reset();
        assert_eq!(m.period_ns(), None);
        assert_eq!(m.reconcile(Some(6_944_444)), Some(6_944_444));
    }

    #[test]
    fn measured_period_handles_skipped_vblanks_and_noise() {
        let mut m = MeasuredPeriod::default();
        let (mut t, mut msc) = (0u64, 0u64);
        for i in 0..64u64 {
            // Every 4th sample skipped two vblanks; one outlier sample jitters by 30 µs.
            let step = if i % 4 == 3 { 3 } else { 1 };
            t += 250_000 * step + if i == 10 { 30_000 } else { 0 };
            msc += step;
            m.note(t, msc);
        }
        let p = m.period_ns().unwrap();
        assert!(p.abs_diff(250_000) < 2_000, "{p}");
    }

    #[test]
    fn crtc_lookup_per_monitor() {
        let crtcs = [
            CrtcRate { x: 0, y: 0, w: 3840, h: 2160, period_ns: 6_944_444 },
            CrtcRate { x: 3840, y: 0, w: 1920, h: 1080, period_ns: 976_563 },
        ];
        assert_eq!(period_at(&crtcs, 10, 10), Some(6_944_444));
        assert_eq!(period_at(&crtcs, 3900, 10), Some(976_563));
        assert_eq!(period_at(&crtcs, 3900, 1500), None);
        assert_eq!(period_for_rect(&crtcs, 3000, 0, 1200, 500), Some(6_944_444));
        assert_eq!(period_for_rect(&crtcs, 3700, 0, 1200, 500), Some(976_563));
        assert_eq!(period_for_rect(&crtcs, -500, -500, 10, 10), None);
    }

    #[test]
    fn timerslack_policy() {
        assert_eq!(frame_timerslack_ns(None), 50_000);
        assert_eq!(frame_timerslack_ns(Some(Duration::from_nanos(6_944_444))), 50_000);
        assert_eq!(frame_timerslack_ns(Some(Duration::from_nanos(976_563))), 1);
        let get = || {
            // SAFETY: PR_GET_TIMERSLACK reads the calling thread's slack.
            unsafe { libc::prctl(libc::PR_GET_TIMERSLACK, 0, 0, 0, 0) }
        };
        // A thread with its own slack gets exactly that back, not 50 µs.
        // SAFETY: changes only this test thread's slack.
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, 77_000 as libc::c_ulong, 0, 0, 0) }, 0);
        set_frame_timerslack(None);
        assert_eq!(get(), 77_000, "not pacing yet: untouched");
        set_frame_timerslack(Some(Duration::from_micros(250)));
        assert_eq!(get(), 1);
        set_frame_timerslack(Some(Duration::from_micros(500)));
        assert_eq!(get(), 1);
        set_frame_timerslack(None);
        assert_eq!(get(), 77_000);
        set_frame_timerslack(None);
        assert_eq!(get(), 77_000);
    }

    #[test]
    fn timerslack_state_saves_restores_and_caches_only_success() {
        let mut st = SlackState::default();
        let mut sets = Vec::new();
        // Leaving pacing that never started: no call at all.
        st.step(false, || panic!("no read"), |_| panic!("no write"));
        // Start: the old value is saved, the fast one set.
        st.step(true, || Some(120_000), |v| { sets.push(v); true });
        assert_eq!(st.saved, Some(120_000));
        // Again: nothing to do.
        st.step(true, || panic!("no read"), |_| panic!("no write"));
        // Stop: the saved value goes back.
        st.step(false, || panic!("no read"), |v| { sets.push(v); true });
        assert_eq!((st.saved, sets.as_slice()), (None, &[1, 120_000][..]));

        // A failing set is not cached: the next call tries again.
        let mut st = SlackState::default();
        st.step(true, || Some(50_000), |_| false);
        assert_eq!(st.saved, None);
        st.step(true, || Some(50_000), |_| true);
        assert_eq!(st.saved, Some(50_000));
        st.step(false, || None, |_| false);
        assert_eq!(st.saved, Some(50_000), "restore failed: still ours, retried later");
        st.step(false, || None, |v| v == 50_000);
        assert_eq!(st.saved, None);

        // Unknown old value: restore asks for the thread default (0).
        let mut st = SlackState::default();
        st.step(true, || None, |_| true);
        let mut back = None;
        st.step(false, || None, |v| { back = Some(v); true });
        assert_eq!(back, Some(0));
    }

    #[test]
    fn helpers_take_any_u64_without_overflow() {
        let n = ModeFlag::from(0u32);
        let all = ModeFlag::DOUBLE_SCAN | ModeFlag::INTERLACE;
        for (clk, h, v, f) in [
            (u64::MAX, u64::MAX, u64::MAX, n),
            (u64::MAX, u64::MAX, u64::MAX, all),
            (1, u64::MAX, u64::MAX, ModeFlag::DOUBLE_SCAN),
            (u64::MAX, 1, 1, n),
            (0, u64::MAX, u64::MAX, n),
            (u64::MAX, 0, u64::MAX, n),
        ] {
            assert_eq!(period_ns_from_timings(clk, h, v, f), None, "{clk} {h} {v}");
            let _ = refresh_hz_from_timings(clk, h, v, f);
        }
        // A huge but consistent mode still has its exact period: 2^40 dots per frame at 2^40 Hz.
        assert_eq!(period_ns_from_timings(1 << 40, 1 << 20, 1 << 20, n), Some(1_000_000_000));
        assert_eq!(hz_from_period(u64::MAX), 0);
        assert_eq!(hz_from_period(1), 1_000_000_000);
        // Reconcile with any RandR period.
        let mut m = MeasuredPeriod::default();
        for i in 0..20u64 {
            m.note(i * 1_000_000, i);
        }
        assert_eq!(m.reconcile(Some(u64::MAX)), Some(1_000_000));
        assert_eq!(m.reconcile(Some(0)), Some(1_000_000));
        // Note never overflows on wrapping counters or timestamps.
        m.note(u64::MAX, u64::MAX);
        m.note(0, 0);
        // Overlap of the largest rectangles passes i64 but still fits u64.
        let c = CrtcRate { x: i32::MIN, y: i32::MIN, w: u32::MAX, h: u32::MAX, period_ns: 1 };
        assert_eq!(c.overlap(i32::MIN, i32::MIN, u32::MAX, u32::MAX), u64::from(u32::MAX) * u64::from(u32::MAX));
        assert!(c.contains(i32::MAX - 1, i32::MAX - 1));
        assert_eq!(period_from_hz(f64::MIN_POSITIVE), Some(Duration::from_nanos(u64::MAX)));
    }

    #[test]
    fn ppoll_ns_times_out_precisely() {
        let t0 = std::time::Instant::now();
        let n = ppoll_ns(&mut [], Some(Duration::from_micros(300))).unwrap();
        assert_eq!(n, 0);
        assert!(t0.elapsed() >= Duration::from_micros(300));
    }
}
