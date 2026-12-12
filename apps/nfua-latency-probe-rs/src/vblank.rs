//! Pure VBlank bookkeeping for the frame-skip proof.
//!
//! Per completion `i` (target `τ_i`, actual `m_i`, `ust_i`):
//! * `missed += max(0, m_i − m_{i−1} − 1)`: a VBlank showed the previous frame again (stutter);
//! * `late += (m_i > τ_i)`;
//! * `discarded += (mode == Skip)`: the server dropped the frame.
//!
//! Those three describe the same incidents from different sides (a late frame is also a repeated
//! VBlank), so the published count, [`VblankStats::skips`], counts every lost refresh **once**:
//! a discarded frame is one, a late frame is the VBlanks it left showing the previous frame.
//!
//! A VBlank counter the probe estimated from wall time (GLX without `GLX_SGI_video_sync`) is no
//! proof: such frames are counted as [`VblankStats::estimated`] and never certify anything.
//!
//! Every VBlank-stamped frame also feeds the shared frame-skip detector
//! ([`nfua_probe_core::frames::FrameSkipStats`]): the interval between two frames on screen against
//! the refresh period, `round(dt / T) − 1` skipped slots past `1.5·T`.
//!
//! Drift `r_i = (ust_i − ust_0) − (m_i − m_0)·T` (exact integer math, no float creep over a million
//! frames), slack `s_i = ust_i − t_submit_i`, and the verdict **ZERO SKIP** only when missed, late
//! and discarded are all 0 over at least ten seconds.

use std::collections::VecDeque;

use nfua_probe_core::frames::FrameSkipStats;

use crate::hist::FixedHist;

/// How a frame reached the screen (`PresentCompleteMode`, or the GLX estimate).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Flip,
    Copy,
    SuboptimalCopy,
    Skip,
    /// GLX: the swap finished, the driver does not say how.
    Swap,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Flip => "FLIP",
            Mode::Copy => "COPY",
            Mode::SuboptimalCopy => "SUBOPTIMAL_COPY",
            Mode::Skip => "SKIP",
            Mode::Swap => "SWAP",
        }
    }
}

/// One finished frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Completion {
    pub target_msc: u64,
    pub msc: u64,
    /// VBlank time on `CLOCK_MONOTONIC` in ns; 0 when the driver gives none.
    pub ust_ns: u64,
    /// When the frame was submitted (same clock).
    pub submit_ns: u64,
    pub mode: Mode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipKind {
    /// This many VBlanks repeated the previous frame.
    Missed(u64),
    Late,
    Discarded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkipEvent {
    pub frame: u64,
    pub msc: u64,
    pub kind: SkipKind,
}

/// Minimum clean run for a ZERO SKIP verdict.
pub const PROOF_MIN_NS: u64 = 10_000_000_000;
/// Skip events kept for the results table.
pub const KEEP_EVENTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Not enough frames yet.
    Running,
    ZeroSkip,
    Skips(u64),
    /// The server never gave a VBlank counter.
    NoVblank,
}

#[derive(Debug, Clone)]
pub struct VblankStats {
    pub period_ns: u64,
    pub frames: u64,
    pub missed: u64,
    pub late: u64,
    pub discarded: u64,
    pub flips: u64,
    pub copies: u64,
    pub last_mode: Option<Mode>,
    pub first: Option<(u64, u64)>,
    pub last_msc: Option<u64>,
    pub last_ust: u64,
    /// Largest |drift| (ns).
    pub drift_max_ns: u64,
    drift_n: u64,
    drift_mean: f64,
    drift_m2: f64,
    /// `ust − submit` in µs.
    pub slack: FixedHist,
    /// Time between consecutive VBlank-stamped frames on screen, µs.
    pub frametime: FixedHist,
    pub events: VecDeque<SkipEvent>,
    /// The server answered with `msc == 0`.
    pub zero_msc: bool,
    /// Lost refreshes, each counted once (the published `dropped_frames`).
    pub dropped: u64,
    /// The last VBlank a discarded frame already counted as lost.
    discarded_msc: Option<u64>,
    /// Frames whose VBlank was only estimated from wall time (no real counter).
    pub estimated: u64,
    /// Skipped refresh slots from the VBlank stamps of the frames on screen.
    pub skip: FrameSkipStats,
}

