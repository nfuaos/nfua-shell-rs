//! The polling telemetry engine shared by every platform.
//!
//! Two ways in, by what the platform's clock can tell:
//!
//! * [`ProbeStats::on_packet`]: one report with its **own** timestamp (kernel evdev µs). Every
//!   report interval is measured; call [`ProbeStats::on_wakeup`] once per read with the count.
//! * [`ProbeStats::on_wakeup_batch`]: one wakeup whose `k` reports share **one** receipt stamp
//!   (Raw Input `WM_INPUT` on QPC, XInput2 receipt). Only the gap since the previous wakeup is a
//!   real interval: it is recorded once, never as `k − 1` fake `0 µs` intervals, and the `k`
//!   reports fill `k` slots of the miss counter, so batching is never read as loss.
//!
//! It keeps:
//!
//! * the report rate over the last 250 ms and its peak, and the USB tier that peak rounds to;
//! * report (or wakeup) intervals in a 1 µs histogram (pauses of 100 ms or more are not intervals);
//! * missing reports during sustained motion (see [`MissCounter`]);
//! * the delivery latency histogram, when the platform has a second clock to compare with;
//! * events per wakeup, in the eight bins of a proof card.

use std::collections::VecDeque;

use crate::hist::FixedHist;

/// The USB report rates a mouse can be configured to.
pub const POLL_TIERS: [u32; 9] = [125, 250, 500, 1000, 2000, 4000, 8000, 10000, 16000];
/// Window of the live rate.
pub const RATE_WINDOW_NS: u64 = 250_000_000;
/// No packet for this long: the live rate reads 0.
pub const IDLE_NS: u64 = 400_000_000;
/// An interval this long is a pause, not a report interval.
pub const PAUSE_NS: u64 = 100_000_000;
/// The peak rate needs this many packets over at least [`PEAK_MIN_SPAN_NS`].
pub const PEAK_MIN_PACKETS: usize = 16;
pub const PEAK_MIN_SPAN_NS: u64 = 50_000_000;
/// Motion window of the missing-report counter.
pub const MOTION_WINDOW_NS: u64 = 50_000_000;
/// Counts per report that make the motion "sustained".
pub const MOTION_MIN_COUNTS: f64 = 2.0;
/// A late report needs this many counts to be a drop mid-swipe; fewer is the hand stopping.
pub const MOVING_COUNTS: u32 = 2;

/// Nearest tier of a measured rate on a log scale; `None` below 90 Hz.
pub fn detect_tier(hz: f64) -> Option<u32> {
    if !hz.is_finite() || hz < 90.0 {
        return None;
    }
    POLL_TIERS.iter().copied().min_by(|a, b| {
        let da = (hz / f64::from(*a)).ln().abs();
        let db = (hz / f64::from(*b)).ln().abs();
        da.total_cmp(&db)
    })
}

/// Labels of the eight events-per-wakeup bins.
pub const WAKEUP_LABELS: [&str; 8] = ["1", "2", "3", "4", "5-8", "9-16", "17-31", "32+"];

/// Events per wakeup in the bins `[1, 2, 3, 4, 5-8, 9-16, 17-31, 32+]`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WakeupBins(pub [u64; 8]);

impl WakeupBins {
    /// Bin of a wakeup that delivered `n ≥ 1` events.
    pub fn bin(n: u64) -> usize {
        match n {
            0 | 1 => 0,
            2 => 1,
            3 => 2,
            4 => 3,
            5..=8 => 4,
            9..=16 => 5,
            17..=31 => 6,
            _ => 7,
        }
    }

    pub fn record(&mut self, n: u64) {
        if n > 0 {
            self.0[Self::bin(n)] += 1;
        }
    }

    /// From a histogram indexed by the event count (`counts[n]` = wakeups with `n` events; the
    /// last index holds that many or more).
    pub fn from_counts(counts: &[u64]) -> Self {
        let mut b = Self::default();
        for (n, &c) in counts.iter().enumerate().skip(1) {
            b.0[Self::bin(n as u64)] += c;
        }
        b
    }

    pub fn total(&self) -> u64 {
        self.0.iter().sum()
    }
}

/// Rate and tier of one report stream.
#[derive(Debug, Clone, Default)]
pub struct RateTracker {
    window: VecDeque<u64>,
    last: Option<u64>,
    peak_hz: f64,
}

