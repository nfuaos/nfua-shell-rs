//! Dialog window placement and activation.
//!
//! A portal dialog that maps off-screen, behind its caller, or as a transient of a window that
//! no longer exists leaves the calling app blocked on an answer the user cannot give. Everything
//! here exists so the dialog is always mapped on a real monitor, above its parent, and focused.

use std::collections::VecDeque;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::protocol::xproto::{
    ClientMessageEvent, ConfigureWindowAux, ConnectionExt, EventMask, InputFocus, MapState,
    StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

/// Plain screen rectangle in root-window pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl ScreenRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    fn center(&self) -> (i32, i32) {
        (self.x + self.w / 2, self.y + self.h / 2)
    }

    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }

    fn intersect(&self, o: &ScreenRect) -> Option<ScreenRect> {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = (self.x + self.w).min(o.x + o.w);
        let y1 = (self.y + self.h).min(o.y + o.h);
        (x1 > x0 && y1 > y0).then(|| ScreenRect::new(x0, y0, x1 - x0, y1 - y0))
    }

    fn overlap_area(&self, o: &ScreenRect) -> i64 {
        self.intersect(o).map_or(0, |r| i64::from(r.w) * i64::from(r.h))
    }
}

/// Parse the portal `parent_window` handle. Only `x11:<hex>` names an X window we can use;
/// `wayland:` handles, empty strings, junk and XID 0 give `None`.
pub fn parse_parent_xid(parent_window: &str) -> Option<u32> {
    let hex = parent_window.trim().strip_prefix("x11:")?.trim();
    let hex = hex
        .strip_prefix("0x")
        .or_else(|| hex.strip_prefix("0X"))
        .unwrap_or(hex);
    if hex.is_empty() || hex.len() > 8 {
        return None;
    }
    u32::from_str_radix(hex, 16).ok().filter(|&x| x != 0)
}

/// Where to put the dialog: `(x, y, w, h)` with `w, h >= 1`, fully inside one monitor's usable
/// area. Preference: centred over a live parent window, else a saved position that still lies on
/// a monitor, else centred on the primary monitor.
#[allow(clippy::too_many_arguments)]
pub fn place_dialog(
    want_w: u32,
    want_h: u32,
    min_w: u32,
    min_h: u32,
    saved_pos: Option<(i32, i32)>,
    parent: Option<ScreenRect>,
    monitors: &[ScreenRect],
    workarea: ScreenRect,
) -> (i32, i32, u32, u32) {
    let monitors: Vec<ScreenRect> = monitors.iter().copied().filter(|m| !m.is_empty()).collect();
    let workarea = if workarea.is_empty() {
        monitors
            .first()
            .copied()
            .unwrap_or(ScreenRect::new(0, 0, 1024, 768))
    } else {
        workarea
    };
    let monitors = if monitors.is_empty() { vec![workarea] } else { monitors };

    let want_w = i32::try_from(want_w.max(1)).unwrap_or(i32::MAX);
    let want_h = i32::try_from(want_h.max(1)).unwrap_or(i32::MAX);
    let best_monitor = |r: &ScreenRect| -> Option<ScreenRect> {
        let (cx, cy) = r.center();
        monitors
            .iter()
            .find(|m| m.contains(cx, cy))
            .or_else(|| {
                monitors
                    .iter()
                    .filter(|m| m.overlap_area(r) > 0)
                    .max_by_key(|m| m.overlap_area(r))
            })
            .copied()
    };

    let parent = parent.filter(|p| !p.is_empty());
    let saved = saved_pos.map(|(x, y)| ScreenRect::new(x, y, want_w, want_h));
    // A saved spot only counts when its centre is still on some monitor (layout may have changed).
    let saved = saved.filter(|r| {
        let (cx, cy) = r.center();
        monitors.iter().any(|m| m.contains(cx, cy))
    });

    let (monitor, mut x, mut y) = if let Some(p) = parent.and_then(|p| best_monitor(&p).map(|m| (p, m))) {
        let (pp, m) = p;
        let (cx, cy) = pp.center();
        (m, cx - want_w / 2, cy - want_h / 2)
    } else if let Some(r) = saved {
        (best_monitor(&r).unwrap_or(monitors[0]), r.x, r.y)
    } else {
        let m = monitors[0];
        let (cx, cy) = m.center();
        (m, cx - want_w / 2, cy - want_h / 2)
    };

    // Usable area: that monitor minus panels (workarea is one bounding box on multi-head).
    let usable = monitor.intersect(&workarea).unwrap_or(monitor);
    let min_w = i32::try_from(min_w.max(1)).unwrap_or(1).min(usable.w).max(1);
    let min_h = i32::try_from(min_h.max(1)).unwrap_or(1).min(usable.h).max(1);
    let w = want_w.clamp(min_w, usable.w.max(1));
    let h = want_h.clamp(min_h, usable.h.max(1));
    if parent.is_some() || saved.is_none() {
        // Re-centre with the clamped size so a shrunk window stays centred.
        x += (want_w - w) / 2;
        y += (want_h - h) / 2;
    }
    x = x.clamp(usable.x, usable.x + (usable.w - w).max(0));
    y = y.clamp(usable.y, usable.y + (usable.h - h).max(0));
    (x, y, w as u32, h as u32)
}

