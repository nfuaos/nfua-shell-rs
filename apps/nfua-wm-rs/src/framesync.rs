//! Frame synchronization with clients (`_NET_WM_SYNC_REQUEST_COUNTER`, `_NET_WM_FRAME_DRAWN`,
//! `_NET_WM_FRAME_TIMINGS`).
//!
//! `_NET_SUPPORTED` is one list for the whole display. Once it names `_NET_WM_FRAME_DRAWN`, a toolkit with
//! an extended counter stops drawing after *every* finished frame until the message arrives, in menus and
//! other unmanaged windows too. So every window with an extended counter is followed and answered here,
//! redirected or not. An answer is also the client's only brake, hence the pacing.

use crate::ewmh::Ewmh;
use crate::geom::Rect;
use nfua_common_rs::display_hz::{self, CrtcRate};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
#[cfg(test)]
use x11rb::protocol::randr::{self, ModeFlag};
use x11rb::protocol::sync::{self, AlarmNotifyEvent, CreateAlarmAux, Int64, ALARMSTATE, TESTTYPE, VALUETYPE};
use x11rb::protocol::xproto::{ClientMessageEvent, ConnectionExt as _, EventMask, Window};
use x11rb::rust_connection::RustConnection;

/// Pace of windows that draw straight to the screen: what toolkits use without frame messages.
const DIRECT: Duration = Duration::from_micros(16_667);
/// The answer is sent after this long even when the frame was never reported as shown.
const LATEST: Duration = Duration::from_millis(50);
/// Outputs slower than this (20 Hz) are paced like direct drawing: the 60 Hz brake is the better one.
const SLOWEST: Duration = Duration::from_millis(50);

pub fn join(v: Int64) -> i64 {
    (i64::from(v.hi) << 32) | i64::from(v.lo)
}

/// `CLOCK_MONOTONIC` in microseconds, the clock toolkits compare the timestamps with.
pub fn monotonic_us() -> u64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `t` is a valid timespec to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1000
}

/// `_NET_WM_FRAME_DRAWN`: counter value and time, low half first.
pub fn drawn_data(value: i64, at_us: u64) -> [u32; 5] {
    [value as u32, (value >> 32) as u32, at_us as u32, (at_us >> 32) as u32, 0]
}

/// `_NET_WM_FRAME_TIMINGS`: counter value, presentation offset (0 = unknown), refresh interval in
/// microseconds (rounded, so 1024 Hz reads 977, not 976), frame delay (0 = none).
pub fn timings_data(value: i64, refresh: Duration) -> [u32; 5] {
    let us = (refresh.as_nanos() + 500) / 1000;
    [value as u32, (value >> 32) as u32, 0, us.min(u128::from(u32::MAX)) as u32, 0]
}

/// Refresh interval of a video mode; `None` for modes without real timings (or slower than 20 Hz).
#[cfg(test)]
fn mode_interval(m: &randr::ModeInfo) -> Option<Duration> {
    display_hz::mode_period_ns(m).map(Duration::from_nanos).filter(|&d| d <= SLOWEST)
}

/// A usable pacing period of an output: exact, any rate up to the sanity bound, at most [`SLOWEST`].
fn usable(period_ns: u64) -> Option<Duration> {
    display_hz::sane_period_ns(period_ns).then(|| Duration::from_nanos(period_ns)).filter(|&d| d <= SLOWEST)
}

/// Interval of the fastest active output; [`DIRECT`] without any usable one.
pub fn fastest_interval(crtcs: &[CrtcRate]) -> Duration {
    crtcs.iter().filter_map(|r| usable(r.period_ns)).min().unwrap_or(DIRECT)
}

/// Interval of the output that shows most of `r`, the fastest one when `r` is on none.
pub fn interval_for_rect(crtcs: &[CrtcRate], r: Rect) -> Duration {
    let (w, h) = (r.w.max(1) as u32, r.h.max(1) as u32);
    display_hz::period_for_rect(crtcs, r.x, r.y, w, h)
        .and_then(usable)
        .unwrap_or_else(|| fastest_interval(crtcs))
}

