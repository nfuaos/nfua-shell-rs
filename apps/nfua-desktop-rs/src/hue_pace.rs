//! Pacing of the ambient hue-shift wallpaper on an uncomposited X server.
//!
//! Every hue step changes every pixel of the screen. Sent as one `ShmPutImage`, a 3840 x 2160
//! frame (33 MB) holds the X server for ~17.5 ms; no other client is served meanwhile. With the
//! "fast" mode stepping every 333 ms, a window dragged slowly stood still for ~3 refreshes at
//! 160 Hz about three times a second and then jumped to catch up with the pointer. So:
//!
//! - no hue step starts (and no band of one goes out) while another window is being moved or
//!   resized: the step waits until the drag is over, a 2 degree shift later is not noticeable;
//! - a step goes to the server in horizontal bands of at most [`BAND_BYTES`], one band per
//!   [`BAND_GAP`], so the server is never held longer than a small part of a refresh. Bands of
//!   the same step differ by 2 degrees of hue for a few milliseconds, which is not visible.

use std::time::{Duration, Instant};

/// Most bytes of one band: about 2 ms of server time at the measured ~1.9 GB/s upload rate,
/// well inside one refresh at 160 Hz (6.25 ms).
pub const BAND_BYTES: usize = 4 << 20;

/// Time between two bands of one step, so other clients' requests are served in between.
pub const BAND_GAP: Duration = Duration::from_millis(4);

