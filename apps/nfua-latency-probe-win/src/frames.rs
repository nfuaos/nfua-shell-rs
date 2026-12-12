//! Frame-pacing statistics from DXGI frame statistics (platform-neutral math).
//!
//! Per `DXGI_FRAME_STATISTICS`:
//!
//! * `PresentCount` / `PresentRefreshCount`: the last frame that reached the screen and the
//!   VBlank it was shown at. Between two samples `d_present` new frames were shown over
//!   `d_refresh` VBlanks; with `Present(1, 0)` every VBlank carries a new frame, so
//!   `d_refresh − d_present` VBlanks repeated an old frame (**missed**, one **late** incident).
//! * `SyncRefreshCount` / `SyncQPCTime`: a VBlank and the QPC time the scheduler sampled at it.
//!   These pairs, and only these, time the display: the refresh period is a least-squares fit of
//!   `SyncQPCTime` over `SyncRefreshCount` (exact for 59.94 Hz or 143.856 Hz modes, no integer
//!   `dmDisplayFrequency`), and **drift σ** is the scatter of the stamps around that line.
//! * A sample with the same `PresentCount` as the last one (no new frame shown yet) is ignored,
//!   also by the presentation-mode vote. A disjoint statistics window is an **unknown gap**: the
//!   probe lost track, which proves nothing about the screen (never a skip, never clean).
//!
//! Frame times are counted in VBlanks per shown frame and converted with the fitted period. When
//! several frames were shown between two samples over more VBlanks than frames, the repeats are
//! proven but not which frame they hit: they count as **aggregate** loss (missed VBlanks and the
//! detector's confirmed skips), and none of those frames enters the frame-time tail or becomes
//! the longest stall.
//!
//! A proof certifies `ZERO SKIP` only after [`MIN_PROOF_NS`] of real samples ([`FrameStats::certified`]).

use nfua_probe_core::frames::FrameSkipStats;

/// Real samples a proof needs (10.0 s of VBlank stamps).
pub const MIN_PROOF_NS: u64 = 10_000_000_000;
/// VBlanks per frame tracked one by one; longer frames share the last bucket.
const REFRESH_BUCKETS: usize = 64;

/// `DXGI_FRAME_PRESENTATION_MODE`.
pub mod mode {
    pub const COMPOSED: u32 = 0;
    pub const OVERLAY: u32 = 1;
    /// Neither composed nor overlay: says nothing about independent flip.
    pub const NONE: u32 = 2;
    pub const COMPOSITION_FAILURE: u32 = 3;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub present: u32,
    pub present_refresh: u32,
    pub sync: u32,
    pub qpc_ns: u64,
    /// `DXGI_FRAME_PRESENTATION_MODE` when the media statistics are available.
    pub mode: Option<u32>,
}

/// Online least squares of `y` over `x` (both relative to the first point).
#[derive(Debug, Clone, Copy, Default)]
struct Fit {
    n: f64,
    sx: f64,
    sy: f64,
    sxx: f64,
    sxy: f64,
    syy: f64,
}

impl Fit {
    fn add(&mut self, x: f64, y: f64) {
        self.n += 1.0;
        self.sx += x;
        self.sy += y;
        self.sxx += x * x;
        self.sxy += x * y;
        self.syy += y * y;
    }

    fn sxx_c(&self) -> f64 {
        self.sxx - self.sx * self.sx / self.n
    }

    fn slope(&self) -> Option<f64> {
        (self.n >= 2.0 && self.sxx_c() > 0.0).then(|| (self.sxy - self.sx * self.sy / self.n) / self.sxx_c())
    }

    /// Standard deviation of the residuals around the fitted line.
    fn residual_sigma(&self) -> f64 {
        if self.n < 3.0 || self.sxx_c() <= 0.0 {
            return 0.0;
        }
        let sxy = self.sxy - self.sx * self.sy / self.n;
        let syy = self.syy - self.sy * self.sy / self.n;
        ((syy - sxy * sxy / self.sxx_c()).max(0.0) / self.n).sqrt()
    }
}