/// A finished frame whose client waits for the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Owed {
    value: i64,
    at: Instant,
    /// Serial of the presentation that shows the frame; its completion brings the answer forward.
    shown_by: Option<u32>,
}

/// Decides when a finished frame is answered. Pure, so every rule is tested without a server.
#[derive(Debug, Default)]
struct Pace {
    owed: Option<Owed>,
    /// When the previous answer was due; counting from there keeps late wake-ups from adding up.
    last: Option<Instant>,
}

impl Pace {
    fn finished(&mut self, value: i64, interval: Duration, shown_by: Option<u32>, now: Instant) {
        let at = match shown_by {
            Some(_) => now + LATEST,
            None => self.last.map_or(now, |t| now.max(t + interval)),
        };
        self.owed = Some(Owed { value, at, shown_by });
    }

    fn shown(&mut self, serial: u32, now: Instant) {
        if let Some(o) = self.owed.as_mut() {
            if o.shown_by.is_some_and(|s| serial.wrapping_sub(s) as i32 >= 0) {
                (o.at, o.shown_by) = (now, None);
            }
        }
    }

    /// Counter value to answer now.
    fn take(&mut self, now: Instant) -> Option<i64> {
        let o = self.owed.take_if(|o| o.at <= now)?;
        self.last = Some(o.at);
        Some(o.value)
    }
}

#[derive(Debug)]
struct Watch {
    counter: u32,
    alarm: u32,
    /// The counter is the extended one: odd while the client paints.
    extended: bool,
    value: i64,
    pace: Pace,
    /// Pending `_NET_WM_SYNC_REQUEST` value awaiting client counter ack and when it was sent.
    pending_sync: Option<(i64, Instant)>,
    /// Highest `_NET_WM_SYNC_REQUEST` value issued so consecutive requests remain monotonic even
    /// after a timeout fallback.
    last_requested: Option<i64>,
    /// Where the window is shown (root coordinates), to pace it by its own output; `None` = unknown
    /// (the fastest output paces it).
    rect: Option<Rect>,
}

/// Whether counter `value` satisfies an in-flight `_NET_WM_SYNC_REQUEST` for `target`.
///
/// Extended counters must also land on an even ("finished painting") value.
pub fn sync_reached(value: i64, target: i64, extended: bool) -> bool {
    value >= target && (!extended || value & 1 == 0)
}

/// Next strictly increasing `_NET_WM_SYNC_REQUEST` value for a watched counter.
///
/// Extended counters also count normal frames (two steps each), so the request steps ahead by more
/// than the client can count on its own within the resize sync timeout at `refresh` (at least 240,
/// even), and stays above any previously requested value so a late ack of a timed-out request never
/// satisfies a newer one.
pub fn next_sync_value(current: i64, last_requested: Option<i64>, extended: bool, refresh: Duration) -> i64 {
    if extended {
        let timeout_ns = u128::from(crate::wm::RESIZE_SYNC_TIMEOUT_MS) * 1_000_000;
        let frames = timeout_ns.div_ceil(refresh.as_nanos().max(1)).min(i64::MAX as u128 / 4) as i64;
        let lead = frames.saturating_mul(2).saturating_add(2).max(240);
        let base = current.saturating_add(lead);
        let floor = last_requested.map_or(base, |prev| prev.saturating_add(2));
        base.max(floor) & !1
    } else {
        let base = current.saturating_add(1);
        let floor = last_requested.map_or(base, |prev| prev.saturating_add(1));
        base.max(floor)
    }
}

/// Every followed window. A watch lives as long as its counter, whoever the window's parent is.
pub struct FrameSync {
    available: bool,
    /// Interval of the fastest active output (the fallback for windows on no known output).
    refresh: Duration,
    /// Active outputs with their exact periods; read on RandR changes only, never per frame.
    crtcs: Vec<CrtcRate>,
    watches: HashMap<Window, Watch>,
}

