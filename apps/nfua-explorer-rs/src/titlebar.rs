//! Frameless (client-side decorated) caption behaviour: drag to move, double-click to maximize.
//!
//! A press on empty caption space (the title bar and the empty part of the menu tab row) does
//! not hand the pointer to the window manager right away. Doing so used to let the window
//! manager's move grab take the press, and the press was never recorded as a click, so the
//! second click of a double-click had nothing to pair with and maximize never happened.
//!
//! Instead the press is recorded here: a second press soon after, close by, toggles maximize;
//! otherwise the move is only handed to the window manager (`_NET_WM_MOVERESIZE`) once the
//! pointer has really moved past a small threshold with the button still down.

use std::time::{Duration, Instant};

/// Two caption presses within this long count as a double-click.
pub const CAPTION_DBL_CLICK: Duration = Duration::from_millis(420);
/// ... and within this many logical px of each other (scaled by the HiDPI factor).
pub const CAPTION_DBL_SLOP_LOGICAL: i32 = 6;
/// Pointer travel, in logical px, before a held caption press turns into a window move.
pub const CAPTION_DRAG_THRESHOLD_LOGICAL: i32 = 4;

/// What a left press on empty caption space should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionPress {
    /// Second click of a double-click: toggle maximize <-> restore.
    ToggleMaximize,
    /// First click: arm a move that starts once the pointer leaves the drag threshold.
    ArmMove,
}

/// The previous caption press (time and root position), kept to pair double-clicks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptionClick {
    pub at: Instant,
    pub rx: i32,
    pub ry: i32,
}

/// A held caption press waiting for enough motion to become a window move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingCaptionMove {
    /// Root position of the press: the move is anchored here so the window never jumps.
    pub rx: i32,
    pub ry: i32,
}

impl PendingCaptionMove {
    /// The pointer at root `(rx, ry)` has travelled far enough to start the move.
    pub fn should_start(&self, rx: i32, ry: i32, threshold_px: i32) -> bool {
        let t = threshold_px.max(1);
        (rx - self.rx).abs() >= t || (ry - self.ry).abs() >= t
    }
}

/// Classify a caption press at root `(rx, ry)` at `now`, given the previous caption press.
/// `slop_px` is the double-click distance tolerance in physical px.
pub fn classify_caption_press(prev: Option<CaptionClick>, now: Instant, rx: i32, ry: i32, slop_px: i32) -> CaptionPress {
    let is_dbl = prev.is_some_and(|p| {
        now.checked_duration_since(p.at).is_some_and(|d| d < CAPTION_DBL_CLICK)
            && (rx - p.rx).abs() <= slop_px
            && (ry - p.ry).abs() <= slop_px
    });
    if is_dbl {
        CaptionPress::ToggleMaximize
    } else {
        CaptionPress::ArmMove
    }
}

/// Which frameless caption button is armed by a left mouse-down, waiting for mouse-up inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionButton {
    Min,
    Max,
    Close,
}

impl CaptionButton {
    pub fn from_hit_id(id: &str) -> Option<Self> {
        match id {
            "btn:min" => Some(Self::Min),
            "btn:max" => Some(Self::Max),
            "btn:close" => Some(Self::Close),
            _ => None,
        }
    }
}

/// Caption press state for one frameless window.
#[derive(Debug, Default)]
pub struct CaptionState {
    last: Option<CaptionClick>,
    pending: Option<PendingCaptionMove>,
    pressed_btn: Option<CaptionButton>,
}

impl CaptionState {
    /// A left press on empty caption space. Returns what to do; a double-click consumes the
    /// pairing so a third quick click starts a fresh sequence instead of toggling back.
    pub fn press(&mut self, now: Instant, rx: i32, ry: i32, slop_px: i32) -> CaptionPress {
        let kind = classify_caption_press(self.last, now, rx, ry, slop_px);
        match kind {
            CaptionPress::ToggleMaximize => {
                self.last = None;
                self.pending = None;
            }
            CaptionPress::ArmMove => {
                self.last = Some(CaptionClick { at: now, rx, ry });
                self.pending = Some(PendingCaptionMove { rx, ry });
            }
        }
        kind
    }

    /// Pointer motion with the button held. Returns the anchor of the move to hand to the
    /// window manager once the threshold is crossed (at most once per press).
    pub fn motion(&mut self, rx: i32, ry: i32, threshold_px: i32) -> Option<PendingCaptionMove> {
        let p = self.pending?;
        if !p.should_start(rx, ry, threshold_px) {
            return None;
        }
        self.pending = None;
        // A real drag is not the first half of a double-click.
        self.last = None;
        Some(p)
    }

    /// Arm a caption button (`min`, `max`, `close`) on mouse-down; it only triggers on mouse-up inside the same button.
    pub fn press_button(&mut self, btn: CaptionButton) {
        self.last = None;
        self.pending = None;
        self.pressed_btn = Some(btn);
    }

    /// Complete a caption button click on mouse-up: returns `Some(btn)` only if the pointer is still on `btn`.
    pub fn release_button(&mut self, released_hit_id: Option<&str>) -> Option<CaptionButton> {
        let armed = self.pressed_btn.take()?;
        let hit = released_hit_id.and_then(CaptionButton::from_hit_id)?;
        (hit == armed).then_some(armed)
    }

