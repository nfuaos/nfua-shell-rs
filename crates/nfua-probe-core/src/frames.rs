//! Frame-skip and missed-VBlank detector over the intervals between frames on screen.
//!
//! With the refresh period `T = 1e9 / refresh_hz` ns, every interval `dt` between two frames that
//! reached the screen (VBlank stamps on Linux, `PresentRefreshCount` deltas on Windows) is a
//! **stall** when `dt > 1.5·T`; it skipped exactly `round(dt / T) − 1` refresh slots. At 144 Hz
//! (`T = 6.944 ms`): 6.9 ms skips 0, 13.9 ms skips 1, 20.8 ms skips 2.
//!
//! **Longest stall** is the longest interval seen; **1 % worst** is the interval that 1 % of the
//! frames reached or exceeded (p99): an interval that really occurred, never an average. Intervals
//! up to 100 ms are kept in 10 µs buckets that remember their longest member; longer ones are kept
//! one by one.
//!
//! The verdict joins the count with the path the frames took ([`ScanoutPath`]) and with the
//! proof as a whole ([`ProofContext`]): only a **completed** proof on a direct flip, with zero
//! skips and no hole in its statistics, is `DIRECT SCANOUT`. A hole (frames lost to the probe, a
//! disjoint statistics window) is an **unknown gap**, never counted as a skip and never as clean.
//! A sample that spans several presents over more refreshes than presents (DXGI statistics read
//! late) proves a loss but not which frame it hit: it is booked as **aggregate** loss, never as
//! one frame's stall. Without a refresh period nothing can be a skip, so
//! there is no verdict either: intervals that arrive before the period is known (a display that
//! reports no rate, until the VBlank counter has measured one) are held and classified the moment
//! [`FrameSkipStats::set_period_ns`] supplies it.

use std::collections::VecDeque;

use crate::summary::Tone;

/// An interval longer than this many periods is a stall.
pub const STALL_FACTOR: f64 = 1.5;
/// Time of frames needed before a clean run gets a verdict.
pub const MIN_COVER_NS: u64 = 1_000_000_000;
/// Width of a linear bucket.
const BUCKET_NS: u64 = 10_000;
/// Linear buckets: intervals up to 100 ms.
const BUCKETS: usize = 10_000;
/// Intervals past the buckets kept one by one; beyond that only their count and the longest.
const TAIL_CAP: usize = 4096;
/// Intervals held while the period is unknown (4 MiB; 3 h at 100 Hz). Past it nothing more can
/// be classified, so the run can never be called clean.
const PENDING_CAP: usize = 1 << 20;
/// Stall events kept for the results list.
pub const KEEP_STALLS: usize = 8;

/// How frames reach the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanoutPath {
    /// Uncomposited X11 page flip, Windows independent flip / overlay.
    Direct,
    /// No compositor, but the frame is copied (a blit, a virtual display).
    Copy,
    /// A compositor queues the frames (X11 compositor, Wayland, DWM composition).
    Composited,
}

/// What the proof as a whole says, beyond the intervals the detector saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProofContext {
    /// The proof is still running.
    pub running: bool,
    /// The proof ran its full length and ended normally (no Esc, timeout, resize, minimize or
    /// occlusion).
    pub complete: bool,
    /// Lost refreshes the backend counted itself (discarded or late frames), each incident once.
    /// The badge shows the larger of this and the detector's own count.
    pub backend_skips: u64,
    /// Holes the backend saw in its statistics that the detector did not.
    pub gaps: u64,
}

impl ProofContext {
    /// A proof that ran to its end.
    pub fn complete() -> Self {
        Self { complete: true, ..Self::default() }
    }
}