impl FrameSync {
    pub fn probe(x: &Ewmh) -> Self {
        let mut fs = Self {
            available: sync::initialize(&x.conn, 3, 1).is_ok_and(|c| c.reply().is_ok()),
            refresh: DIRECT,
            crtcs: Vec::new(),
            watches: HashMap::new(),
        };
        fs.reload_outputs(x);
        fs
    }

    /// The active outputs changed (RandR): every pace follows the new periods.
    pub fn set_outputs(&mut self, crtcs: Vec<CrtcRate>) {
        self.refresh = fastest_interval(&crtcs);
        self.crtcs = crtcs;
    }

    /// Read the active outputs again (RandR round trips; call on RandR notifications only).
    pub fn reload_outputs(&mut self, x: &Ewmh) {
        self.set_outputs(display_hz::active_crtcs(&x.conn, x.root));
    }

    #[cfg(test)]
    pub fn set_refresh(&mut self, refresh: Duration) {
        self.refresh = refresh;
    }

    /// Interval of the fastest active output.
    pub fn refresh(&self) -> Duration {
        self.refresh
    }

    /// Interval of the output that shows most of `r` (root coordinates); the fastest output when
    /// `r` is on none. A pure lookup: no request, no allocation.
    pub fn period_for_rect(&self, r: Rect) -> Duration {
        if self.crtcs.len() <= 1 {
            return self.refresh;
        }
        interval_for_rect(&self.crtcs, r)
    }

    /// Interval a followed window is paced at.
    fn period_of(&self, w: &Watch) -> Duration {
        w.rect.map_or(self.refresh, |r| self.period_for_rect(r))
    }

    /// Note where a followed window is shown now (root coordinates). Cheap: one map lookup.
    pub fn place(&mut self, win: Window, r: Rect) {
        if let Some(w) = self.watches.get_mut(&win) {
            w.rect = Some(r);
        }
    }

    /// Whether `win` has a followed counter.
    pub fn watches(&self, win: Window) -> bool {
        self.watches.contains_key(&win)
    }

    /// Shortest interval among the answers that are owed right now; `None` = nothing owed.
    pub fn owed_period(&self) -> Option<Duration> {
        self.watches.values().filter(|w| w.pace.owed.is_some()).map(|w| self.period_of(w)).min()
    }

    /// Follow the frame counter of `win` through an alarm that fires on every increase.
    pub fn watch(&mut self, c: &RustConnection, win: Window, counters: &[u32], now: Instant) {
        let (counter, extended) = match *counters {
            [_, ext, ..] if ext != 0 => (ext, true),
            [basic, ..] if basic != 0 => (basic, false),
            _ => return self.forget(c, win),
        };
        if !self.available || self.watches.get(&win).is_some_and(|w| w.counter == counter) {
            return;
        }
        self.forget(c, win);
        let start = || -> Option<(i64, u32)> {
            let alarm = c.generate_id().ok()?;
            let one = Int64 { hi: 0, lo: 1 };
            let aux = CreateAlarmAux::new()
                .counter(counter)
                .value_type(VALUETYPE::RELATIVE)
                .value(one)
                .test_type(TESTTYPE::POSITIVE_COMPARISON)
                .delta(one)
                .events(1);
            sync::create_alarm(c, alarm, &aux).ok()?.check().ok()?;
            // Read after the alarm exists: no step can fall between the two.
            let now = sync::query_counter(c, counter).ok()?.reply().ok()?.counter_value;
            Some((join(now), alarm))
        };
        let Some((value, alarm)) = start() else { return };
        self.watches.insert(
            win,
            Watch {
                counter,
                alarm,
                extended,
                value,
                pace: Pace::default(),
                pending_sync: None,
                last_requested: None,
                rect: None,
            },
        );
        if value != 0 {
            // A frame finished before anybody listened may be waited for already.
            self.finished(win, value, false, None, now);
        }
    }