/// Rows per band for a `width` x `height` frame of 4 byte pixels.
pub fn band_rows(width: u32, height: u32) -> u32 {
    let row_bytes = (width as usize * 4).max(1);
    ((BAND_BYTES / row_bytes) as u32).clamp(1, height.max(1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bands {
    next_row: u32,
    rows: u32,
    height: u32,
    at: Instant,
}

/// When hue steps are painted and how the painted frame goes to the server.
#[derive(Debug, Clone)]
pub struct HuePacer {
    last_step: Instant,
    bands: Option<Bands>,
}

impl HuePacer {
    pub fn new(now: Instant) -> Self {
        Self { last_step: now, bands: None }
    }

    /// Whether a new step may be painted at `now`. `held`: a window is being dragged.
    pub fn step_due(&self, now: Instant, interval: Duration, held: bool) -> bool {
        !held && self.bands.is_none() && now.saturating_duration_since(self.last_step) >= interval
    }

    /// A step was painted into the backbuffer at `now`: upload it band by band from now on.
    pub fn begin(&mut self, now: Instant, width: u32, height: u32) {
        self.last_step = now;
        self.bands = (width > 0 && height > 0).then(|| Bands {
            next_row: 0,
            rows: band_rows(width, height),
            height,
            at: now,
        });
    }

    /// The next band `(y, rows)` to upload at `now`, if one is due and no drag holds it back.
    pub fn next_band(&mut self, now: Instant, held: bool) -> Option<(u32, u32)> {
        let b = self.bands.as_mut().filter(|b| !held && now >= b.at)?;
        let y = b.next_row;
        let rows = b.rows.min(b.height - y);
        b.next_row += rows;
        b.at = now + BAND_GAP;
        if b.next_row >= b.height {
            self.bands = None;
        }
        Some((y, rows))
    }

    /// The whole frame went to the server some other way: the bands still owed are not needed.
    pub fn frame_presented(&mut self) {
        self.bands = None;
    }

    /// Whether a painted step still has bands to upload.
    #[cfg(test)]
    pub fn uploading(&self) -> bool {
        self.bands.is_some()
    }

    /// When the main loop has to wake for the next band or step. `None` while a drag holds the
    /// hue back: the end of the drag wakes the loop.
    pub fn next_wake(&self, interval: Duration, held: bool) -> Option<Instant> {
        if held {
            return None;
        }
        Some(self.bands.map_or(self.last_step + interval, |b| b.at))
    }
}

/// Poll timeout in milliseconds (rounded up, at least 1) until `at`; `-1` without a deadline.
pub fn timeout_ms(at: Option<Instant>, now: Instant) -> i32 {
    at.map_or(-1, |t| {
        t.saturating_duration_since(now).as_micros().div_ceil(1000).clamp(1, 60_000) as i32
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FAST: Duration = Duration::from_millis(333);
    const W: u32 = 3840;
    const H: u32 = 2160;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Steps `p` the way the desktop loop does for `total`, waking at every deadline (and every
    /// `wake` ms in between, like events would). Returns the times of every upload and its bytes.
    fn run(p: &mut HuePacer, t0: Instant, total: Duration, held: impl Fn(Duration) -> bool) -> Vec<(Duration, usize)> {
        let mut sent = Vec::new();
        let mut t = t0;
        while t < t0 + total {
            let h = held(t - t0);
            if p.step_due(t, FAST, h) {
                p.begin(t, W, H);
            }
            while let Some((_, rows)) = p.next_band(t, h) {
                sent.push((t - t0, rows as usize * W as usize * 4));
            }
            t += ms(1);
        }
        sent
    }

    #[test]
    fn a_4k_step_goes_out_in_bands_small_enough_for_one_refresh() {
        let rows = band_rows(W, H);
        assert!(rows as usize * W as usize * 4 <= BAND_BYTES);
        let bands = H.div_ceil(rows);
        assert!(bands >= 8, "a full 4K frame (33 MB) is cut into {bands} bands");
        // At the measured ~1.9 GB/s, one band holds the server for about 2 ms, a third of a
        // refresh at 160 Hz.
        let held_ms = (rows as f64 * W as f64 * 4.0) / 1.9e9 * 1000.0;
        assert!(held_ms < 6.25 / 2.0, "{held_ms:.2} ms per band");
    }

    #[test]
    fn every_row_of_a_step_is_uploaded_exactly_once_in_order() {
        let t0 = Instant::now();
        let mut p = HuePacer::new(t0);
        p.begin(t0, W, H);
        let mut covered = 0;
        let mut t = t0;
        while p.uploading() {
            if let Some((y, rows)) = p.next_band(t, false) {
                assert_eq!(y, covered, "bands follow each other without gaps");
                covered += rows;
            }
            t += ms(1);
        }
        assert_eq!(covered, H);
    }

    #[test]
    fn bands_are_spread_out_not_sent_in_one_burst() {
        let t0 = Instant::now();
        let mut p = HuePacer::new(t0);
        p.begin(t0, W, H);
        assert!(p.next_band(t0, false).is_some());
        assert_eq!(p.next_band(t0, false), None, "the second band waits for the gap");
        assert_eq!(p.next_band(t0 + BAND_GAP - ms(1), false), None);
        assert!(p.next_band(t0 + BAND_GAP, false).is_some());
    }

    #[test]
    fn no_upload_ever_holds_the_server_for_a_whole_refresh() {
        let t0 = Instant::now();
        let mut p = HuePacer::new(t0);
        let sent = run(&mut p, t0, ms(5_000), |_| false);
        assert!(!sent.is_empty());
        // Within any 6.25 ms refresh, at most one band (<= 4 MB) reaches the server, instead of
        // the 33 MB full frame that held it for ~17.5 ms.
        for w in sent.windows(2) {
            assert!(w[1].0 - w[0].0 >= BAND_GAP, "bands at {:?} and {:?}", w[0].0, w[1].0);
        }
        assert!(sent.iter().all(|&(_, bytes)| bytes <= BAND_BYTES));
        let frame = W as usize * H as usize * 4;
        let steps = sent.iter().map(|s| s.1).sum::<usize>() / frame;
        assert!((14..=16).contains(&steps), "{steps} hue steps in 5 s at 333 ms each");
    }

    #[test]
    fn nothing_reaches_the_server_while_a_window_is_dragged() {
        let t0 = Instant::now();
        let mut p = HuePacer::new(t0);
        // A slow 3 s drag starting at 1 s.
        let dragging = |t: Duration| (ms(1_000)..ms(4_000)).contains(&t);
        let sent = run(&mut p, t0, ms(6_000), dragging);
        assert!(sent.iter().all(|&(t, _)| !dragging(t)), "an upload during the drag");
        // The hue goes on right after the drag.
        assert!(sent.iter().any(|&(t, _)| (ms(4_000)..ms(4_010)).contains(&t)));
    }

    #[test]
    fn a_drag_starting_mid_step_holds_the_remaining_bands() {
        let t0 = Instant::now();
        let mut p = HuePacer::new(t0);
        p.begin(t0, W, H);
        assert!(p.next_band(t0, false).is_some());
        assert_eq!(p.next_band(t0 + ms(50), true), None);
        assert!(!p.step_due(t0 + ms(400), FAST, false), "no new step over an unfinished one");
        assert_eq!(p.next_wake(FAST, true), None, "a drag wakes nothing");
        assert_eq!(p.next_band(t0 + ms(60), false), Some((band_rows(W, H), band_rows(W, H))));
    }

    #[test]
    fn a_full_present_drops_the_bands_still_owed() {
        let t0 = Instant::now();
        let mut p = HuePacer::new(t0);
        p.begin(t0, W, H);
        p.frame_presented();
        assert!(!p.uploading());
        assert_eq!(p.next_band(t0 + ms(10), false), None);
        assert_eq!(p.next_wake(FAST, false), Some(t0 + FAST));
    }

    #[test]
    fn the_loop_wakes_for_bands_then_for_the_next_step() {
        let t0 = Instant::now();
        let mut p = HuePacer::new(t0);
        assert_eq!(p.next_wake(FAST, false), Some(t0 + FAST));
        p.begin(t0 + FAST, W, H);
        assert_eq!(p.next_wake(FAST, false), Some(t0 + FAST), "first band at once");
        p.next_band(t0 + FAST, false);
        assert_eq!(p.next_wake(FAST, false), Some(t0 + FAST + BAND_GAP));
        // The next step counts from when this one was painted, not from when the loop last slept.
        let mut t = t0 + FAST;
        while p.uploading() {
            t += BAND_GAP;
            p.next_band(t, false);
        }
        assert_eq!(p.next_wake(FAST, false), Some(t0 + FAST + FAST));
    }

    #[test]
    fn timeout_rounds_up_and_stays_in_range() {
        let t = Instant::now();
        assert_eq!(timeout_ms(None, t), -1);
        assert_eq!(timeout_ms(Some(t), t), 1, "a due deadline still sleeps a tick, never forever");
        assert_eq!(timeout_ms(Some(t + Duration::from_micros(4_100)), t), 5);
        assert_eq!(timeout_ms(Some(t + ms(333)), t), 333);
    }

    #[test]
    fn the_desktop_loop_paces_hue_steps_and_never_sends_one_whole_over_shm() {
        let src = include_str!("lib.rs");
        let tick = src.split("// R18 Slow Ambient Hue-Shift tick").nth(1).unwrap();
        let tick = tick.split("if need_full_redraw {").next().unwrap();
        assert!(tick.contains("hue_pacer.step_due(Instant::now(), interval, drag_active)"));
        assert!(tick.contains("if surface.uses_shm() {\n                            hue_pacer.begin("));
        assert!(tick.contains("hue_pacer.next_band(Instant::now(), drag_active)"));
        assert!(!src.contains("last_hue_tick"), "the old unpaced timer is gone");
    }

    #[test]
    fn tiny_and_empty_frames() {
        assert_eq!(band_rows(0, 0), 1);
        assert_eq!(band_rows(100, 10), 10, "a small frame is one band");
        let t0 = Instant::now();
        let mut p = HuePacer::new(t0);
        p.begin(t0, 0, 0);
        assert!(!p.uploading());
        p.begin(t0, 100, 10);
        assert_eq!(p.next_band(t0, false), Some((0, 10)));
        assert!(!p.uploading());
    }
}