impl VblankStats {
    pub fn new(period_ns: u64) -> Self {
        Self {
            period_ns,
            frames: 0,
            missed: 0,
            late: 0,
            discarded: 0,
            flips: 0,
            copies: 0,
            last_mode: None,
            first: None,
            last_msc: None,
            last_ust: 0,
            drift_max_ns: 0,
            drift_n: 0,
            drift_mean: 0.0,
            drift_m2: 0.0,
            slack: FixedHist::new(),
            frametime: FixedHist::new(),
            events: VecDeque::with_capacity(KEEP_EVENTS),
            zero_msc: false,
            dropped: 0,
            discarded_msc: None,
            estimated: 0,
            skip: FrameSkipStats::with_period_ns(period_ns as f64),
        }
    }

    /// A first estimate of the refresh period (measured from the VBlank counter when RandR gives
    /// none) for pacing and drift: the drift starts over on it. The frame-skip detector keeps
    /// holding its intervals for the run's final measurement ([`VblankStats::finish_period`]).
    pub fn set_period(&mut self, period_ns: u64) {
        if self.period_ns > 0 || period_ns == 0 {
            return;
        }
        self.period_ns = period_ns;
        self.first = None;
        self.drift_max_ns = 0;
        self.drift_n = 0;
        self.drift_mean = 0.0;
        self.drift_m2 = 0.0;
    }

    /// The run is over: a detector still without a period (no RandR rate) classifies what it
    /// held against the period measured over the whole run, the one the result shows.
    pub fn finish_period(&mut self, measured_ns: Option<u64>) {
        if let Some(p) = measured_ns.filter(|&p| p > 0) {
            self.skip.set_period_ns(p as f64);
        }
    }

    /// A frame whose VBlank the probe could only estimate: shown, never measured. The detector
    /// measures nothing across it (an unknown gap, not a two-refresh interval).
    pub fn on_estimated(&mut self) {
        self.frames += 1;
        self.estimated += 1;
        self.last_mode = Some(Mode::Swap);
        self.skip.discontinuity();
    }

    fn note(&mut self, frame: u64, msc: u64, kind: SkipKind) {
        if self.events.len() == KEEP_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(SkipEvent { frame, msc, kind });
    }

    pub fn on_complete(&mut self, c: Completion) {
        self.frames += 1;
        self.last_mode = Some(c.mode);
        let frame = self.frames;
        if c.msc == 0 {
            self.zero_msc = true;
            return;
        }
        match c.mode {
            Mode::Flip => self.flips += 1,
            Mode::Copy | Mode::SuboptimalCopy => self.copies += 1,
            Mode::Skip | Mode::Swap => {}
        }
        if c.mode == Mode::Skip {
            self.discarded += 1;
            self.note(frame, c.msc, SkipKind::Discarded);
            // One lost refresh; the VBlank it leaves showing the previous frame is the same one.
            if self.discarded_msc.is_none_or(|m| c.msc > m) {
                self.dropped += 1;
                self.discarded_msc = Some(c.msc);
            }
            return;
        }
        let mut lost = 0;
        if let Some(prev) = self.last_msc {
            let gap = c.msc.saturating_sub(prev).saturating_sub(1);
            if gap > 0 {
                self.missed += gap;
                self.note(frame, c.msc, SkipKind::Missed(gap));
            }
            let base = self.discarded_msc.map_or(prev, |d| d.max(prev));
            lost = c.msc.saturating_sub(base).saturating_sub(1);
        }
        let late = c.target_msc > 0 && c.msc > c.target_msc;
        if late {
            self.late += 1;
            self.note(frame, c.msc, SkipKind::Late);
        }
        self.dropped += lost.max(u64::from(late));
        self.last_msc = Some(c.msc);
        if c.ust_ns == 0 {
            // No VBlank time for this frame: the detector's next interval would span two frames.
            self.skip.discontinuity();
            self.last_ust = 0;
            return;
        }
        if self.last_ust > 0 && c.ust_ns > self.last_ust {
            self.frametime.record((c.ust_ns - self.last_ust) / 1000);
        }
        self.skip.on_frame(c.ust_ns);
        self.last_ust = c.ust_ns;
        let (m0, u0) = *self.first.get_or_insert((c.msc, c.ust_ns));
        if self.period_ns > 0 {
            let r = (i128::from(c.ust_ns) - i128::from(u0))
                - (i128::from(c.msc) - i128::from(m0)) * i128::from(self.period_ns);
            let r = r.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
            self.drift_max_ns = self.drift_max_ns.max(r.unsigned_abs());
            self.drift_n += 1;
            let x = r as f64;
            let d = x - self.drift_mean;
            self.drift_mean += d / self.drift_n as f64;
            self.drift_m2 += d * (x - self.drift_mean);
        }
        if c.submit_ns > 0 && c.ust_ns >= c.submit_ns {
            self.slack.record((c.ust_ns - c.submit_ns) / 1000);
        }
    }