    pub fn forget(&mut self, c: &RustConnection, win: Window) {
        if let Some(w) = self.watches.remove(&win) {
            let _ = sync::destroy_alarm(c, w.alarm);
        }
    }

    /// `(extended, value)` of a followed counter.
    pub fn state(&self, win: Window) -> Option<(bool, i64)> {
        self.watches.get(&win).map(|w| (w.extended, w.value))
    }

    /// The window whose counter moved, and the new value.
    pub fn alarm(&mut self, c: &RustConnection, e: &AlarmNotifyEvent) -> Option<(Window, i64)> {
        let (&win, w) = self.watches.iter_mut().find(|(_, w)| w.alarm == e.alarm)?;
        if e.state != ALARMSTATE::ACTIVE {
            self.forget(c, win); // the client destroyed the counter
            return None;
        }
        w.value = join(e.counter_value);
        if w.pending_sync.is_some_and(|(target, _)| sync_reached(w.value, target, w.extended)) {
            w.pending_sync = None;
        }
        Some((win, w.value))
    }

    /// Return the next `_NET_WM_SYNC_REQUEST` `(value, extended)` for `win`, or `None` when `win`
    /// has no watched counter or an earlier request is still awaiting ack within `timeout`.
    pub fn resize_request(&mut self, win: Window, now: Instant, timeout: Duration) -> Option<(i64, bool)> {
        let period = self.watches.get(&win).map(|w| self.period_of(w))?;
        let w = self.watches.get_mut(&win)?;
        if w.pending_sync.is_some_and(|(_, since)| now.saturating_duration_since(since) < timeout) {
            return None;
        }
        let next = next_sync_value(w.value, w.last_requested, w.extended, period);
        w.last_requested = Some(next);
        w.pending_sync = Some((next, now));
        Some((next, w.extended))
    }

    /// Record a `_NET_WM_SYNC_REQUEST` value generated elsewhere (by `Redirect`'s clock) so this
    /// watch stays monotonic if redirection is later dropped.
    pub fn note_sync_request(&mut self, win: Window, value: i64, now: Instant) {
        if let Some(w) = self.watches.get_mut(&win) {
            w.last_requested = Some(w.last_requested.map_or(value, |prev| prev.max(value)));
            w.pending_sync = Some((value, now));
        }
    }

    /// The counter reached `value`. `shown_by` is the presentation that brings the frame to the screen.
    pub fn finished(&mut self, win: Window, value: i64, _redirected: bool, shown_by: Option<u32>, now: Instant) {
        let Some(interval) = self.watches.get(&win).map(|w| self.period_of(w)) else { return };
        if let Some(w) = self.watches.get_mut(&win).filter(|w| w.extended && value & 1 == 0) {
            w.pace.finished(value, interval, shown_by, now);
        }
    }

    pub fn shown(&mut self, win: Window, serial: u32, now: Instant) {
        if let Some(w) = self.watches.get_mut(&win) {
            w.pace.shown(serial, now);
        }
    }

    pub fn due(&self) -> Option<Instant> {
        self.watches.values().filter_map(|w| w.pace.owed).map(|o| o.at).min()
    }

    /// Send every answer that is due. The caller flushes.
    pub fn answer(&mut self, x: &Ewmh, now: Instant) {
        let (refresh, crtcs) = (self.refresh, &self.crtcs);
        for (&win, w) in &mut self.watches {
            if let Some(value) = w.pace.take(now) {
                let period = match w.rect {
                    Some(r) if crtcs.len() > 1 => interval_for_rect(crtcs, r),
                    _ => refresh,
                };
                send(x, win, value, period);
            }
        }
    }

    /// Nobody answers from here on: let every client go, whatever it waits for. Call this after the
    /// promise was withdrawn and the check window is gone, so that clients learn about that first.
    pub fn release_all(&mut self, x: &Ewmh) {
        let refresh = self.refresh;
        for (win, w) in self.watches.drain().filter(|(_, w)| w.extended) {
            send(x, win, w.value, refresh);
        }
    }
}