#[derive(Debug, Clone)]
pub struct FrameStats {
    /// The display mode's nominal period (ns), used until the stamps measure one.
    pub nominal_period_ns: u64,
    pub frames: u64,
    pub missed: u64,
    pub late: u64,
    /// Disjoint statistics windows: unknown gaps, not skips.
    pub dropped: u64,
    /// Frames of multi-present samples with repeats: shown, but their own times are unknown.
    pub unattributed: u64,
    last: Option<Sample>,
    /// The first sync pair of the current window (the fit's origin).
    origin: Option<(u32, u64)>,
    fit: Fit,
    /// Shown frames by VBlanks on screen (`[1]` = one refresh each).
    refreshes: [u64; REFRESH_BUCKETS],
    /// QPC span covered by real samples, summed over windows.
    covered_ns: u64,
    window_start_ns: Option<u64>,
    pub composed: u64,
    pub direct: u64,
    /// The shared frame-skip detector, fed with the VBlanks each shown frame stayed on screen
    /// (`PresentRefreshCount` deltas).
    pub skip: FrameSkipStats,
}

impl FrameStats {
    pub fn new(nominal_period_ns: u64) -> Self {
        Self {
            nominal_period_ns,
            frames: 0,
            missed: 0,
            late: 0,
            dropped: 0,
            unattributed: 0,
            last: None,
            origin: None,
            fit: Fit::default(),
            refreshes: [0; REFRESH_BUCKETS],
            covered_ns: 0,
            window_start_ns: None,
            composed: 0,
            direct: 0,
            skip: FrameSkipStats::with_period_ns(nominal_period_ns as f64),
        }
    }

    /// DXGI lost track: one drop, and the next sample starts a new window.
    pub fn disjoint(&mut self) {
        self.dropped += 1;
        self.skip.discontinuity();
        self.close_window();
    }

    fn close_window(&mut self) {
        if let (Some(start), Some(last)) = (self.window_start_ns, self.last) {
            self.covered_ns += last.qpc_ns.saturating_sub(start);
        }
        self.window_start_ns = None;
        self.last = None;
    }

    pub fn on_sample(&mut self, s: Sample) {
        let Some(prev) = self.last else {
            self.vote(s.mode);
            self.window_start_ns = Some(s.qpc_ns);
            self.last = Some(s);
            self.add_sync(s);
            return;
        };
        if s.present == prev.present {
            // No new frame on screen since the last sample.
            return;
        }
        let d_present = s.present.wrapping_sub(prev.present);
        let d_refresh = s.present_refresh.wrapping_sub(prev.present_refresh);
        if d_present > 1_000_000 || d_refresh > 1_000_000 || s.qpc_ns < prev.qpc_ns {
            self.disjoint();
            return;
        }
        self.vote(s.mode);
        self.frames += u64::from(d_present);
        let extra = d_refresh.saturating_sub(d_present);
        if extra > 0 {
            self.missed += u64::from(extra);
            self.late += 1;
        }
        self.add_sync(s);
        if d_present == 1 {
            self.refreshes[(1 + extra as usize).min(REFRESH_BUCKETS - 1)] += 1;
        } else if extra == 0 {
            self.refreshes[1] += u64::from(d_present);
        } else {
            self.unattributed += u64::from(d_present);
        }
        // The detector times refresh counts with the fitted period once there is one.
        let measured = self.measured_period_ns();
        self.skip.on_present_span(u64::from(d_present), u64::from(d_present + extra), measured);
        self.last = Some(s);
    }

    fn vote(&mut self, m: Option<u32>) {
        match m {
            Some(mode::COMPOSED | mode::COMPOSITION_FAILURE) => self.composed += 1,
            Some(mode::OVERLAY) => self.direct += 1,
            // `NONE` (and anything newer) is no evidence either way.
            Some(mode::NONE) | Some(_) | None => {}
        }
    }

    fn add_sync(&mut self, s: Sample) {
        let (o_sync, o_qpc) = *self.origin.get_or_insert((s.sync, s.qpc_ns));
        let x = f64::from(s.sync.wrapping_sub(o_sync));
        if x > 1e6 {
            return;
        }
        self.fit.add(x, s.qpc_ns as f64 - o_qpc as f64);
    }

    /// Time covered by real samples (ns).
    pub fn covered_ns(&self) -> u64 {
        let open = match (self.window_start_ns, self.last) {
            (Some(a), Some(l)) => l.qpc_ns.saturating_sub(a),
            _ => 0,
        };
        self.covered_ns + open
    }