/// The verdict badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameVerdict {
    /// Less than [`MIN_COVER_NS`] of frames and no skip yet, or the proof still runs.
    Waiting,
    /// The proof was cut short (Esc, timeout, resize, minimize, occlusion) without a skip.
    Incomplete,
    /// No skip was seen, but the statistics have holes: nothing is known about those spans.
    UnknownGaps(u64),
    /// Frames arrived, but no refresh period is known to count skips against.
    NoPeriod,
    /// No skipped slot over at least [`MIN_COVER_NS`].
    Clean(ScanoutPath),
    /// This many refresh slots were skipped.
    Skipped(u64, ScanoutPath),
}

impl FrameVerdict {
    pub fn tone(self) -> Tone {
        match self {
            FrameVerdict::Clean(ScanoutPath::Direct) => Tone::Good,
            FrameVerdict::Waiting | FrameVerdict::Incomplete | FrameVerdict::UnknownGaps(_) | FrameVerdict::NoPeriod | FrameVerdict::Clean(_) => Tone::Warn,
            FrameVerdict::Skipped(..) => Tone::Bad,
        }
    }

    /// `0 SKIPS · DIRECT SCANOUT`, `3 SKIPS · COMPOSITOR STALL`, … in `lang`.
    pub fn badge(self, lang: &str) -> String {
        let t = |en: &'static str| crate::strings::tr(lang, en);
        let (n, what) = match self {
            FrameVerdict::Waiting => return t("WAITING FOR FRAMES").to_string(),
            FrameVerdict::Incomplete => return t("PROOF INCOMPLETE").to_string(),
            FrameVerdict::UnknownGaps(_) => (0, t("UNKNOWN GAPS")),
            FrameVerdict::NoPeriod => return t("NO REFRESH PERIOD").to_string(),
            FrameVerdict::Clean(p) => (
                0,
                match p {
                    ScanoutPath::Direct => t("DIRECT SCANOUT"),
                    ScanoutPath::Copy => t("COPY PATH"),
                    ScanoutPath::Composited => t("COMPOSITED"),
                },
            ),
            FrameVerdict::Skipped(n, p) => (n, if p == ScanoutPath::Composited { t("COMPOSITOR STALL") } else { t("FRAME STALL") }),
        };
        format!("{n} {} · {what}", skips_word(lang, n))
    }
}

/// `SKIP` / `SKIPS`; Ukrainian `ПРОПУСК` / `ПРОПУСКИ` / `ПРОПУСКІВ` by the number's form.
pub fn skips_word(lang: &str, n: u64) -> &'static str {
    if crate::strings::is_uk(lang) {
        let (d, h) = (n % 10, n % 100);
        if d == 1 && h != 11 {
            "ПРОПУСК"
        } else if (2..=4).contains(&d) && !(12..=14).contains(&h) {
            "ПРОПУСКИ"
        } else {
            "ПРОПУСКІВ"
        }
    } else if n == 1 {
        "SKIP"
    } else {
        "SKIPS"
    }
}

/// Refresh slots skipped by an interval of `dt_ns` at period `period_ns`: `round(dt / T) − 1`
/// when `dt > 1.5·T`, else 0.
pub fn missed_slots(dt_ns: u64, period_ns: f64) -> u64 {
    if period_ns <= 0.0 {
        return 0;
    }
    let r = dt_ns as f64 / period_ns;
    if r > STALL_FACTOR {
        (r.round() as u64).saturating_sub(1)
    } else {
        0
    }
}

/// One stall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stall {
    /// Index of the interval (1 = between the first two frames).
    pub index: u64,
    pub dt_ns: u64,
    pub slots: u64,
}