fn send(x: &Ewmh, win: Window, value: i64, refresh: Duration) {
    for (kind, data) in [
        (x.atoms._NET_WM_FRAME_DRAWN, drawn_data(value, monotonic_us())),
        (x.atoms._NET_WM_FRAME_TIMINGS, timings_data(value, refresh)),
    ] {
        let ev = ClientMessageEvent::new(32, win, kind, data);
        let _ = x.conn.send_event(false, win, EventMask::NO_EVENT, ev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn counter_values_keep_their_sign_and_width() {
        assert_eq!(join(Int64 { hi: 1, lo: 2 }), (1 << 32) + 2);
        assert_eq!(join(Int64 { hi: -1, lo: u32::MAX }), -1);
    }

    #[test]
    fn frame_messages_carry_both_halves_low_first() {
        let value = (7 << 32) | 0xffff_fff0;
        assert_eq!(drawn_data(value, (3 << 32) | 9), [0xffff_fff0, 7, 9, 3, 0]);
        assert_eq!(timings_data(value, Duration::from_micros(6250)), [0xffff_fff0, 7, 0, 6250, 0]);
        assert_eq!(timings_data(1, Duration::from_nanos(976_563))[3], 977, "1024 Hz rounds, never truncates");
        assert_eq!(timings_data(1, Duration::from_nanos(250_000))[3], 250);
        assert_eq!(timings_data(1, Duration::from_nanos(6_944_444))[3], 6944);
        let (a, b) = (monotonic_us(), monotonic_us());
        assert!(a > 0 && b >= a);
    }

    #[test]
    fn answers_come_at_once_after_a_pause_and_paced_in_a_row() {
        let t = Instant::now();
        let mut p = Pace::default();
        p.finished(2, DIRECT, None, t);
        assert_eq!(p.take(t), Some(2), "first frame: no waiting");
        p.finished(4, DIRECT, None, t + ms(1));
        assert_eq!(p.take(t + ms(16)), None, "a fast client is held to the pace");
        assert_eq!(p.take(t + ms(18)), Some(4));
        p.finished(6, DIRECT, None, t + ms(19));
        assert_eq!(p.owed.unwrap().at, t + 2 * DIRECT, "a late wake-up does not slow the pace down");
        assert_eq!(p.take(t + ms(60)), Some(6));
        p.finished(8, DIRECT, None, t + ms(200));
        assert_eq!(p.take(t + ms(200)), Some(8), "after a pause at once again");
        assert_eq!(p.take(t + ms(900)), None, "one answer per frame");
    }

    #[test]
    fn a_presented_frame_is_answered_when_shown_or_after_the_limit() {
        let t = Instant::now();
        let mut p = Pace::default();
        p.finished(2, ms(6), Some(u32::MAX), t);
        p.shown(u32::MAX - 1, t + ms(1));
        assert_eq!(p.take(t + ms(2)), None, "an older presentation");
        p.shown(0, t + ms(3));
        assert_eq!(p.take(t + ms(3)), Some(2), "a newer one counts, across the wrap too");
        p.finished(4, ms(6), Some(5), t + ms(4));
        assert_eq!(p.take(t + ms(53)), None);
        assert_eq!(p.take(t + ms(4) + LATEST), Some(4), "never shown: the client is not left frozen");
    }

    #[test]
    fn refresh_interval_of_modes() {
        let mode = |dot_clock, htotal, vtotal| randr::ModeInfo { dot_clock, htotal, vtotal, ..Default::default() };
        assert_eq!(mode_interval(&mode(148_500_000, 2200, 1125)), Some(Duration::from_nanos(16_666_667)));
        assert_eq!(mode_interval(&mode(1_425_600_000, 4000, 2227)), Some(Duration::from_nanos(6_248_597)));
        assert_eq!(mode_interval(&mode(0, 0, 0)), None, "virtual screens");
        assert_eq!(mode_interval(&mode(1, 4000, 2000)), None);
        let twice = randr::ModeInfo { mode_flags: ModeFlag::INTERLACE, ..mode(74_250_000, 2200, 1125) };
        assert_eq!(mode_interval(&twice), Some(Duration::from_nanos(16_666_667)));
        // Faster than 1000 Hz is a real mode, never rejected (the GTK pace would drop to 60 Hz).
        assert_eq!(mode_interval(&mode(2_304_000_000, 2000, 1125)), Some(Duration::from_nanos(976_563)));
        assert_eq!(mode_interval(&mode(1_680_000_000, 800, 525)), Some(Duration::from_nanos(250_000)));
        // Slower than 20 Hz keeps the 60 Hz brake.
        assert_eq!(mode_interval(&mode(10_000_000, 2200, 1125)), None);
    }

    fn crtc(x: i32, w: u32, period_ns: u64) -> CrtcRate {
        CrtcRate { x, y: 0, w, h: 2160, period_ns }
    }

    fn watch(extended: bool, value: i64) -> Watch {
        Watch {
            counter: 10,
            alarm: 20,
            extended,
            value,
            pace: Pace::default(),
            pending_sync: None,
            last_requested: None,
            rect: None,
        }
    }

    #[test]
    fn each_output_paces_its_own_windows_and_the_fastest_is_the_fallback() {
        let outputs = vec![crtc(0, 3840, 6_944_444), crtc(3840, 1920, 16_666_667), crtc(5760, 1920, 976_563)];
        assert_eq!(fastest_interval(&outputs), Duration::from_nanos(976_563));
        assert_eq!(fastest_interval(&[]), DIRECT, "no RandR: direct drawing pace");
        assert_eq!(fastest_interval(&[crtc(0, 10, 0), crtc(0, 10, 2_000_000_000)]), DIRECT, "corrupt periods");
        let on = |x, w| interval_for_rect(&outputs, Rect::new(x, 100, w, 800));
        assert_eq!(on(100, 1200), Duration::from_nanos(6_944_444), "144 Hz monitor");
        assert_eq!(on(4000, 1200), Duration::from_nanos(16_666_667), "60 Hz monitor");
        assert_eq!(on(6000, 800), Duration::from_nanos(976_563), "1024 Hz monitor");
        assert_eq!(on(3000, 1200), Duration::from_nanos(6_944_444), "mostly on the 144 Hz one");
        assert_eq!(on(-9000, 100), Duration::from_nanos(976_563), "off every output: the fastest");
        // The same through a FrameSync: per window, from its rect; unknown rect = fastest.
        let mut fs = FrameSync { available: true, refresh: DIRECT, crtcs: Vec::new(), watches: HashMap::new() };
        fs.set_outputs(outputs);
        assert_eq!(fs.refresh(), Duration::from_nanos(976_563));
        fs.watches.insert(5, watch(true, 0));
        let t = Instant::now();
        fs.finished(5, 2, false, None, t);
        assert_eq!(fs.owed_period(), Some(Duration::from_nanos(976_563)), "unknown rect: the fastest");
        fs.watches.get_mut(&5).unwrap().pace.take(t);
        fs.place(5, Rect::new(4000, 0, 800, 600));
        assert_eq!(fs.owed_period(), None);
        fs.finished(5, 4, false, None, t);
        assert_eq!(fs.due(), Some(t + Duration::from_nanos(16_666_667)), "a 60 Hz window is not answered at 1024 Hz");
        assert_eq!(fs.owed_period(), Some(Duration::from_nanos(16_666_667)));
        // One output: no lookup at all, the single period.
        fs.set_outputs(vec![crtc(0, 3840, 6_944_444)]);
        assert_eq!(fs.period_for_rect(Rect::new(-50_000, 0, 1, 1)), Duration::from_nanos(6_944_444));
    }

    #[test]
    fn sync_request_values_stay_monotonic_and_respect_timeout() {
        // Basic counter: 0 -> 1, and if a timeout occurs before ack, the next request advances to 2
        // so a late ack of 1 cannot prematurely unlock resize 2.
        let hz144 = Duration::from_nanos(6_944_444);
        assert_eq!(next_sync_value(0, None, false, hz144), 1);
        assert_eq!(next_sync_value(0, Some(1), false, hz144), 2);
        assert_eq!(next_sync_value(5, Some(2), false, hz144), 6);

        // Extended counter: always even and strictly advancing even across odd in-flight values.
        assert_eq!(next_sync_value(0, None, true, hz144), 240);
        assert_eq!(next_sync_value(5, None, true, hz144), 244);
        assert_eq!(next_sync_value(5, Some(244), true, hz144), 246);
        assert_eq!(next_sync_value(0, None, true, Duration::from_nanos(6_250_000)), 240, "160 Hz keeps 240");
        // At 4000 Hz a client counts 160 frames (320 steps) inside the 40 ms timeout on its own:
        // the lead must be larger, so the request is never "reached" before the client answers.
        let lead = next_sync_value(0, None, true, Duration::from_nanos(250_000));
        assert!(lead >= 322 && lead % 2 == 0, "{lead}");
        assert_eq!(next_sync_value(0, None, true, Duration::from_nanos(976_563)), 240);
        assert!(next_sync_value(0, None, true, Duration::ZERO) > 0, "a zero period cannot overflow");

        // Completion rule: basic accepts >= target; extended requires even >= target.
        assert!(!sync_reached(0, 1, false));
        assert!(sync_reached(1, 1, false));
        assert!(sync_reached(2, 1, false));
        assert!(!sync_reached(239, 240, true));
        assert!(!sync_reached(241, 240, true), "odd means still painting");
        assert!(sync_reached(240, 240, true));
        assert!(sync_reached(242, 240, true));

        // Watch state machine: holds new requests during timeout, releases on ack or expiry.
        let t0 = Instant::now();
        let timeout = ms(40);
        let mut fs = FrameSync { available: true, refresh: DIRECT, crtcs: Vec::new(), watches: HashMap::new() };
        fs.watches.insert(77, watch(true, 4));
        // Unredirected window still paces at `self.refresh` (e.g. 160 Hz, never forced down to 60 Hz).
        fs.set_refresh(Duration::from_micros(6_250));
        fs.finished(77, 6, false, None, t0);
        let pace_msg_due = fs.due();
        assert_eq!(pace_msg_due, Some(t0));
        fs.watches.get_mut(&77).unwrap().pace.take(t0);
        fs.finished(77, 8, false, None, t0 + Duration::from_millis(1));
        assert_eq!(fs.due(), Some(t0 + Duration::from_micros(6_250)));
        fs.watches.get_mut(&77).unwrap().pace = Pace::default();
        fs.watches.get_mut(&77).unwrap().value = 4;
        assert_eq!(fs.resize_request(77, t0, timeout), Some((244, true)));
        assert_eq!(fs.resize_request(77, t0 + ms(16), timeout), None, "in flight within 40 ms timeout");
        assert_eq!(fs.resize_request(77, t0 + ms(39), timeout), None);
        // Timeout fallback at 40 ms produces a strictly higher even counter.
        assert_eq!(fs.resize_request(77, t0 + ms(40), timeout), Some((246, true)));
        // Stale odd/earlier counter updates do not clear the newer request.
        {
            let w = fs.watches.get_mut(&77).unwrap();
            w.value = 244;
            assert!(!sync_reached(w.value, w.pending_sync.unwrap().0, true));
            w.value = 247;
            assert!(!sync_reached(w.value, w.pending_sync.unwrap().0, true));
            w.value = 248;
            if w.pending_sync.is_some_and(|(target, _)| sync_reached(w.value, target, w.extended)) {
                w.pending_sync = None;
            }
        }
        assert_eq!(fs.resize_request(77, t0 + ms(41), timeout), Some((488, true)), "ack unlocked immediately");
    }
}