impl RateTracker {
    pub fn on_packet(&mut self, t_ns: u64) {
        let t = self.last.map_or(t_ns, |p| t_ns.max(p));
        self.last = Some(t);
        self.window.push_back(t);
        let cutoff = t.saturating_sub(RATE_WINDOW_NS);
        while self.window.front().is_some_and(|&f| f < cutoff) {
            self.window.pop_front();
        }
        if self.window.len() >= PEAK_MIN_PACKETS && t - self.window.front().copied().unwrap_or(t) >= PEAK_MIN_SPAN_NS {
            self.peak_hz = self.peak_hz.max(self.window_rate());
        }
    }

    /// Reports after the window's first stamp over the span they cover: a batch delivered under
    /// one stamp at the front of the window is the start of the span, not part of the rate.
    fn window_rate(&self) -> f64 {
        let (Some(&front), Some(&back)) = (self.window.front(), self.window.back()) else { return 0.0 };
        let span = back.saturating_sub(front);
        if span == 0 {
            return 0.0;
        }
        let at_front = self.window.iter().take_while(|&&t| t == front).count();
        (self.window.len() - at_front) as f64 * 1e9 / span as f64
    }

    /// The rate over the last 250 ms, fading to 0 over the 300 ms after the last packet.
    pub fn live_hz(&self, now_ns: u64) -> f64 {
        let Some(last) = self.last else { return 0.0 };
        let idle = now_ns.saturating_sub(last);
        if idle >= IDLE_NS {
            return 0.0;
        }
        let fade_start = 100_000_000;
        let base = self.window_rate();
        if idle <= fade_start {
            base
        } else {
            base * (1.0 - (idle - fade_start) as f64 / (IDLE_NS - fade_start) as f64)
        }
    }

    pub fn peak_hz(&self) -> f64 {
        self.peak_hz
    }

    pub fn tier(&self) -> Option<u32> {
        detect_tier(self.peak_hz)
    }

    /// The tier's report interval in ns.
    pub fn target_ns(&self) -> Option<u64> {
        self.tier().map(|t| 1_000_000_000 / u64::from(t))
    }

    pub fn discontinuity(&mut self) {
        self.last = None;
        self.window.clear();
    }
}

/// The polling rate a run sustained: `10⁶ / p50` of its report intervals (µs), the rate the mouse
/// kept up whatever the hand did at the end. It never reads above the measured peak, and when the
/// median says less than ¾ of the detected tier (a slow drag that left slots empty) the peak is
/// the better measure; with no intervals at all it is the peak.
pub fn sustained_polling_hz(p50_us: Option<u64>, peak_hz: f64, tier: Option<u32>) -> f64 {
    let peak = if peak_hz.is_finite() { peak_hz.max(0.0) } else { 0.0 };
    let Some(p50) = p50_us.filter(|&v| v > 0) else { return peak };
    let hz = 1e6 / p50 as f64;
    if tier.is_some_and(|t| hz < f64::from(t) * 0.75) {
        return peak;
    }
    if peak > 0.0 {
        hz.min(peak)
    } else {
        hz
    }
}

/// Share of expected reports that never came: `missing / (packets + missing)`. The one formula
/// of the card, both windows and nfuaos.org.
pub fn missing_share(missing: u64, packets: u64) -> f64 {
    let total = packets.saturating_add(missing);
    if total == 0 {
        0.0
    } else {
        missing as f64 / total as f64
    }
}