    /// σ of the drift in ns.
    pub fn drift_sigma_ns(&self) -> f64 {
        if self.drift_n < 2 {
            0.0
        } else {
            (self.drift_m2 / self.drift_n as f64).sqrt()
        }
    }

    /// Time covered by VBlank-stamped frames (ns).
    pub fn covered_ns(&self) -> u64 {
        match (self.first, self.last_msc) {
            (Some((m0, _)), Some(m)) => m.saturating_sub(m0).saturating_mul(self.period_ns),
            _ => 0,
        }
    }

    /// Lost refreshes, each incident counted once.
    pub fn skips(&self) -> u64 {
        self.dropped
    }

    pub fn verdict(&self, min_ns: u64) -> Verdict {
        // No real VBlank counter at all: an estimate is no proof, however clean it looks.
        if (self.zero_msc || self.estimated > 0) && self.last_msc.is_none() {
            return Verdict::NoVblank;
        }
        if self.skips() > 0 {
            return Verdict::Skips(self.skips());
        }
        if self.covered_ns() >= min_ns {
            Verdict::ZeroSkip
        } else {
            Verdict::Running
        }
    }

    /// Late-latch margin: `clamp(p99(slack) + 300 µs, 500 µs, T/2)` in ns.
    pub fn latch_margin_ns(&self) -> u64 {
        let p99 = self.slack.percentile(0.99).unwrap_or(0) * 1000;
        let hi = (self.period_ns / 2).max(500_000);
        (p99 + 300_000).clamp(500_000, hi)
    }
}

/// Input phase `φ = (t_latch − ust_prev) mod T`.
pub fn phase_ns(t_latch: u64, ust_prev: u64, period: u64) -> u64 {
    if period == 0 {
        return 0;
    }
    t_latch.wrapping_sub(ust_prev) % period
}

