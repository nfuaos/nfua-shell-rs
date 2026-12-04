//! Small pure decisions behind the Run box's keyboard / mouse navigation and window placement,
//! kept apart from the X11 event loop so each one has a unit test.

use nfua_common_rs::x11::Rect;
use x11rb::protocol::xproto::{NotifyDetail, NotifyMode};

use crate::config_store::FrameExtents;

/// Position of `text` in the history list (exact match), if the box currently shows one of its
/// items. Up / Down then continue from that item instead of starting over at the first one.
pub fn history_index_of(history: &[String], text: &str) -> Option<usize> {
    history.iter().position(|h| h == text)
}

/// Next history item for Up / Down in the closed combo box. `cur` is the item shown now
/// (`None` = the text is not from the history, so either key starts at the newest item).
pub fn cycle_history(len: usize, cur: Option<usize>, down: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match cur {
        None => 0,
        Some(i) if down => (i + 1).min(len - 1),
        Some(i) => i.saturating_sub(1).min(len - 1),
    })
}

/// Top-left corner for a top-level window of client size `w` x `h` centred over a host rect,
/// kept fully inside `area` (the work area) including the window manager's frame.
pub fn centered_in_area(
    host: (i32, i32, i32, i32),
    w: i32,
    h: i32,
    area: Rect,
    frame: FrameExtents,
) -> (i32, i32) {
    let (hx, hy, hw, hh) = host;
    let x = hx + (hw - w) / 2;
    let y = hy + (hh - h) / 2;
    let min_x = area.x + frame.left;
    let min_y = area.y + frame.top;
    let max_x = (area.x + area.width - w - frame.right).max(min_x);
    let max_y = (area.y + area.height - h - frame.bottom).max(min_y);
    (x.clamp(min_x, max_x), y.clamp(min_y, max_y))
}

/// Whether losing keyboard focus should close the open drop-down / suggestion popups.
/// Focus moving to another window closes them; the pointer-only and grab-transition
/// notifications (a key grab, the window manager's own moves) do not.
pub fn focus_out_closes_popups(mode: NotifyMode, detail: NotifyDetail) -> bool {
    let real_move = mode == NotifyMode::NORMAL || mode == NotifyMode::WHILE_GRABBED;
    let leaves_window = detail != NotifyDetail::INFERIOR && detail != NotifyDetail::POINTER;
    real_move && leaves_window
}

/// Theme / smoothing reload check period.
pub const THEME_CHECK_MS: u64 = 250;
/// Caret blink half-period.
pub const CARET_BLINK_MS: u64 = 530;
/// Delay after mapping before the real frame extents are read.
pub const FRAME_SYNC_MS: u64 = 120;
/// Poll period while the Browse... picker thread is running (its result has no fd to wake us).
pub const BROWSE_POLL_MS: u64 = 100;