/// Lost reports during sustained motion, counted per wakeup.
///
/// A wakeup at `t` that delivers `k ≥ 1` reports after a gap `iv` since the previous wakeup had
/// room for `iv / T` report slots. Every delivered report fills one, so only slots left over are
/// missing: a batch of four reports four slots after the last one is complete, a single report
/// four slots after the last one has three missing in front of it.
///
/// The arithmetic keeps a signed *lag* (time not yet covered by delivered reports):
///
/// * `lag += iv − k·T`; whole slots are missing once `lag ≥ ¾·T` (`⌊(lag + T/4) / T⌋`), so the
///   alternating `1.6·T / 0.4·T` of a jittery but complete stream never reads as a loss;
/// * slots found missing by one wakeup are refunded when the very next wakeup brings their
///   reports after all (a delivery split across two wakeups is late, not lost);
/// * what is left of the lag halves every wakeup, so a tier interval a few ppm off the device's
///   clock never adds up to a false loss.
///
/// Motion gates it all: a slot only counts while the hand moves fast enough that every slot
/// carries a report (`≥ 2` counts per report over 50 ms), and a late wakeup carrying `< 2`
/// counts is the hand slowing down to stop or click, never a loss.
#[derive(Debug, Clone, Default)]
pub struct MissCounter {
    window: VecDeque<(u64, u32)>,
    window_counts: u64,
    last: Option<u64>,
    /// Uncovered time (ns, signed) carried to the next wakeup.
    lag: i64,
    /// Slots the previous wakeup found missing that the next one may still deliver.
    refundable: u64,
    /// Reports that arrived while the motion was sustained.
    pub sustained_reports: u64,
    pub missing: u64,
    /// Time covered by sustained motion (ns).
    pub sustained_ns: u64,
}

impl MissCounter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn motion_per_report(&self) -> f64 {
        if self.window.is_empty() {
            0.0
        } else {
            self.window_counts as f64 / self.window.len() as f64
        }
    }

    pub fn sustained(&self) -> bool {
        self.window.len() >= 2 && self.motion_per_report() >= MOTION_MIN_COUNTS
    }

    /// One report with its own timestamp (kernel evdev µs): a wakeup of one.
    pub fn on_report(&mut self, t_ns: u64, dx: i32, dy: i32, target_ns: Option<u64>) -> u64 {
        self.on_batch(t_ns, &[(dx, dy)], target_ns)
    }

    /// One wakeup at `t_ns` that delivered the reports `moves` (`(dx, dy)` each, oldest first);
    /// `target_ns` is the tier interval. Returns the reports found missing in front of the batch.
    pub fn on_batch(&mut self, t_ns: u64, moves: &[(i32, i32)], target_ns: Option<u64>) -> u64 {
        if moves.is_empty() {
            return 0;
        }
        let t = self.last.map_or(t_ns, |p| t_ns.max(p));
        let k = moves.len() as u64;
        let moved: u64 = moves.iter().map(|&(dx, dy)| u64::from(dx.unsigned_abs()) + u64::from(dy.unsigned_abs())).sum();
        let mut found = 0;
        let mut stopping = false;
        let mut counted = false;
        if let (Some(prev), Some(target)) = (self.last, target_ns.filter(|&v| v > 0)) {
            let iv = t - prev;
            if iv < PAUSE_NS && self.sustained() {
                let tg = target as i64;
                let lag = self.lag + iv as i64 - (k as i64).saturating_mul(tg);
                if lag * 4 >= tg * 3 && moved < u64::from(MOVING_COUNTS) {
                    // Late and (almost) still: the hand is stopping, nothing was lost.
                    stopping = true;
                } else {
                    counted = true;
                    let mut lag = lag;
                    // The previous wakeup's missing reports came after all.
                    if lag < 0 && self.refundable > 0 {
                        let back = (((-lag) + tg / 4) / tg).min(self.refundable as i64);
                        self.missing -= back as u64;
                        lag += back * tg;
                    }
                    self.refundable = 0;
                    if lag * 4 >= tg * 3 {
                        found = ((lag + tg / 4) / tg) as u64;
                        lag -= found as i64 * tg;
                        self.missing += found;
                        self.refundable = found;
                    }
                    // Never more than one slot of credit or debt carried; half of it fades.
                    self.lag = lag.clamp(-tg, tg) / 2;
                    self.sustained_reports += k;
                    self.sustained_ns += iv;
                }
            }
        }
        if !counted {
            self.lag = 0;
            self.refundable = 0;
        }
        if stopping || self.last.is_some_and(|p| t - p >= PAUSE_NS) {
            self.window.clear();
            self.window_counts = 0;
        }
        for &(dx, dy) in moves {
            let m = dx.unsigned_abs().saturating_add(dy.unsigned_abs());
            self.window.push_back((t, m));
            self.window_counts += u64::from(m);
        }
        let cutoff = t.saturating_sub(MOTION_WINDOW_NS);
        while let Some(&(ft, m)) = self.window.front() {
            if ft >= cutoff {
                break;
            }
            self.window.pop_front();
            self.window_counts -= u64::from(m);
        }
        self.last = Some(t);
        found
    }

    /// Share of reports lost during sustained motion (`missing / (sustained reports + missing)`);
    /// the published share is [`missing_share`] over every report.
    pub fn drop_rate(&self) -> f64 {
        missing_share(self.missing, self.sustained_reports)
    }

    /// Reports were lost in front of the next one (a reader overflow, not the device): the gap
    /// is neither counted as missing nor as sustained motion; counting restarts after it.
    pub fn discontinuity(&mut self) {
        self.last = None;
        self.window.clear();
        self.window_counts = 0;
        self.lag = 0;
        self.refundable = 0;
    }
}