/// RandR monitor rectangles (primary first); empty when RandR is unavailable.
pub fn monitors<C: Connection>(conn: &C, root: Window) -> Vec<ScreenRect> {
    let Ok(cookie) = conn.randr_get_monitors(root, true) else {
        return Vec::new();
    };
    let Ok(reply) = cookie.reply() else {
        return Vec::new();
    };
    let mut out: Vec<(bool, ScreenRect)> = reply
        .monitors
        .iter()
        .map(|m| {
            (
                m.primary,
                ScreenRect::new(m.x.into(), m.y.into(), m.width.into(), m.height.into()),
            )
        })
        .filter(|(_, r)| !r.is_empty())
        .collect();
    out.sort_by_key(|(primary, _)| !*primary);
    out.into_iter().map(|(_, r)| r).collect()
}

/// The parent's on-screen rectangle when `xid` is a live, viewable, input-output window;
/// `None` for a destroyed, unmapped or bogus XID (it must then not become `WM_TRANSIENT_FOR`).
pub fn live_parent_rect<C: Connection>(conn: &C, root: Window, xid: u32) -> Option<ScreenRect> {
    let attrs = conn.get_window_attributes(xid).ok()?.reply().ok()?;
    if attrs.map_state != MapState::VIEWABLE || attrs.class == WindowClass::INPUT_ONLY {
        return None;
    }
    let geo = conn.get_geometry(xid).ok()?.reply().ok()?;
    let tr = conn.translate_coordinates(xid, root, 0, 0).ok()?.reply().ok()?;
    let r = ScreenRect::new(tr.dst_x.into(), tr.dst_y.into(), geo.width.into(), geo.height.into());
    (!r.is_empty()).then_some(r)
}

/// After `map_window`: wait (bounded) until the WM has really mapped `win`, keeping every other
/// event for the main loop. Returns whether the window became viewable.
pub fn wait_until_mapped(
    conn: &RustConnection,
    win: Window,
    timeout: Duration,
    keep: &mut VecDeque<Event>,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        loop {
            match conn.poll_for_event() {
                Ok(Some(Event::MapNotify(m))) if m.window == win => return true,
                Ok(Some(ev)) => keep.push_back(ev),
                Ok(None) => break,
                Err(_) => return false,
            }
        }
        let viewable = conn
            .get_window_attributes(win)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|a| a.map_state == MapState::VIEWABLE);
        if viewable {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        let ms = i32::try_from(left.as_millis().min(50)).unwrap_or(50).max(1);
        crate::wake::poll_in(&[conn.stream().as_raw_fd()], ms);
    }
}