    /// At least 10.0 s of samples and not cut short: the proof is complete. (`ZERO SKIP` needs
    /// that and no unknown gap as well: [`FrameStats::zero_skip`].)
    pub fn certified(&self, stopped_early: bool) -> bool {
        !stopped_early && self.frames > 0 && self.covered_ns() >= MIN_PROOF_NS
    }

    /// Complete, no missed VBlank and no hole in the statistics.
    pub fn zero_skip(&self, stopped_early: bool) -> bool {
        self.certified(stopped_early) && self.missed == 0 && self.dropped == 0
    }

    /// What the shared detector needs to know about the whole proof.
    pub fn context(&self, stopped_early: bool) -> nfua_probe_core::frames::ProofContext {
        nfua_probe_core::frames::ProofContext { running: false, complete: self.certified(stopped_early), backend_skips: self.missed, gaps: 0 }
    }

    /// Refresh period fitted to the VBlank stamps.
    pub fn measured_period_ns(&self) -> Option<f64> {
        self.fit.slope().filter(|v| v.is_finite() && *v > 0.0)
    }

    /// The period frames are timed with: measured, else nominal.
    fn period_ns(&self) -> f64 {
        self.measured_period_ns().unwrap_or(self.nominal_period_ns as f64)
    }

    /// Scatter of the VBlank stamps around the fitted refresh grid (ns).
    pub fn drift_sigma_ns(&self) -> f64 {
        self.fit.residual_sigma()
    }

    /// Frame time at quantile `q` (µs) of the shown frames.
    pub fn frametime_us(&self, q: f64) -> Option<f64> {
        let total: u64 = self.refreshes.iter().sum();
        if total == 0 || !(0.0..=1.0).contains(&q) {
            return None;
        }
        let rank = ((q * total as f64).ceil() as u64).clamp(1, total);
        let mut seen = 0;
        for (n, &c) in self.refreshes.iter().enumerate() {
            seen += c;
            if seen >= rank {
                return Some(n as f64 * self.period_ns() / 1000.0);
            }
        }
        None
    }

    /// Independent flip / overlay for most samples (`NONE` votes for nothing).
    pub fn direct(&self) -> bool {
        self.direct > self.composed
    }
}