#[derive(Clone)]
pub struct FrameSkipStats {
    /// The monitor's refresh period (ns).
    pub period_ns: f64,
    pub intervals: u64,
    /// Intervals longer than 1.5·T.
    pub stalls: u64,
    /// Refresh slots skipped, summed over the stalls.
    pub skipped: u64,
    pub longest_ns: u64,
    /// Sum of all intervals.
    pub covered_ns: u64,
    pub events: VecDeque<Stall>,
    last_ns: Option<u64>,
    count: Box<[u32]>,
    longest_in: Box<[u32]>,
    tail: Vec<u64>,
    tail_extra: u64,
    /// Intervals seen before the period was known (ns, the first ones of the run, in order).
    pending: Vec<u32>,
    /// Intervals that could not be held for classification.
    pub unclassified: u64,
    /// Holes in the stream (frames lost to the probe): unknown, neither skips nor clean.
    pub gaps: u64,
    /// Refreshes proven lost by samples that spanned several presents (which frame lost them is
    /// unknown, so no interval and no stall carries them).
    pub aggregate_skipped: u64,
    /// Such multi-present samples, and the frames they covered.
    pub aggregate_samples: u64,
    pub aggregate_frames: u64,
    /// Time covered by the multi-present samples (ns).
    pub aggregate_ns: u64,
    /// A hole was reported and no frame came since.
    in_gap: bool,
}

impl std::fmt::Debug for FrameSkipStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameSkipStats")
            .field("period_ns", &self.period_ns)
            .field("intervals", &self.intervals)
            .field("skipped", &self.skipped)
            .field("aggregate_skipped", &self.aggregate_skipped)
            .field("gaps", &self.gaps)
            .field("longest_ns", &self.longest_ns)
            .finish()
    }
}

impl FrameSkipStats {
    pub fn new(refresh_hz: f64) -> Self {
        let period_ns = if refresh_hz.is_finite() && refresh_hz > 0.0 { 1e9 / refresh_hz } else { 0.0 };
        Self::with_period_ns(period_ns)
    }

    pub fn with_period_ns(period_ns: f64) -> Self {
        Self {
            period_ns: if period_ns.is_finite() && period_ns > 0.0 { period_ns } else { 0.0 },
            intervals: 0,
            stalls: 0,
            skipped: 0,
            longest_ns: 0,
            covered_ns: 0,
            events: VecDeque::with_capacity(KEEP_STALLS),
            last_ns: None,
            count: vec![0; BUCKETS].into_boxed_slice(),
            longest_in: vec![0; BUCKETS].into_boxed_slice(),
            tail: Vec::new(),
            tail_extra: 0,
            pending: Vec::new(),
            unclassified: 0,
            gaps: 0,
            aggregate_skipped: 0,
            aggregate_samples: 0,
            aggregate_frames: 0,
            aggregate_ns: 0,
            in_gap: false,
        }
    }

    /// The refresh period, once known (a measured one when the display reports none). The
    /// intervals held until now are classified against it; a known period is never replaced.
    pub fn set_period_ns(&mut self, period_ns: f64) {
        if self.period_ns > 0.0 || !period_ns.is_finite() || period_ns <= 0.0 {
            return;
        }
        self.period_ns = period_ns;
        for (i, dt) in std::mem::take(&mut self.pending).into_iter().enumerate() {
            self.classify(i as u64 + 1, u64::from(dt));
        }
    }

    fn classify(&mut self, index: u64, dt_ns: u64) {
        let slots = missed_slots(dt_ns, self.period_ns);
        if slots > 0 {
            self.stalls += 1;
            self.skipped += slots;
            if self.events.len() == KEEP_STALLS {
                self.events.pop_front();
            }
            self.events.push_back(Stall { index, dt_ns, slots });
        }
    }

    pub fn refresh_hz(&self) -> Option<f64> {
        (self.period_ns > 0.0).then(|| 1e9 / self.period_ns)
    }

    /// A frame reached the screen at `t_ns`.
    pub fn on_frame(&mut self, t_ns: u64) {
        self.in_gap = false;
        if let Some(prev) = self.last_ns {
            if t_ns > prev {
                self.on_interval(t_ns - prev);
            }
        }
        self.last_ns = Some(self.last_ns.map_or(t_ns, |p| p.max(t_ns)));
    }