    /// Button released (or the press otherwise ended) without a move.
    pub fn release(&mut self) {
        self.pending = None;
    }

    /// Anything else happened (other click, key, focus change): forget the sequence.
    pub fn reset(&mut self) {
        self.last = None;
        self.pending = None;
        self.pressed_btn = None;
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLOP: i32 = 12;
    const THRESH: i32 = 8;

    #[test]
    fn double_click_toggles_maximize() {
        let t0 = Instant::now();
        let mut s = CaptionState::default();
        assert_eq!(s.press(t0, 500, 10, SLOP), CaptionPress::ArmMove);
        s.release();
        assert_eq!(s.press(t0 + Duration::from_millis(200), 502, 11, SLOP), CaptionPress::ToggleMaximize);
        assert!(!s.is_pending(), "a double-click must never also start a move");
    }

    #[test]
    fn double_click_again_restores() {
        // maximize then restore: two full double-clicks in a row both toggle
        let t0 = Instant::now();
        let mut s = CaptionState::default();
        let mut toggles = 0;
        for (ms, x) in [(0u64, 300), (150, 300), (900, 300), (1050, 301)] {
            if s.press(t0 + Duration::from_millis(ms), x, 8, SLOP) == CaptionPress::ToggleMaximize {
                toggles += 1;
            }
            s.release();
        }
        assert_eq!(toggles, 2);
    }

    #[test]
    fn triple_click_does_not_toggle_twice() {
        let t0 = Instant::now();
        let mut s = CaptionState::default();
        let r: Vec<_> = [0u64, 120, 240]
            .iter()
            .map(|&ms| {
                let k = s.press(t0 + Duration::from_millis(ms), 100, 5, SLOP);
                s.release();
                k
            })
            .collect();
        assert_eq!(r, vec![CaptionPress::ArmMove, CaptionPress::ToggleMaximize, CaptionPress::ArmMove]);
    }

    #[test]
    fn slow_second_click_is_not_double() {
        let t0 = Instant::now();
        let mut s = CaptionState::default();
        s.press(t0, 100, 5, SLOP);
        s.release();
        assert_eq!(s.press(t0 + CAPTION_DBL_CLICK + Duration::from_millis(1), 100, 5, SLOP), CaptionPress::ArmMove);
    }

    #[test]
    fn far_second_click_is_not_double() {
        let t0 = Instant::now();
        let mut s = CaptionState::default();
        s.press(t0, 100, 5, SLOP);
        s.release();
        assert_eq!(s.press(t0 + Duration::from_millis(100), 100 + SLOP + 1, 5, SLOP), CaptionPress::ArmMove);
    }

    #[test]
    fn small_jitter_does_not_start_move() {
        let mut s = CaptionState::default();
        s.press(Instant::now(), 400, 10, SLOP);
        assert_eq!(s.motion(403, 12, THRESH), None);
        assert!(s.is_pending());
    }

    #[test]
    fn drag_past_threshold_starts_move_once_from_press_point() {
        let mut s = CaptionState::default();
        s.press(Instant::now(), 400, 10, SLOP);
        assert_eq!(s.motion(400 + THRESH, 10, THRESH), Some(PendingCaptionMove { rx: 400, ry: 10 }));
        assert_eq!(s.motion(450, 30, THRESH), None, "move is handed over only once");
    }

    #[test]
    fn drag_breaks_double_click_pairing() {
        let t0 = Instant::now();
        let mut s = CaptionState::default();
        s.press(t0, 400, 10, SLOP);
        s.motion(400, 10 + THRESH, THRESH);
        s.release();
        assert_eq!(s.press(t0 + Duration::from_millis(100), 400, 10, SLOP), CaptionPress::ArmMove);
    }

    #[test]
    fn release_disarms_move() {
        let mut s = CaptionState::default();
        s.press(Instant::now(), 400, 10, SLOP);
        s.release();
        assert_eq!(s.motion(600, 100, THRESH), None);
    }

    #[test]
    fn reset_forgets_first_click() {
        let t0 = Instant::now();
        let mut s = CaptionState::default();
        s.press(t0, 400, 10, SLOP);
        s.reset();
        assert_eq!(s.press(t0 + Duration::from_millis(50), 400, 10, SLOP), CaptionPress::ArmMove);
    }

    #[test]
    fn caption_buttons_fire_only_on_matching_mouseup() {
        let mut s = CaptionState::default();
        // Press Close, release outside -> cancelled
        s.press_button(CaptionButton::Close);
        assert_eq!(s.release_button(None), None);
        // Press Close, drag onto Max and release -> cancelled
        s.press_button(CaptionButton::Close);
        assert_eq!(s.release_button(Some("btn:max")), None);
        // Press Close, release on Close -> fires once
        s.press_button(CaptionButton::Close);
        assert_eq!(s.release_button(Some("btn:close")), Some(CaptionButton::Close));
        assert_eq!(s.release_button(Some("btn:close")), None);
        // Focus loss resets armed button
        s.press_button(CaptionButton::Min);
        s.reset();
        assert_eq!(s.release_button(Some("btn:min")), None);
    }
}