/// The mode rate (Hz) closest to `measured_hz` among `modes` (the output's mode list at the
/// current resolution), else `fallback`.
pub fn nominal_hz(modes: &[f64], measured_hz: Option<f64>, fallback: f64) -> f64 {
    let Some(m) = measured_hz.filter(|v| v.is_finite() && *v > 0.0) else {
        return modes.iter().copied().find(|v| v.floor() as u64 == fallback as u64).unwrap_or(fallback);
    };
    modes.iter().copied().filter(|v| v.is_finite() && *v > 0.0).min_by(|a, b| (a - m).abs().total_cmp(&(b - m).abs())).filter(|v| (v - m).abs() / m < 0.02).unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` frames at `period_ns`, frame `slow` staying on screen for `hold` refreshes.
    fn run(st: &mut FrameStats, period_ns: f64, n: u32, slow: Option<(u32, u32)>, mode: Option<u32>) {
        let mut vblank = 1000u32;
        for i in 0..n {
            vblank += match slow {
                Some((at, hold)) if at == i => hold,
                _ => 1,
            };
            // The scheduler samples the clock one VBlank after the frame was shown.
            let sync = vblank + 1;
            st.on_sample(Sample { present: i, present_refresh: vblank, sync, qpc_ns: (f64::from(sync) * period_ns) as u64, mode });
        }
    }

    #[test]
    fn refresh_count_deltas_feed_the_skip_detector() {
        let p = 6_944_444.0;
        let mut st = FrameStats::new(6_944_444);
        // Frame 300 stays 2 refreshes (1 skip), frame 900 stays 3 (2 skips).
        run(&mut st, p, 600, Some((300, 2)), Some(mode::OVERLAY));
        assert_eq!(st.skip.skipped, 1);
        assert_eq!(st.skip.stalls, 1);
        assert_eq!(st.skip.longest_ns, 13_888_888);
        let mut st = FrameStats::new(6_944_444);
        run(&mut st, p, 1200, Some((900, 3)), Some(mode::OVERLAY));
        assert_eq!(st.skip.skipped, 2);
        assert_eq!(st.skip.intervals, 1199);
    }

    #[test]
    fn a_repeated_frame_is_one_miss_and_one_late_incident() {
        let p = 6_944_444.0;
        let mut st = FrameStats::new(6_944_444);
        run(&mut st, p, 1440, Some((700, 2)), Some(mode::OVERLAY));
        assert_eq!((st.frames, st.missed, st.late, st.dropped), (1439, 1, 1, 0));
        assert!((st.measured_period_ns().unwrap() - p).abs() < 1.0);
        assert!(st.drift_sigma_ns() < 1.0);
        let p50 = st.frametime_us(0.5).unwrap();
        assert!((p50 - 6944.444).abs() < 0.01, "{p50}");
        assert!((st.frametime_us(1.0).unwrap() - 2.0 * 6944.444).abs() < 0.01, "the held frame is two refreshes");
        assert!(st.direct());
        st.disjoint();
        assert_eq!(st.dropped, 1);
        // Repeated samples (no new frame yet) change nothing, not even the mode vote.
        let before = (st.frames, st.composed, st.direct);
        st.on_sample(Sample { present: 5000, present_refresh: 9000, sync: 9000, qpc_ns: 1, mode: Some(mode::COMPOSED) });
        for _ in 0..5 {
            st.on_sample(Sample { present: 5000, present_refresh: 9001, sync: 9002, qpc_ns: 2, mode: Some(mode::COMPOSED) });
        }
        assert_eq!((st.frames, st.composed, st.direct), (before.0, before.1 + 1, before.2));
    }

    #[test]
    fn a_59_94_hz_mode_has_no_drift_and_its_exact_rate() {
        let p = 1e9 * 1001.0 / 60_000.0;
        // Nominal from the truncated 59 Hz of DEVMODE: the stamps still give the exact period.
        let mut st = FrameStats::new(1_000_000_000 / 59);
        run(&mut st, p, 1200, None, Some(mode::COMPOSED));
        let hz = 1e9 / st.measured_period_ns().unwrap();
        assert!((hz - 59.94).abs() < 0.001, "{hz}");
        assert!(st.drift_sigma_ns() < 1_000.0, "{} ns of drift on a perfect 59.94 Hz", st.drift_sigma_ns());
        assert!(!st.direct());
        assert_eq!(nominal_hz(&[59.0, 59.94005994, 60.0], Some(hz), 59.0), 59.94005994);
        assert_eq!(nominal_hz(&[144.0, 120.0], Some(59.94), 59.0), 59.0, "no mode near the measurement");
        assert_eq!(nominal_hz(&[], None, 144.0), 144.0);
    }

    #[test]
    fn several_frames_between_samples_report_only_their_aggregate_loss() {
        let p = 1e9 / 144.0;
        let mut st = FrameStats::new(p as u64);
        let t = |present: u32, pr: u32| Sample { present, present_refresh: pr, sync: pr, qpc_ns: (f64::from(pr) * p) as u64, mode: None };
        st.on_sample(t(10, 100));
        // Four new frames over six VBlanks: two repeats, on frames nobody can name.
        st.on_sample(t(14, 106));
        assert_eq!((st.frames, st.missed, st.late, st.unattributed), (4, 2, 1, 4));
        assert_eq!(st.frametime_us(1.0), None, "no frame is charged a 3-refresh stall");
        assert_eq!((st.skip.aggregate_skipped, st.skip.longest_ns, st.skip.stalls), (2, 0, 0));
        assert_eq!(st.skip.confirmed_skips(), 2);
        // Then ordinary one-frame samples: the tail is exact again.
        st.on_sample(t(15, 107));
        st.on_sample(t(16, 109));
        assert!((st.frametime_us(1.0).unwrap() - 2.0 * p / 1000.0).abs() < 0.1);
        assert!((st.frametime_us(0.5).unwrap() - p / 1000.0).abs() < 0.1);
        assert_eq!(st.skip.confirmed_skips(), 3);
        // Four frames over four VBlanks: four exact one-refresh frames.
        st.on_sample(t(20, 113));
        assert_eq!(st.unattributed, 4);
        assert_eq!(st.skip.intervals, 2 + 4);
        assert!(!st.zero_skip(false));
        // A sample going back in time or jumping by millions is a lost window: a gap, not a skip.
        let before = st.skip.confirmed_skips();
        st.on_sample(t(13, 114));
        assert_eq!(st.dropped, 1);
        assert_eq!(st.skip.gaps, 1);
        assert_eq!(st.skip.confirmed_skips(), before);
    }

    #[test]
    fn a_disjoint_window_keeps_zero_skip_from_being_claimed() {
        let p = 1e9 / 144.0;
        let mut st = FrameStats::new(p as u64);
        run(&mut st, p, 1450, None, Some(mode::OVERLAY));
        assert!(st.zero_skip(false));
        let ctx = st.context(false);
        assert_eq!(st.skip.verdict(nfua_probe_core::frames::ScanoutPath::Direct, ctx), nfua_probe_core::frames::FrameVerdict::Clean(nfua_probe_core::frames::ScanoutPath::Direct));
        st.disjoint();
        assert!(st.certified(false) && !st.zero_skip(false));
        assert_eq!(st.skip.verdict(nfua_probe_core::frames::ScanoutPath::Direct, st.context(false)), nfua_probe_core::frames::FrameVerdict::UnknownGaps(1));
        // Cut short: incomplete, never green.
        let mut st = FrameStats::new(p as u64);
        run(&mut st, p, 1450, None, Some(mode::OVERLAY));
        assert_eq!(st.skip.verdict(nfua_probe_core::frames::ScanoutPath::Direct, st.context(true)), nfua_probe_core::frames::FrameVerdict::Incomplete);
    }

    #[test]
    fn the_skip_detector_times_refreshes_with_the_fitted_period() {
        // A 59.94 Hz mode reported as nominal 60 Hz: the held frame is 2 × 16.683 ms.
        let p = 1e9 * 1001.0 / 60_000.0;
        let mut st = FrameStats::new(16_666_667);
        run(&mut st, p, 300, Some((200, 2)), Some(mode::OVERLAY));
        assert_eq!(st.skip.skipped, 1);
        assert!((st.skip.longest_ns as f64 - 2.0 * p).abs() < 50.0, "{}", st.skip.longest_ns);
    }

    #[test]
    fn a_sample_going_back_is_a_lost_window() {
        let p = 1e9 / 144.0;
        let mut st = FrameStats::new(p as u64);
        let t = |present: u32, pr: u32| Sample { present, present_refresh: pr, sync: pr, qpc_ns: (f64::from(pr) * p) as u64, mode: None };
        st.on_sample(t(10, 100));
        st.on_sample(t(14, 106));
        // A sample going back in time or jumping by millions is a lost window.
        st.on_sample(t(13, 107));
        assert_eq!(st.dropped, 1);
    }

    #[test]
    fn presentation_mode_none_is_never_direct() {
        let mut st = FrameStats::new(16_666_667);
        run(&mut st, 16_666_667.0, 100, None, Some(mode::NONE));
        assert_eq!((st.direct, st.composed), (0, 0));
        assert!(!st.direct());
        let mut st = FrameStats::new(16_666_667);
        run(&mut st, 16_666_667.0, 100, None, Some(mode::COMPOSITION_FAILURE));
        assert!(!st.direct());
    }

    #[test]
    fn zero_skip_needs_ten_full_seconds_and_no_early_stop() {
        let p = 1e9 / 144.0;
        let mut st = FrameStats::new(p as u64);
        run(&mut st, p, 1, None, None);
        assert!(!st.certified(false), "one sample proves nothing");
        let mut st = FrameStats::new(p as u64);
        run(&mut st, p, 1440, None, None);
        assert!(st.covered_ns() < MIN_PROOF_NS, "1440 frames at 144 Hz are a hair under 10 s");
        assert!(!st.certified(false));
        let mut st = FrameStats::new(p as u64);
        run(&mut st, p, 1450, None, None);
        assert!(st.certified(false));
        assert!(!st.certified(true), "Esc before the end never certifies");
        // A disjoint window keeps the time already covered, not the gap.
        let mut st = FrameStats::new(p as u64);
        run(&mut st, p, 800, None, None);
        let covered = st.covered_ns();
        st.disjoint();
        assert_eq!(st.covered_ns(), covered);
    }
}