    /// The next frame reached the screen `d` VBlanks after the previous one (a hardware counter
    /// delta such as DXGI `PresentRefreshCount`): `d · T`, with `T` the measured period when
    /// there is one (`measured_ns`), else the detector's.
    pub fn on_refresh_delta(&mut self, d: u64, measured_ns: Option<f64>) {
        let t = measured_ns.filter(|p| p.is_finite() && *p > 0.0).unwrap_or(self.period_ns);
        if d > 0 && t > 0.0 {
            self.on_interval((d as f64 * t).round() as u64);
        }
    }

    /// One statistics sample covered `presents` new frames over `refreshes` VBlanks. One
    /// present: an ordinary interval. Several with no repeat: that many one-refresh intervals.
    /// Several with repeats: the loss is proven (`refreshes − presents` slots) but not which
    /// frame it hit, so it is booked in aggregate and no frame gets a stall.
    pub fn on_present_span(&mut self, presents: u64, refreshes: u64, measured_ns: Option<f64>) {
        if presents == 0 {
            return;
        }
        if presents == 1 {
            self.on_refresh_delta(refreshes, measured_ns);
            return;
        }
        if refreshes <= presents {
            for _ in 0..presents.min(4096) {
                self.on_refresh_delta(1, measured_ns);
            }
            return;
        }
        let t = measured_ns.filter(|p| p.is_finite() && *p > 0.0).unwrap_or(self.period_ns);
        self.in_gap = false;
        self.aggregate_samples += 1;
        self.aggregate_frames += presents;
        self.aggregate_skipped += refreshes - presents;
        self.aggregate_ns = self.aggregate_ns.saturating_add((refreshes as f64 * t).round() as u64);
    }

    /// Frames were lost to the probe, not to the screen: nothing is measured across the hole,
    /// and the hole is an unknown gap (only one per hole, however often it is reported).
    pub fn discontinuity(&mut self) {
        let had = self.last_ns.take().is_some() || self.intervals + self.aggregate_samples > 0;
        if had && !self.in_gap {
            self.gaps += 1;
            self.in_gap = true;
        }
    }

    /// Skips that are proven: per interval plus the aggregate of multi-present samples.
    pub fn confirmed_skips(&self) -> u64 {
        self.skipped + self.aggregate_skipped
    }

    /// Time the detector has evidence for (ns).
    pub fn evidence_ns(&self) -> u64 {
        self.covered_ns.saturating_add(self.aggregate_ns)
    }

    pub fn on_interval(&mut self, dt_ns: u64) {
        if dt_ns == 0 {
            return;
        }
        self.in_gap = false;
        self.intervals += 1;
        self.covered_ns = self.covered_ns.saturating_add(dt_ns);
        self.longest_ns = self.longest_ns.max(dt_ns);
        let b = (dt_ns / BUCKET_NS) as usize;
        if b < BUCKETS {
            self.count[b] = self.count[b].saturating_add(1);
            self.longest_in[b] = self.longest_in[b].max(dt_ns as u32);
        } else if self.tail.len() < TAIL_CAP {
            let at = self.tail.partition_point(|&v| v <= dt_ns);
            self.tail.insert(at, dt_ns);
        } else {
            self.tail_extra += 1;
        }
        if self.period_ns > 0.0 {
            self.classify(self.intervals, dt_ns);
        } else if self.pending.len() < PENDING_CAP && self.unclassified == 0 {
            // A stall past 4.29 s is still a stall: kept at the u32 ceiling.
            self.pending.push(u32::try_from(dt_ns).unwrap_or(u32::MAX));
        } else {
            self.unclassified += 1;
        }
    }

    /// The interval `q` of the frames stayed at or under (`q = 0.99`: the 1 % worst), always an
    /// interval that occurred: the longest member of the bucket the rank falls in.
    pub fn percentile_ns(&self, q: f64) -> Option<u64> {
        if self.intervals == 0 {
            return None;
        }
        let rank = ((q.clamp(0.0, 1.0) * self.intervals as f64).ceil() as u64).clamp(1, self.intervals);
        let mut seen = 0u64;
        for (b, &c) in self.count.iter().enumerate() {
            seen += u64::from(c);
            if seen >= rank {
                return Some(u64::from(self.longest_in[b]));
            }
        }
        let i = (rank - seen - 1) as usize;
        Some(self.tail.get(i).copied().unwrap_or(self.longest_ns))
    }