/// GLX estimate of the VBlank a swap landed on: `round((t_done − t_ref) / T)`.
pub fn msc_estimate(t_done: u64, t_ref: u64, period: u64) -> u64 {
    if period == 0 || t_done < t_ref {
        return 0;
    }
    (t_done - t_ref + period / 2) / period
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u64 = 6_944_444; // 144 Hz

    fn done(target: u64, msc: u64, mode: Mode) -> Completion {
        Completion { target_msc: target, msc, ust_ns: msc * T, submit_ns: msc * T - 2_000_000, mode }
    }

    #[test]
    fn a_clean_run_is_zero_skip_after_ten_seconds() {
        let mut s = VblankStats::new(T);
        for m in 1..=1441 {
            s.on_complete(done(m, m, Mode::Flip));
            if m == 100 {
                assert_eq!(s.verdict(PROOF_MIN_NS), Verdict::Running);
            }
        }
        assert_eq!(s.verdict(PROOF_MIN_NS), Verdict::Running, "1440 periods are just under 10 s");
        s.on_complete(done(1442, 1442, Mode::Flip));
        assert_eq!(s.verdict(PROOF_MIN_NS), Verdict::ZeroSkip);
        assert_eq!((s.missed, s.late, s.discarded, s.flips), (0, 0, 0, 1442));
        assert_eq!(s.slack.percentile(0.5), Some(2000));
        assert_eq!(s.drift_max_ns, 0);
    }

    #[test]
    fn gaps_late_frames_and_skips_are_counted() {
        let mut s = VblankStats::new(T);
        s.on_complete(done(1, 1, Mode::Copy));
        s.on_complete(done(2, 2, Mode::Copy));
        s.on_complete(done(3, 5, Mode::Copy)); // two repeated VBlanks, and late
        s.on_complete(done(6, 6, Mode::Skip));
        s.on_complete(done(7, 7, Mode::Copy));
        assert_eq!(s.missed, 3, "5 → 7 after the discarded frame repeats VBlank 6 too");
        assert_eq!(s.late, 1);
        assert_eq!(s.discarded, 1);
        // Lost refreshes, once each: VBlanks 3 and 4 (the late frame) and 6 (the discarded one).
        assert_eq!(s.skips(), 3);
        assert_eq!(s.verdict(0), Verdict::Skips(3));
        let kinds: Vec<SkipKind> = s.events.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![SkipKind::Missed(2), SkipKind::Late, SkipKind::Discarded, SkipKind::Missed(1)]);
    }

    #[test]
    fn no_drift_over_a_million_frames_at_1024_hz() {
        let period = 976_563;
        let mut s = VblankStats::new(period);
        for m in 1..=1_000_000u64 {
            s.on_complete(Completion { target_msc: m, msc: m, ust_ns: 1_000 + m * period, submit_ns: 0, mode: Mode::Flip });
        }
        assert_eq!(s.drift_max_ns, 0);
        assert_eq!(s.drift_sigma_ns(), 0.0);
        // A real 0.5 ns/frame mismatch shows up as 500 µs after a million frames.
        let mut s = VblankStats::new(period);
        for m in 1..=1_000_000u64 {
            let ust = (m as f64 * 976_562.5).round() as u64;
            s.on_complete(Completion { target_msc: m, msc: m, ust_ns: ust, submit_ns: 0, mode: Mode::Flip });
        }
        assert!((499_000..=501_000).contains(&s.drift_max_ns), "{}", s.drift_max_ns);
    }

    #[test]
    fn one_late_frame_is_one_drop_not_two() {
        let mut s = VblankStats::new(T);
        for m in 1..=10 {
            s.on_complete(done(m, m, Mode::Flip));
        }
        // Frame 11 lands on VBlank 12: one repeated VBlank, one late frame, one incident.
        s.on_complete(done(11, 12, Mode::Flip));
        s.on_complete(done(13, 13, Mode::Flip));
        assert_eq!((s.missed, s.late), (1, 1));
        assert_eq!(s.skips(), 1);
        // Three VBlanks late: three lost refreshes.
        s.on_complete(done(14, 17, Mode::Flip));
        assert_eq!(s.skips(), 4);
        // Two discards in a row and the frame after them: two.
        s.on_complete(done(18, 18, Mode::Skip));
        s.on_complete(done(19, 19, Mode::Skip));
        s.on_complete(done(20, 20, Mode::Flip));
        assert_eq!(s.skips(), 6);
    }

    #[test]
    fn estimated_vblanks_are_never_a_proof() {
        let mut s = VblankStats::new(T);
        for _ in 0..20_000 {
            s.on_estimated();
        }
        assert_eq!(s.frames, 20_000);
        assert_eq!(s.verdict(PROOF_MIN_NS), Verdict::NoVblank);
        assert_eq!(s.verdict(0), Verdict::NoVblank);
        assert_eq!(s.skips(), 0);
    }

    #[test]
    fn a_server_without_vblank_is_never_a_proof() {
        let mut s = VblankStats::new(T);
        for _ in 0..100 {
            s.on_complete(Completion { target_msc: 0, msc: 0, ust_ns: 0, submit_ns: 0, mode: Mode::Copy });
        }
        assert_eq!(s.verdict(0), Verdict::NoVblank);
    }

    #[test]
    fn helpers() {
        assert_eq!(phase_ns(T + 1000, T, T), 1000);
        assert_eq!(phase_ns(5, 0, 0), 0);
        assert_eq!(msc_estimate(10 * T + 100, 0, T), 10);
        assert_eq!(msc_estimate(10 * T + T / 2 + 1, 0, T), 11);
        assert_eq!(msc_estimate(1, 5, T), 0);
        let mut s = VblankStats::new(T);
        assert_eq!(s.latch_margin_ns(), 500_000);
        for _ in 0..100 {
            s.slack.record(2_000);
        }
        assert_eq!(s.latch_margin_ns(), 2_300_000);
        for _ in 0..10 {
            s.slack.record(8_000);
        }
        assert_eq!(s.latch_margin_ns(), T / 2);
        assert_eq!(Mode::Flip.label(), "FLIP");
    }
}