/// Everything measured about one mouse.
#[derive(Debug, Clone, Default)]
pub struct ProbeStats {
    pub rate: RateTracker,
    /// Report intervals (µs).
    pub intervals: FixedHist,
    pub miss: MissCounter,
    /// Source → application delivery latency (µs), when the platform can measure it.
    pub delivery: FixedHist,
    pub wakeups: WakeupBins,
    /// Reports delivered by all wakeups.
    pub wakeup_events: u64,
    pub packets: u64,
    /// Reports the platform says it lost before the probe could read them.
    pub overflow: u64,
    last: Option<u64>,
    /// The first and the last measured report (ns).
    pub first_ns: Option<u64>,
    pub last_ns: u64,
}

impl ProbeStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// One report at `t_ns` that moved `(dx, dy)`.
    pub fn on_packet(&mut self, t_ns: u64, dx: i32, dy: i32) {
        if let Some(prev) = self.last {
            let iv = t_ns.saturating_sub(prev);
            if iv < PAUSE_NS {
                self.intervals.record(iv / 1000);
            }
        }
        self.last = Some(t_ns.max(self.last.unwrap_or(0)));
        self.rate.on_packet(t_ns);
        self.miss.on_report(t_ns, dx, dy, self.rate.target_ns());
        self.packets += 1;
        self.first_ns.get_or_insert(t_ns);
        self.last_ns = self.last_ns.max(t_ns);
    }

    /// One wakeup at `t_ns` that delivered the reports `moves` under one receipt stamp.
    ///
    /// The gap since the previous wakeup is recorded once (the first report waited that long; the
    /// others came in the same delivery and have no interval of their own), the `k` reports feed
    /// the rate and fill `k` slots of the miss counter, and `k` lands in the wakeup bins.
    pub fn on_wakeup_batch(&mut self, t_ns: u64, moves: &[(i32, i32)]) {
        if moves.is_empty() {
            return;
        }
        let k = moves.len() as u64;
        if let Some(prev) = self.last {
            let iv = t_ns.saturating_sub(prev);
            if iv < PAUSE_NS {
                self.intervals.record(iv / 1000);
            }
        }
        self.last = Some(t_ns.max(self.last.unwrap_or(0)));
        for _ in 0..k {
            self.rate.on_packet(t_ns);
        }
        self.miss.on_batch(t_ns, moves, self.rate.target_ns());
        self.packets += k;
        self.on_wakeup(k);
        self.first_ns.get_or_insert(t_ns);
        self.last_ns = self.last_ns.max(t_ns);
    }

    /// One wakeup of the reading thread that delivered `events` reports.
    pub fn on_wakeup(&mut self, events: u64) {
        if events > 0 {
            self.wakeups.record(events);
            self.wakeup_events += events;
        }
    }

    /// One delivery latency sample (µs).
    pub fn on_delivery(&mut self, us: u64) {
        self.delivery.record(us);
    }

    /// Reports lost in front of the next one: nothing is measured across the hole.
    pub fn discontinuity(&mut self, lost: u64) {
        self.overflow += lost;
        self.last = None;
        self.rate.discontinuity();
        self.miss.discontinuity();
    }

    /// Share of intervals within `T/8` of the tier interval.
    pub fn stability(&self) -> Option<f64> {
        let t = self.rate.target_ns()? / 1000;
        self.intervals.share_within(t, t / 8)
    }

    /// Mean reports per wakeup.
    pub fn events_per_wakeup(&self) -> Option<f64> {
        let w = self.wakeups.total();
        (w > 0).then(|| self.wakeup_events as f64 / w as f64)
    }

    /// The polling rate the whole run sustained (see [`sustained_polling_hz`]).
    pub fn sustained_hz(&self) -> f64 {
        sustained_polling_hz(self.intervals.percentile(0.5), self.rate.peak_hz(), self.rate.tier())
    }

    /// The input numbers of a proof card / validation payload. `polling_hz` is the rate the run
    /// sustained, never the fading live rate: slowing down to press a button changes nothing.
    pub fn numbers(&self, _now_ns: u64) -> crate::summary::InputNumbers {
        let target_us = self.rate.target_ns().map_or(1000, |t| (t / 1000).max(1));
        crate::summary::InputNumbers {
            polling_hz: self.sustained_hz(),
            polling_tier_hz: self.rate.tier(),
            target_us,
            packets: self.packets,
            missing: self.miss.missing,
            miss_rate: missing_share(self.miss.missing, self.packets),
            overflow: self.overflow,
            sustained_s: self.miss.sustained_ns as f64 / 1e9,
            run_s: None,
            stability: self.stability(),
            jitter_sigma_us: self.intervals.stddev(),
            p50_us: self.intervals.percentile(0.5),
            p99_us: self.intervals.percentile(0.99),
            p999_us: self.intervals.percentile(0.999),
            delivery_p50_us: self.delivery.percentile(0.5),
            delivery_p99_us: self.delivery.percentile(0.99),
            delivery_p999_us: self.delivery.percentile(0.999),
            events_per_wakeup: self.events_per_wakeup(),
            histogram: self.intervals.compact(target_us),
            wakeup_bins: self.wakeups.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiers_round_on_a_log_scale() {
        assert_eq!(detect_tier(60.0), None);
        assert_eq!(detect_tier(f64::NAN), None);
        assert_eq!(detect_tier(124.0), Some(125));
        assert_eq!(detect_tier(990.0), Some(1000));
        assert_eq!(detect_tier(1900.0), Some(2000));
        assert_eq!(detect_tier(7800.0), Some(8000));
        assert_eq!(detect_tier(8600.0), Some(8000));
        assert_eq!(detect_tier(9900.0), Some(10000));
        assert_eq!(detect_tier(15_000.0), Some(16000));
    }

    /// A 1 kHz circle: two counts per axis per report, with `lose` reports dropped.
    fn feed(st: &mut ProbeStats, secs: u64, lose: impl Fn(u64) -> bool) {
        for i in 0..secs * 1000 {
            if lose(i) {
                continue;
            }
            st.on_packet(1_000_000_000 + i * 1_000_000, 3, -2);
            st.on_wakeup(1);
        }
    }

    #[test]
    fn a_clean_1khz_stream_reads_exactly() {
        let mut st = ProbeStats::new();
        feed(&mut st, 6, |_| false);
        let n = st.numbers(st.last_ns);
        assert_eq!(n.polling_tier_hz, Some(1000));
        assert!((n.polling_hz - 1000.0).abs() < 1.0, "{}", n.polling_hz);
        assert_eq!(n.packets, 6000);
        assert_eq!(n.missing, 0);
        assert_eq!((n.p50_us, n.p99_us, n.p999_us), (Some(1000), Some(1000), Some(1000)));
        assert_eq!(n.stability, Some(1.0));
        assert!(n.sustained_s > 5.9, "{}", n.sustained_s);
        assert_eq!(n.events_per_wakeup, Some(1.0));
        assert_eq!(n.wakeup_bins[0], 6000);
        assert_eq!(n.histogram[16], 5999);
        assert_eq!(n.delivery_p50_us, None);
        // Idle for a second: the live rate falls to 0 and the peak is shown.
        assert_eq!(st.numbers(st.last_ns + 1_000_000_000).polling_hz, st.rate.peak_hz());
    }

    #[test]
    fn lost_reports_are_counted_and_overflow_breaks_the_intervals() {
        let mut st = ProbeStats::new();
        feed(&mut st, 3, |i| i > 100 && i % 500 == 0);
        let n = st.numbers(st.last_ns);
        assert_eq!(n.missing, 5, "reports 500, 1000, … 2500 were lost");
        assert!(n.miss_rate > 0.0 && n.miss_rate < 0.01);
        assert_eq!(n.p999_us, Some(2000));
        st.discontinuity(12);
        st.on_packet(st.last_ns + 50_000_000, 3, 3);
        assert_eq!(st.intervals.max(), Some(2000), "nothing measured across the hole");
        assert_eq!(st.numbers(st.last_ns).overflow, 12);
        st.on_delivery(18);
        assert_eq!(st.numbers(st.last_ns).delivery_p50_us, Some(18));
        st.reset();
        assert_eq!(st.packets, 0);
    }

    /// 1 kHz reports of `step` counts on each axis from `t0`, `n` of them; returns the next time.
    fn swipe(m: &mut MissCounter, t0: u64, n: u64, step: i32) -> u64 {
        for i in 0..n {
            assert_eq!(m.on_report(t0 + i * 1_000_000, step, step, Some(1_000_000)), 0);
        }
        t0 + n * 1_000_000
    }

    #[test]
    fn a_dropped_report_mid_swipe_is_still_counted_exactly() {
        let mut m = MissCounter::default();
        let mut t = swipe(&mut m, 1_000_000_000, 200, 2);
        // One report lost: the next one comes 2 ms after the last, carrying both slots' motion.
        t += 1_000_000;
        assert_eq!(m.on_report(t, 4, 4, Some(1_000_000)), 1);
        t = swipe(&mut m, t + 1_000_000, 100, 2);
        // Two lost in a row: 3 ms, three slots of motion.
        t += 2_000_000;
        assert_eq!(m.on_report(t, 6, 6, Some(1_000_000)), 2);
        // A late report with the bare minimum of motion (4 counts) still is a drop.
        t = swipe(&mut m, t + 1_000_000, 100, 2);
        t += 1_000_000;
        assert_eq!(m.on_report(t, 2, 2, Some(1_000_000)), 1);
        assert_eq!(m.missing, 4);
        assert!(m.sustained());
    }

    #[test]
    fn slowing_down_to_click_is_not_a_drop() {
        let mut m = MissCounter::default();
        let t = swipe(&mut m, 1_000_000_000, 500, 3);
        let before = (m.sustained_reports, m.sustained_ns);
        // The hand stops: one last 1-count nudge 25 ms later, then a few more slow ones.
        assert_eq!(m.on_report(t + 24_000_000, 0, 1, Some(1_000_000)), 0, "25 ms gap, 1 count: stopping");
        assert!(!m.sustained(), "the swipe is over");
        assert_eq!(m.on_report(t + 40_000_000, 1, 0, Some(1_000_000)), 0);
        assert_eq!(m.on_report(t + 70_000_000, 0, -1, Some(1_000_000)), 0);
        assert_eq!(m.missing, 0, "no false misses while decelerating");
        assert_eq!((m.sustained_reports, m.sustained_ns), before, "the stop adds no sustained time");
        // Also a 0-count report (a button-only frame) after 12 ms.
        let mut m = MissCounter::default();
        let t = swipe(&mut m, 1_000_000_000, 100, 5);
        assert_eq!(m.on_report(t + 11_000_000, 0, 0, Some(1_000_000)), 0);
        assert_eq!(m.missing, 0);
        // Swiping again counts again.
        let t = swipe(&mut m, t + 30_000_000, 100, 3);
        assert_eq!(m.on_report(t + 1_000_000, 6, 6, Some(1_000_000)), 1);
    }

    #[test]
    fn polling_hz_is_the_sustained_rate_not_the_fading_live_rate() {
        let mut st = ProbeStats::new();
        feed(&mut st, 21, |_| false);
        let t = st.last_ns;
        // Slowing down to click `Validate online`: a few reports 4–30 ms apart, then nothing.
        for (i, gap) in [4u64, 6, 9, 15, 30].iter().enumerate() {
            st.on_packet(t + gap * 1_000_000 * (i as u64 + 1), 0, 1);
        }
        for later_ms in [0u64, 150, 300, 399, 2_000] {
            let now = st.last_ns + later_ms * 1_000_000;
            assert!(st.rate.live_hz(now) < 990.0 || later_ms == 0, "the live rate fades");
            let n = st.numbers(now);
            assert_eq!(n.polling_hz.round(), 1000.0, "{later_ms} ms after the last report");
        }
        assert_eq!(st.numbers(st.last_ns).missing, 0, "and the slow-down lost nothing");
        assert_eq!(sustained_polling_hz(Some(1000), 1000.4, Some(1000)), 1000.0);
        assert_eq!(sustained_polling_hz(Some(125), 8001.0, Some(8000)), 8000.0);
        assert_eq!(sustained_polling_hz(Some(62), 16_002.0, Some(16000)), 16_002.0, "never above the peak");
        assert_eq!(sustained_polling_hz(Some(3000), 998.0, Some(1000)), 998.0, "a slow drag falls back to the peak");
        assert_eq!(sustained_polling_hz(None, 512.0, Some(500)), 512.0);
        assert_eq!(sustained_polling_hz(Some(0), f64::NAN, None), 0.0);
    }

    #[test]
    fn slow_motion_is_not_sustained() {
        let mut st = ProbeStats::new();
        for i in 0..3000u64 {
            // One count per report: a slow drag, slots may legitimately be empty.
            st.on_packet(1_000_000_000 + i * 2_000_000, 1, 0);
        }
        assert_eq!(st.miss.missing, 0);
        assert_eq!(st.miss.sustained_ns, 0);
    }

    /// `n` wakeups of a 1 kHz stream delivered in batches of `k` every `k` ms (one receipt stamp
    /// per batch); `drop` removes reports from a batch by its index.
    fn batched(st: &mut ProbeStats, t0: u64, n: u64, k: usize, drop: impl Fn(u64) -> usize) -> u64 {
        let mut t = t0;
        for w in 0..n {
            t = t0 + w * k as u64 * 1_000_000;
            let keep = k - drop(w).min(k - 1);
            st.on_wakeup_batch(t, &vec![(3, -2); keep]);
        }
        t
    }

    #[test]
    fn a_clean_1khz_stream_in_batches_of_four_has_nothing_missing() {
        let mut st = ProbeStats::new();
        batched(&mut st, 1_000_000_000, 6_000, 4, |_| 0);
        let n = st.numbers(st.last_ns);
        assert_eq!(n.packets, 24_000);
        assert_eq!(n.polling_tier_hz, Some(1000), "the rate counts every report of a batch");
        assert_eq!(n.missing, 0, "delivered in batches is not lost");
        assert_eq!(n.miss_rate, 0.0);
        assert_eq!(n.events_per_wakeup, Some(4.0));
        assert_eq!(n.wakeup_bins, [0, 0, 0, 6_000, 0, 0, 0, 0]);
        // The histogram holds the real 4000 µs delivery gap once per wakeup, no fake 0 µs.
        assert_eq!(st.intervals.count(), 5_999);
        assert_eq!(st.intervals.min(), Some(4000));
        assert_eq!((n.p50_us, n.p99_us, n.p999_us), (Some(4000), Some(4000), Some(4000)));
        assert_eq!(n.jitter_sigma_us, Some(0.0));
        assert_eq!(n.stability, Some(0.0), "no interval sits at T: stability says so");
        assert_eq!(n.histogram.iter().map(|&v| u64::from(v)).sum::<u64>(), 5_999);
        assert_eq!(n.histogram[63], 5_999, "4·T lands in the last bin");
        // The sustained rate is the peak, not 10⁶ / 4000 µs.
        assert!((n.polling_hz - 1000.0).abs() < 2.0, "{}", n.polling_hz);
        assert!(n.sustained_s > 23.9, "{}", n.sustained_s);
        // And it cannot be validated: a quarter of the reports have an interval of their own.
        let mut sum = crate::summary::ProbeSummary::new(crate::summary::Platform::Windows, crate::summary::ClockSource::Win32RawInputQpcUs);
        sum.input = n;
        assert_eq!(crate::validate::can_validate(&sum).unwrap_err().batched, Some(4.0));
    }

    #[test]
    fn a_lone_report_four_slots_late_still_has_three_missing() {
        let mut st = ProbeStats::new();
        // 2 s of clean single-report wakeups…
        let mut t = 1_000_000_000;
        for _ in 0..2_000 {
            t += 1_000_000;
            st.on_wakeup_batch(t, &[(3, -2)]);
        }
        // …then one report 4 ms later carrying the motion of four slots.
        t += 4_000_000;
        st.on_wakeup_batch(t, &[(12, -8)]);
        assert_eq!(st.miss.missing, 3);
        // In batches of four, a batch of one after 4 ms is three short too.
        let mut b = ProbeStats::new();
        let end = batched(&mut b, 1_000_000_000, 500, 4, |w| if w == 400 { 3 } else { 0 });
        assert_eq!(b.miss.missing, 3, "a genuinely lossy 4 ms batch");
        assert_eq!(b.packets, 500 * 4 - 3);
        let n = b.numbers(end);
        assert!((n.miss_rate - 3.0 / (1_997.0 + 3.0)).abs() < 1e-12, "missing / (packets + missing)");
    }

    #[test]
    fn late_and_split_deliveries_and_jitter_are_not_losses() {
        let target = Some(1_000_000u64);
        let mut m = MissCounter::new();
        let mut t = 1_000_000_000u64;
        for _ in 0..200 {
            t += 4_000_000;
            m.on_batch(t, &[(3, 3); 4], target);
        }
        // One delivery split across two wakeups: two reports at +4 ms, six at +8 ms.
        t += 4_000_000;
        assert_eq!(m.on_batch(t, &[(3, 3); 2], target), 2, "looks short for now…");
        t += 4_000_000;
        m.on_batch(t, &[(3, 3); 6], target);
        assert_eq!(m.missing, 0, "…and the next wakeup brought them");
        // Receipt jitter: 4.6 ms then 3.4 ms, four reports each.
        for _ in 0..100 {
            t += 4_600_000;
            m.on_batch(t, &[(3, 3); 4], target);
            t += 3_400_000;
            m.on_batch(t, &[(3, 3); 4], target);
        }
        assert_eq!(m.missing, 0);
        // Kernel stamps alternating 1.6·T / 0.4·T: every report arrived.
        let mut k = MissCounter::new();
        let mut t = 1_000_000_000u64;
        for _ in 0..200 {
            t += 1_000_000;
            k.on_report(t, 3, 3, target);
        }
        for _ in 0..500 {
            t += 1_600_000;
            k.on_report(t, 3, 3, target);
            t += 400_000;
            k.on_report(t, 3, 3, target);
        }
        assert_eq!(k.missing, 0);
        // A device clock 300 ppm slow against the host never adds up to a loss.
        let mut d = MissCounter::new();
        let mut t = 1_000_000_000u64;
        for _ in 0..60_000 {
            t += 1_000_300;
            d.on_report(t, 3, 3, target);
        }
        assert_eq!(d.missing, 0);
        assert_eq!(d.drop_rate(), 0.0);
    }

    #[test]
    fn a_tiny_nudge_after_a_batch_gap_is_the_hand_stopping() {
        let mut m = MissCounter::new();
        let mut t = 1_000_000_000u64;
        for _ in 0..100 {
            t += 2_000_000;
            m.on_batch(t, &[(4, 4); 2], Some(1_000_000));
        }
        let before = (m.sustained_reports, m.sustained_ns);
        assert_eq!(m.on_batch(t + 30_000_000, &[(1, 0)], Some(1_000_000)), 0, "1 count after 30 ms");
        assert!(!m.sustained());
        assert_eq!((m.missing, m.sustained_reports, m.sustained_ns), (0, before.0, before.1));
        assert_eq!(m.on_batch(t + 31_000_000, &[], Some(1_000_000)), 0, "an empty wakeup is nothing");
    }

    #[test]
    fn wakeups_land_in_eight_bins() {
        let mut b = WakeupBins::default();
        for n in [0, 1, 2, 3, 4, 5, 8, 9, 16, 17, 31, 32, 64] {
            b.record(n);
        }
        assert_eq!(b.0, [1, 1, 1, 1, 2, 2, 2, 2]);
        let mut counts = [0u64; 65];
        counts[1] = 10;
        counts[6] = 2;
        counts[64] = 1;
        assert_eq!(WakeupBins::from_counts(&counts).0, [10, 0, 0, 0, 2, 0, 0, 1]);
        assert_eq!(WAKEUP_LABELS.len(), 8);
    }
}