    /// The 1 % worst frame interval (p99).
    pub fn worst_1pct_ns(&self) -> Option<u64> {
        self.percentile_ns(0.99)
    }

    /// The badge for frames on `path` under the proof's state. Confirmed skips always show;
    /// green needs a completed proof without unknown gaps.
    pub fn verdict(&self, path: ScanoutPath, ctx: ProofContext) -> FrameVerdict {
        let skipped = self.confirmed_skips().max(ctx.backend_skips);
        if skipped > 0 {
            return FrameVerdict::Skipped(skipped, path);
        }
        if self.period_ns <= 0.0 || self.unclassified > 0 {
            return if self.intervals + self.aggregate_samples > 0 { FrameVerdict::NoPeriod } else { FrameVerdict::Waiting };
        }
        if ctx.running {
            return FrameVerdict::Waiting;
        }
        if !ctx.complete || self.evidence_ns() < MIN_COVER_NS {
            return FrameVerdict::Incomplete;
        }
        let gaps = self.gaps + ctx.gaps;
        if gaps > 0 {
            return FrameVerdict::UnknownGaps(gaps);
        }
        FrameVerdict::Clean(path)
    }

    pub fn to_json(&self, path: ScanoutPath, ctx: ProofContext) -> serde_json::Value {
        let ms = |ns: u64| (ns as f64 / 1e4).round() / 100.0;
        let v = self.verdict(path, ctx);
        serde_json::json!({
            "refresh_hz": self.refresh_hz().map(|h| (h * 1000.0).round() / 1000.0),
            "intervals": self.intervals,
            "stalls": self.stalls,
            "skipped": self.skipped,
            "aggregate_skipped": self.aggregate_skipped,
            "aggregate_samples": self.aggregate_samples,
            "confirmed_skips": self.confirmed_skips().max(ctx.backend_skips),
            "unknown_gaps": self.gaps + ctx.gaps,
            "complete": ctx.complete,
            "longest_ms": (self.intervals > 0).then(|| ms(self.longest_ns)),
            "worst_1pct_ms": self.worst_1pct_ns().map(ms),
            "verdict": v.badge("en"),
            "proven_clean": matches!(v, FrameVerdict::Clean(_)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HZ: f64 = 144.0;
    const DONE: ProofContext = ProofContext { running: false, complete: true, backend_skips: 0, gaps: 0 };

    #[test]
    fn the_144_hz_baseline_counts_exact_slots() {
        let t = 1e9 / HZ;
        assert!((t - 6_944_444.4).abs() < 1.0);
        assert_eq!(missed_slots(6_900_000, t), 0);
        assert_eq!(missed_slots(6_944_444, t), 0);
        // 1.5·T = 10.417 ms is the line.
        assert_eq!(missed_slots(10_416_000, t), 0);
        assert_eq!(missed_slots(10_418_000, t), 1);
        assert_eq!(missed_slots(13_900_000, t), 1);
        assert_eq!(missed_slots(20_800_000, t), 2);
        assert_eq!(missed_slots(34_722_222, t), 4);
        assert_eq!(missed_slots(1_000, 0.0), 0);
    }

    #[test]
    fn a_stream_with_stalls_counts_slots_longest_and_the_1_pct_worst() {
        let mut s = FrameSkipStats::new(HZ);
        let mut t = 2_000_000_000u64;
        s.on_frame(t);
        // 297 clean frames, one 13.9 ms and one 20.8 ms stall, then 1 more clean frame.
        for i in 0..300u64 {
            let dt = match i {
                100 => 13_900_000,
                200 => 20_800_000,
                _ => 6_944_000 + (i % 3) * 500,
            };
            t += dt;
            s.on_frame(t);
        }
        assert_eq!(s.intervals, 300);
        assert_eq!(s.stalls, 2);
        assert_eq!(s.skipped, 3);
        assert_eq!(s.longest_ns, 20_800_000);
        // 1 % of 300 is 3 frames: the third-longest interval is the longest clean one.
        assert_eq!(s.worst_1pct_ns(), Some(6_945_000));
        assert_eq!(s.percentile_ns(1.0), Some(20_800_000));
        assert_eq!(s.events.len(), 2);
        assert_eq!(s.events[0], Stall { index: 101, dt_ns: 13_900_000, slots: 1 });
        assert_eq!(s.events[1].slots, 2);
        assert_eq!(s.verdict(ScanoutPath::Direct, DONE), FrameVerdict::Skipped(3, ScanoutPath::Direct));
        assert_eq!(s.verdict(ScanoutPath::Composited, DONE).badge("en"), "3 SKIPS · COMPOSITOR STALL");
        assert_eq!(s.verdict(ScanoutPath::Direct, DONE).badge("en"), "3 SKIPS · FRAME STALL");
        assert_eq!(s.verdict(ScanoutPath::Direct, DONE).tone(), Tone::Bad);
    }

    #[test]
    fn a_clean_second_on_direct_flip_is_green() {
        let mut s = FrameSkipStats::new(HZ);
        let mut t = 0u64;
        for _ in 0..=143 {
            t += 6_944_444;
            s.on_frame(t);
        }
        assert_eq!(s.verdict(ScanoutPath::Direct, DONE), FrameVerdict::Incomplete, "143 intervals < 1 s");
        t += 6_944_444;
        s.on_frame(t);
        t += 6_944_444;
        s.on_frame(t);
        let v = s.verdict(ScanoutPath::Direct, DONE);
        assert_eq!(v, FrameVerdict::Clean(ScanoutPath::Direct));
        assert_eq!(v.badge("en"), "0 SKIPS · DIRECT SCANOUT");
        assert_eq!(v.tone(), Tone::Good);
        assert_eq!(s.verdict(ScanoutPath::Copy, DONE).tone(), Tone::Warn);
        assert_eq!(s.verdict(ScanoutPath::Composited, DONE).badge("en"), "0 SKIPS · COMPOSITED");
        assert_eq!(s.worst_1pct_ns(), Some(6_944_444));
        assert_eq!(s.longest_ns, 6_944_444);
    }

    #[test]
    fn refresh_count_deltas_skip_exact_slots() {
        let mut s = FrameSkipStats::new(60.0);
        for d in [1, 1, 2, 1, 4, 1] {
            s.on_refresh_delta(d, None);
        }
        assert_eq!(s.intervals, 6);
        assert_eq!(s.stalls, 2);
        assert_eq!(s.skipped, 1 + 3);
        assert_eq!(s.longest_ns, 66_666_667);
    }

    #[test]
    fn long_stalls_are_kept_exactly() {
        let mut s = FrameSkipStats::new(HZ);
        for _ in 0..98 {
            s.on_interval(6_944_444);
        }
        s.on_interval(250_000_000);
        s.on_interval(120_000_000);
        assert_eq!(s.percentile_ns(0.99), Some(120_000_000));
        assert_eq!(s.percentile_ns(1.0), Some(250_000_000));
        assert_eq!(s.longest_ns, 250_000_000);
        assert_eq!(s.skipped, 35 + 16);
        let j = s.to_json(ScanoutPath::Direct, DONE);
        assert_eq!(j["longest_ms"], 250.0);
        assert_eq!(j["skipped"], 51);
    }

    #[test]
    fn without_a_period_nothing_is_clean_until_one_is_measured() {
        let mut s = FrameSkipStats::with_period_ns(0.0);
        for dt in [16_666_667u64, 16_666_667, 33_333_333, 16_666_667, 50_000_000] {
            s.on_interval(dt);
        }
        for _ in 0..60 {
            s.on_interval(16_666_667);
        }
        assert_eq!(s.skipped, 0);
        assert_eq!(s.verdict(ScanoutPath::Direct, DONE), FrameVerdict::NoPeriod);
        assert_eq!(s.verdict(ScanoutPath::Direct, DONE).badge("en"), "NO REFRESH PERIOD");
        // The measured period arrives: the held intervals are classified exactly.
        s.set_period_ns(16_666_667.0);
        assert_eq!(s.stalls, 2);
        assert_eq!(s.skipped, 1 + 2);
        assert_eq!(s.events[0], Stall { index: 3, dt_ns: 33_333_333, slots: 1 });
        // A known period is never replaced.
        s.set_period_ns(6_944_444.0);
        assert!((s.period_ns - 16_666_667.0).abs() < 1e-6);
        s.on_interval(33_333_334);
        assert_eq!(s.skipped, 4);
        assert_eq!(s.verdict(ScanoutPath::Copy, DONE), FrameVerdict::Skipped(4, ScanoutPath::Copy));
        assert_eq!(FrameSkipStats::with_period_ns(0.0).verdict(ScanoutPath::Direct, DONE), FrameVerdict::Waiting);
    }

    /// 10 s of clean 144 Hz frames.
    fn clean_run() -> FrameSkipStats {
        let mut s = FrameSkipStats::new(HZ);
        let mut t = 0u64;
        for _ in 0..1441 {
            t += 6_944_444;
            s.on_frame(t);
        }
        s
    }

    #[test]
    fn green_needs_the_whole_proof_not_one_clean_second() {
        let s = clean_run();
        assert_eq!(s.verdict(ScanoutPath::Direct, DONE), FrameVerdict::Clean(ScanoutPath::Direct));
        // Still running: no verdict yet, however clean.
        let running = ProofContext { running: true, ..ProofContext::default() };
        assert_eq!(s.verdict(ScanoutPath::Direct, running), FrameVerdict::Waiting);
        // Esc, timeout, resize, minimize or occlusion: incomplete, never green.
        let cut = ProofContext::default();
        assert_eq!(s.verdict(ScanoutPath::Direct, cut), FrameVerdict::Incomplete);
        assert_eq!(s.verdict(ScanoutPath::Direct, cut).tone(), Tone::Warn);
        assert_eq!(s.verdict(ScanoutPath::Direct, cut).badge("en"), "PROOF INCOMPLETE");
        assert_eq!(s.to_json(ScanoutPath::Direct, cut)["proven_clean"], false);
        assert_eq!(s.to_json(ScanoutPath::Direct, DONE)["proven_clean"], true);
        // The backend's own discards count even when no interval showed them.
        let discards = ProofContext { backend_skips: 2, ..DONE };
        assert_eq!(s.verdict(ScanoutPath::Direct, discards), FrameVerdict::Skipped(2, ScanoutPath::Direct));
        // Confirmed skips show on a cut-short proof too: they happened.
        let mut k = clean_run();
        k.on_interval(13_888_888);
        assert_eq!(k.verdict(ScanoutPath::Direct, cut), FrameVerdict::Skipped(1, ScanoutPath::Direct));
    }

    #[test]
    fn a_hole_is_an_unknown_gap_never_a_skip_or_clean() {
        let mut s = clean_run();
        s.discontinuity();
        s.discontinuity();
        let mut t = 20_000_000_000u64;
        for _ in 0..10 {
            t += 6_944_444;
            s.on_frame(t);
        }
        assert_eq!((s.gaps, s.confirmed_skips()), (1, 0), "one hole, however often it is reported");
        assert_eq!(s.verdict(ScanoutPath::Direct, DONE), FrameVerdict::UnknownGaps(1));
        assert_eq!(s.verdict(ScanoutPath::Direct, DONE).tone(), Tone::Warn);
        assert_eq!(s.verdict(ScanoutPath::Direct, DONE).badge("en"), "0 SKIPS · UNKNOWN GAPS");
        let j = s.to_json(ScanoutPath::Direct, DONE);
        assert_eq!((j["unknown_gaps"].as_u64(), j["confirmed_skips"].as_u64()), (Some(1), Some(0)));
        // A gap the backend saw counts as well.
        let c = clean_run();
        assert_eq!(c.verdict(ScanoutPath::Direct, ProofContext { gaps: 1, ..DONE }), FrameVerdict::UnknownGaps(1));
        // A hole before any frame is no gap.
        let mut e = FrameSkipStats::new(HZ);
        e.discontinuity();
        assert_eq!(e.gaps, 0);
    }

    #[test]
    fn a_multi_present_sample_books_its_loss_in_aggregate() {
        let mut s = FrameSkipStats::new(HZ);
        let t = 1e9 / HZ;
        // Four frames over six refreshes: two refreshes lost, on an unknown frame.
        s.on_present_span(4, 6, None);
        assert_eq!((s.aggregate_skipped, s.aggregate_samples, s.aggregate_frames), (2, 1, 4));
        assert_eq!((s.skipped, s.stalls, s.intervals, s.longest_ns), (0, 0, 0, 0), "no frame gets a 3-refresh stall");
        assert_eq!(s.confirmed_skips(), 2);
        // Four frames over four refreshes: four exact one-refresh intervals.
        s.on_present_span(4, 4, None);
        assert_eq!(s.intervals, 4);
        assert_eq!(s.longest_ns, t.round() as u64);
        // One frame: an ordinary interval, its stall exact.
        s.on_present_span(1, 3, None);
        assert_eq!((s.skipped, s.stalls), (2, 1));
        assert_eq!(s.verdict(ScanoutPath::Direct, DONE), FrameVerdict::Skipped(4, ScanoutPath::Direct));
        assert_eq!(s.to_json(ScanoutPath::Direct, DONE)["aggregate_skipped"], 2);
    }

    #[test]
    fn refresh_counts_convert_with_the_measured_period() {
        // Nominal 60 Hz, measured 59.94 Hz: a 2-refresh frame is 33.367 ms, not 33.333 ms.
        let measured = 1e9 * 1001.0 / 60_000.0;
        let mut s = FrameSkipStats::new(60.0);
        s.on_refresh_delta(2, Some(measured));
        assert_eq!(s.longest_ns, (2.0 * measured).round() as u64);
        assert_eq!(s.skipped, 1);
        s.on_refresh_delta(1, None);
        assert_eq!(s.percentile_ns(0.0), Some(16_666_667));
    }

    #[test]
    fn badges_read_in_both_languages_with_plurals() {
        assert_eq!(FrameVerdict::Skipped(1, ScanoutPath::Composited).badge("en"), "1 SKIP · COMPOSITOR STALL");
        assert_eq!(skips_word("uk", 0), "ПРОПУСКІВ");
        assert_eq!(skips_word("uk", 1), "ПРОПУСК");
        assert_eq!(skips_word("uk", 3), "ПРОПУСКИ");
        assert_eq!(skips_word("uk", 11), "ПРОПУСКІВ");
        assert_eq!(skips_word("uk", 21), "ПРОПУСК");
        assert_eq!(skips_word("uk", 112), "ПРОПУСКІВ");
        let b = FrameVerdict::Clean(ScanoutPath::Direct).badge("uk");
        assert!(b.starts_with("0 ПРОПУСКІВ · "), "{b}");
        assert!(!b.contains("DIRECT"), "{b}");
        assert_ne!(FrameVerdict::Waiting.badge("uk"), FrameVerdict::Waiting.badge("en"));
        assert_ne!(FrameVerdict::Incomplete.badge("uk"), FrameVerdict::Incomplete.badge("en"));
        assert!(!FrameVerdict::UnknownGaps(1).badge("uk").contains("UNKNOWN"));
        assert!(FrameSkipStats::new(0.0).refresh_hz().is_none());
    }
}