/// Raise `win` and ask the WM to activate it as a user-requested (pager-style, source 2)
/// activation, so focus-stealing prevention never leaves the dialog behind its caller.
pub fn raise_and_activate<C: Connection>(
    conn: &C,
    root: Window,
    win: Window,
    parent: Option<Window>,
    viewable: bool,
) {
    let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
    if let Ok(Ok(atom)) = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW").map(|c| c.reply()) {
        let ev = ClientMessageEvent::new(
            32,
            win,
            atom.atom,
            [2, x11rb::CURRENT_TIME, parent.unwrap_or(x11rb::NONE), 0, 0],
        );
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let _ = conn.send_event(false, root, mask, ev);
    }
    if viewable {
        // SetInputFocus on an unviewable window is a BadMatch: only after the map really happened.
        let _ = conn.set_input_focus(InputFocus::PARENT, win, x11rb::CURRENT_TIME);
    }
    let _ = conn.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    const MON_4K: ScreenRect = ScreenRect::new(0, 0, 3840, 2160);
    const WA_4K: ScreenRect = ScreenRect::new(0, 0, 3840, 2100);

    #[test]
    fn parent_handles_parse_only_live_looking_x11_ids() {
        assert_eq!(parse_parent_xid("x11:3a00004"), Some(0x3a00004));
        assert_eq!(parse_parent_xid(" x11:0x1c00007 "), Some(0x1c00007));
        assert_eq!(parse_parent_xid("x11:0"), None);
        assert_eq!(parse_parent_xid("x11:"), None);
        assert_eq!(parse_parent_xid("x11:zz"), None);
        assert_eq!(parse_parent_xid("x11:123456789"), None);
        assert_eq!(parse_parent_xid("wayland:abc"), None);
        assert_eq!(parse_parent_xid(""), None);
    }

    #[test]
    fn dialog_is_centred_over_a_live_parent() {
        let parent = ScreenRect::new(100, 100, 2000, 1400);
        let (x, y, w, h) = place_dialog(1920, 1120, 800, 500, Some((3000, 1500)), Some(parent), &[MON_4K], WA_4K);
        assert_eq!((w, h), (1920, 1120));
        assert_eq!((x + w as i32 / 2, y + h as i32 / 2), (1100, 800));
    }

    #[test]
    fn stale_saved_position_on_a_removed_monitor_is_ignored() {
        // Saved on a right-hand monitor that is gone now
        let (x, y, w, h) = place_dialog(1920, 1120, 800, 500, Some((5000, 300)), None, &[MON_4K], WA_4K);
        assert!(x >= 0 && y >= 0);
        assert!(x + w as i32 <= 3840 && y + h as i32 <= 2100);
        assert_eq!(x, (3840 - 1920) / 2);
    }

    #[test]
    fn saved_position_in_the_gap_of_an_l_shaped_layout_moves_onto_a_monitor() {
        // Two monitors of different heights: the workarea bounding box has a dead corner.
        let left = ScreenRect::new(0, 0, 3840, 2160);
        let right = ScreenRect::new(3840, 0, 1920, 1080);
        let wa = ScreenRect::new(0, 0, 5760, 2160);
        let (x, y, w, h) = place_dialog(960, 560, 400, 300, Some((4300, 1500)), None, &[left, right], wa);
        let r = ScreenRect::new(x, y, w as i32, h as i32);
        assert!(left.intersect(&r) == Some(r) || right.intersect(&r) == Some(r), "{r:?} not on a monitor");
    }

    #[test]
    fn size_is_never_zero_and_never_larger_than_the_monitor() {
        let (_, _, w, h) = place_dialog(0, 0, 0, 0, None, None, &[MON_4K], WA_4K);
        assert!(w >= 1 && h >= 1);
        // A 200% size saved on a 4K screen, reopened on a 1366x768 screen at 100%
        let small = ScreenRect::new(0, 0, 1366, 768);
        let (x, y, w, h) = place_dialog(1920, 1120, 800, 500, Some((900, 500)), None, &[small], ScreenRect::new(0, 0, 1366, 728));
        assert!(w <= 1366 && h <= 728);
        assert!(x >= 0 && y >= 0 && x + w as i32 <= 1366 && y + h as i32 <= 728);
    }

    #[test]
    fn missing_monitor_and_workarea_data_still_gives_a_visible_window() {
        let (x, y, w, h) = place_dialog(960, 560, 400, 300, None, None, &[], ScreenRect::new(0, 0, 0, 0));
        assert!(w >= 1 && h >= 1 && x >= 0 && y >= 0);
    }

    #[test]
    fn parent_on_second_monitor_puts_the_dialog_there() {
        let left = ScreenRect::new(0, 0, 1920, 1080);
        let right = ScreenRect::new(1920, 0, 1920, 1080);
        let parent = ScreenRect::new(2000, 100, 1600, 900);
        let (x, _, w, _) = place_dialog(960, 560, 400, 300, Some((10, 10)), Some(parent), &[left, right], ScreenRect::new(0, 0, 3840, 1040));
        assert!(x >= 1920 && x + w as i32 <= 3840);
    }
}