/// `poll()` timeout for the event loop: sleep until the next timed job is due instead of a
/// fixed tick. X11 events and IPC still wake the loop at once. Each `Option` is the time since
/// that job last ran, `None` when it is inactive. Always 1..=`THEME_CHECK_MS`.
pub fn idle_poll_timeout_ms(
    since_theme: std::time::Duration,
    since_blink: Option<std::time::Duration>,
    since_map_unsynced: Option<std::time::Duration>,
    browse_active: bool,
) -> i32 {
    let left = |period: u64, since: std::time::Duration| {
        period.saturating_sub(u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
    };
    let mut t = left(THEME_CHECK_MS, since_theme);
    if let Some(b) = since_blink {
        t = t.min(left(CARET_BLINK_MS, b));
    }
    if let Some(m) = since_map_unsynced {
        t = t.min(left(FRAME_SYNC_MS, m));
    }
    if browse_active {
        t = t.min(BROWSE_POLL_MS);
    }
    // Never 0 (a busy spin when a deadline has just passed), never more than one theme period.
    t.clamp(1, THEME_CHECK_MS) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn first_down_after_open_moves_past_prefilled_item() {
        // The box opens showing history[0]; the first Down must show history[1].
        let hist = h(&["true", "notepad", "/tmp"]);
        let cur = history_index_of(&hist, "true");
        assert_eq!(cur, Some(0));
        assert_eq!(cycle_history(hist.len(), cur, true), Some(1));
        // Up from the newest stays there.
        assert_eq!(cycle_history(hist.len(), cur, false), Some(0));
    }

    #[test]
    fn cycle_history_bounds_and_free_text() {
        assert_eq!(cycle_history(0, None, true), None);
        assert_eq!(cycle_history(3, None, true), Some(0));
        assert_eq!(cycle_history(3, None, false), Some(0));
        assert_eq!(cycle_history(3, Some(2), true), Some(2));
        assert_eq!(cycle_history(3, Some(1), false), Some(0));
        // A stale index past a shrunk history is pulled back inside it.
        assert_eq!(cycle_history(2, Some(5), false), Some(1));
        assert_eq!(cycle_history(2, Some(5), true), Some(1));
        let hist = h(&["a", "b"]);
        assert_eq!(history_index_of(&hist, "typed by hand"), None);
        assert_eq!(history_index_of(&hist, "b"), Some(1));
    }

    #[test]
    fn error_box_stays_inside_work_area() {
        let area = Rect { x: 0, y: 0, width: 3840, height: 2160 };
        let fe = FrameExtents { left: 2, right: 2, top: 60, bottom: 2 };
        // Run box at the bottom-left corner, error box taller and wider than it (seen on :155:
        // it went 10 px below the screen and 4 px left of it).
        let (x, y) = centered_in_area((24, 1790, 794, 282), 850, 478, area, fe);
        assert!(x >= 2, "x {x}");
        assert!(y + 478 + 2 <= 2160, "y {y}");
        // Run box flush with the top-right corner: the OK button was 24 px off-screen.
        let (x, y) = centered_in_area((3042, 0, 794, 282), 850, 478, area, fe);
        assert!(x + 850 + 2 <= 3840, "x {x}");
        assert!(y >= 60, "y {y}");
        // Plenty of room: stays centred on the Run box.
        let (x, y) = centered_in_area((1000, 800, 794, 282), 850, 252, area, fe);
        assert_eq!((x, y), (1000 + (794 - 850) / 2, 800 + (282 - 252) / 2));
    }

    #[test]
    fn focus_out_rules() {
        assert!(focus_out_closes_popups(NotifyMode::NORMAL, NotifyDetail::NONLINEAR));
        assert!(focus_out_closes_popups(NotifyMode::NORMAL, NotifyDetail::ANCESTOR));
        assert!(focus_out_closes_popups(NotifyMode::WHILE_GRABBED, NotifyDetail::NONLINEAR));
        assert!(!focus_out_closes_popups(NotifyMode::GRAB, NotifyDetail::NONLINEAR));
        assert!(!focus_out_closes_popups(NotifyMode::UNGRAB, NotifyDetail::NONLINEAR));
        assert!(!focus_out_closes_popups(NotifyMode::NORMAL, NotifyDetail::POINTER));
        assert!(!focus_out_closes_popups(NotifyMode::NORMAL, NotifyDetail::INFERIOR));
    }

    #[test]
    fn idle_poll_timeout_sleeps_until_next_job() {
        use std::time::Duration as D;
        // Nothing active: wait a full theme period, not a fixed 50 ms tick.
        assert_eq!(idle_poll_timeout_ms(D::ZERO, None, None, false), 250);
        assert_eq!(idle_poll_timeout_ms(D::from_millis(100), None, None, false), 150);
        // Caret due sooner than the theme check.
        assert_eq!(idle_poll_timeout_ms(D::ZERO, Some(D::from_millis(500)), None, false), 30);
        // Frame sync shortly after map, Browse... picker running.
        assert_eq!(idle_poll_timeout_ms(D::ZERO, None, Some(D::from_millis(20)), false), 100);
        assert_eq!(idle_poll_timeout_ms(D::ZERO, None, None, true), 100);
        // Overdue deadlines never give 0 (busy spin) and huge gaps never overflow.
        assert_eq!(idle_poll_timeout_ms(D::from_secs(9), Some(D::from_secs(9)), None, false), 1);
        assert_eq!(idle_poll_timeout_ms(D::MAX, Some(D::MAX), Some(D::MAX), true), 1);
    }

    #[test]
    fn shared_keysym_decoder_is_ukrainian_only() {
        use nfua_common_rs::xkb::keysym_to_char;
        assert_eq!(keysym_to_char(0x06c1), Some('а'));
        assert_eq!(keysym_to_char(0x06a7), Some('ї'));
        assert_eq!(keysym_to_char(0x06bd), Some('Ґ'));
        assert_eq!(keysym_to_char(0x0061), Some('a'));
        // Letters outside the Ukrainian alphabet are not produced.
        for ks in [0x06a3, 0x06b3, 0x06d9, 0x06dc, 0x06df, 0x06f9, 0x06fc, 0x06ff] {
            assert_eq!(keysym_to_char(ks), None, "keysym {ks:#x}");
        }
        // Control code points / function keysyms are not text.
        assert_eq!(keysym_to_char(0x0100_0007), None);
        assert_eq!(keysym_to_char(0xff0d), None);
    }
}
