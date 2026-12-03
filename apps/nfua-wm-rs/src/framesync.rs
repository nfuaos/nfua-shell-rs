//! Frame synchronization with clients (`_NET_WM_SYNC_REQUEST_COUNTER`, `_NET_WM_FRAME_DRAWN`,
//! `_NET_WM_FRAME_TIMINGS`).
//!
//! `_NET_SUPPORTED` is one list for the whole display. Once it names `_NET_WM_FRAME_DRAWN`, a toolkit with
//! an extended counter stops drawing after *every* finished frame until the message arrives, in menus and
//! other unmanaged windows too. So every window with an extended counter is followed and answered here,
//! redirected or not. An answer is also the client's only brake, hence the pacing.

use crate::ewmh::Ewmh;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ModeFlag};
use x11rb::protocol::sync::{self, AlarmNotifyEvent, CreateAlarmAux, Int64, ALARMSTATE, TESTTYPE, VALUETYPE};
use x11rb::protocol::xproto::{ClientMessageEvent, ConnectionExt as _, EventMask, Window};
use x11rb::rust_connection::RustConnection;

/// Pace of windows that draw straight to the screen: what toolkits use without frame messages.
const DIRECT: Duration = Duration::from_micros(16_667);
/// The answer is sent after this long even when the frame was never reported as shown.
const LATEST: Duration = Duration::from_millis(50);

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
/// microseconds, frame delay (0 = none).
pub fn timings_data(value: i64, refresh: Duration) -> [u32; 5] {
    [value as u32, (value >> 32) as u32, 0, refresh.as_micros() as u32, 0]
}

/// Refresh interval of a video mode; `None` for modes without real timings.
fn mode_interval(m: &randr::ModeInfo) -> Option<Duration> {
    let mut dots = u64::from(m.htotal) * u64::from(m.vtotal);
    if m.mode_flags.contains(ModeFlag::DOUBLE_SCAN) {
        dots *= 2;
    }
    if m.mode_flags.contains(ModeFlag::INTERLACE) {
        dots /= 2;
    }
    let us = (dots * 1_000_000).checked_div(u64::from(m.dot_clock))?;
    (1_000..=50_000).contains(&us).then(|| Duration::from_micros(us))
}

/// Interval of the fastest active output.
pub fn refresh_interval(x: &Ewmh) -> Duration {
    let c = &x.conn;
    let res = randr::get_screen_resources_current(c, x.root).ok().and_then(|c| c.reply().ok());
    let fastest = res.and_then(|res| {
        let asked: Vec<_> = res
            .crtcs
            .iter()
            .filter_map(|&crtc| randr::get_crtc_info(c, crtc, res.config_timestamp).ok())
            .collect();
        // Every reply is collected, so none is left behind on the connection.
        let modes: Vec<u32> = asked.into_iter().filter_map(|a| a.reply().ok()).map(|i| i.mode).collect();
        res.modes.iter().filter(|m| modes.contains(&m.id)).filter_map(mode_interval).min()
    });
    fastest.unwrap_or(DIRECT)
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
}

/// Every followed window. A watch lives as long as its counter, whoever the window's parent is.
pub struct FrameSync {
    available: bool,
    refresh: Duration,
    watches: HashMap<Window, Watch>,
}

impl FrameSync {
    pub fn probe(x: &Ewmh) -> Self {
        Self {
            available: sync::initialize(&x.conn, 3, 1).is_ok_and(|c| c.reply().is_ok()),
            refresh: refresh_interval(x),
            watches: HashMap::new(),
        }
    }

    pub fn set_refresh(&mut self, refresh: Duration) {
        self.refresh = refresh;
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
        self.watches.insert(win, Watch { counter, alarm, extended, value, pace: Pace::default() });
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
        Some((win, w.value))
    }

    /// The counter reached `value`. `shown_by` is the presentation that brings the frame to the screen.
    pub fn finished(&mut self, win: Window, value: i64, redirected: bool, shown_by: Option<u32>, now: Instant) {
        let interval = if redirected { self.refresh } else { DIRECT };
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
        for (&win, w) in &mut self.watches {
            if let Some(value) = w.pace.take(now) {
                send(x, win, value, self.refresh);
            }
        }
    }

    /// Nobody answers from here on: let every client go, whatever it waits for. Call this after the
    /// promise was withdrawn and the check window is gone, so that clients learn about that first.
    pub fn release_all(&mut self, x: &Ewmh) {
        for (win, w) in self.watches.drain().filter(|(_, w)| w.extended) {
            send(x, win, w.value, self.refresh);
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
        assert_eq!(mode_interval(&mode(148_500_000, 2200, 1125)), Some(Duration::from_micros(16_666)));
        assert_eq!(mode_interval(&mode(1_425_600_000, 4000, 2227)), Some(Duration::from_micros(6248)));
        assert_eq!(mode_interval(&mode(0, 0, 0)), None, "virtual screens");
        assert_eq!(mode_interval(&mode(1, 4000, 2000)), None);
        let twice = randr::ModeInfo { mode_flags: ModeFlag::INTERLACE, ..mode(74_250_000, 2200, 1125) };
        assert_eq!(mode_interval(&twice), Some(Duration::from_micros(16_666)));
    }
}
