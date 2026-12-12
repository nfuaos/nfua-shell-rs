//! Pure geometry: rectangles, frame extents, struts, workareas, ICCCM gravity and size hints.
//!
//! Nothing here talks to the X server, so every rule is unit-tested directly.

use x11rb::protocol::xproto::Gravity;

/// Rectangle in physical root pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(self) -> i32 {
        self.y + self.h
    }

    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }

    /// Area shared with `o` in pixels (0 when disjoint).
    pub fn overlap(self, o: Rect) -> i64 {
        let w = self.right().min(o.right()) - self.x.max(o.x);
        let h = self.bottom().min(o.bottom()) - self.y.max(o.y);
        if w <= 0 || h <= 0 {
            0
        } else {
            i64::from(w) * i64::from(h)
        }
    }
}

impl Rect {
    /// Smallest rectangle around both.
    pub fn union(self, o: Rect) -> Rect {
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        Rect::new(x, y, self.right().max(o.right()) - x, self.bottom().max(o.bottom()) - y)
    }

    /// Common part, `None` when there is none.
    pub fn intersect(self, o: Rect) -> Option<Rect> {
        let (x, y) = (self.x.max(o.x), self.y.max(o.y));
        let r = Rect::new(x, y, self.right().min(o.right()) - x, self.bottom().min(o.bottom()) - y);
        (r.w > 0 && r.h > 0).then_some(r)
    }
}

/// Frame decoration widths around a client window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Extents {
    pub left: i32,
    pub right: i32,
    pub top: i32,
    pub bottom: i32,
}

impl Extents {
    pub const NONE: Self = Self { left: 0, right: 0, top: 0, bottom: 0 };

    /// Outer frame size for a client of `w` x `h`.
    pub fn outer_size(self, w: i32, h: i32) -> (i32, i32) {
        (w + self.left + self.right, h + self.top + self.bottom)
    }

    /// Client size inside an outer frame of `w` x `h` (never below 1x1).
    pub fn inner_size(self, w: i32, h: i32) -> (i32, i32) {
        ((w - self.left - self.right).max(1), (h - self.top - self.bottom).max(1))
    }
}

/// Outer frame origin for a client that asked to sit at `(x, y)` under `gravity` (ICCCM 4.1.2.3).
pub fn frame_origin(x: i32, y: i32, gravity: Gravity, e: Extents) -> (i32, i32) {
    let (dx, dy) = gravity_offset(gravity, e);
    (x - dx, y - dy)
}

/// Inverse of [`frame_origin`]: where an unframed client goes when the frame at `(x, y)` disappears.
pub fn client_origin_without_frame(x: i32, y: i32, gravity: Gravity, e: Extents) -> (i32, i32) {
    let (dx, dy) = gravity_offset(gravity, e);
    (x + dx, y + dy)
}

fn gravity_offset(gravity: Gravity, e: Extents) -> (i32, i32) {
    let (w, h) = (e.left + e.right, e.top + e.bottom);
    match gravity {
        Gravity::NORTH => (w / 2, 0),
        Gravity::NORTH_EAST => (w, 0),
        Gravity::WEST => (0, h / 2),
        Gravity::CENTER => (w / 2, h / 2),
        Gravity::EAST => (w, h / 2),
        Gravity::SOUTH_WEST => (0, h),
        Gravity::SOUTH => (w / 2, h),
        Gravity::SOUTH_EAST => (w, h),
        Gravity::STATIC => (e.left, e.top),
        _ => (0, 0), // NorthWest and unset
    }
}

/// One `_NET_WM_STRUT_PARTIAL` reservation in the 12-cardinal wire order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Strut(pub [i32; 12]);

impl Strut {
    /// Build from a property value: 12 cardinals (partial) or 4 (legacy, full-length edges).
    pub fn from_cardinals(v: &[u32], screen_w: i32, screen_h: i32) -> Option<Self> {
        // X coordinates fit in 16 bits; anything larger is a broken client and must not overflow below.
        let at = |i: usize| i32::try_from(v[i]).unwrap_or(MAX_DIM).min(MAX_DIM);
        let mut s = [0i32; 12];
        match v.len() {
            12.. => (0..12).for_each(|i| s[i] = at(i)),
            4..=11 => {
                (0..4).for_each(|i| s[i] = at(i));
                s[5] = screen_h - 1;
                s[7] = screen_h - 1;
                s[9] = screen_w - 1;
                s[11] = screen_w - 1;
            }
            _ => return None,
        }
        s[..4].iter().any(|&n| n > 0).then_some(Self(s))
    }

    /// Reserved strips as `(edge, rect)` with edge 0=left 1=right 2=top 3=bottom.
    fn strips(self, sw: i32, sh: i32) -> [(usize, Rect); 4] {
        let s = self.0;
        let span = |a: i32, b: i32| (b - a + 1).max(0);
        [
            (0, Rect::new(0, s[4], s[0], span(s[4], s[5]))),
            (1, Rect::new(sw - s[1], s[6], s[1], span(s[6], s[7]))),
            (2, Rect::new(s[8], 0, span(s[8], s[9]), s[2])),
            (3, Rect::new(s[10], sh - s[3], span(s[10], s[11]), s[3])),
        ]
    }
}

/// Shrink `area` by every strut strip that reaches into it.
///
/// Used per monitor for maximize, and with the whole screen for `_NET_WORKAREA`. A strut that
/// would leave less than a quarter of either dimension is ignored, so one broken dock can never
/// make windows vanish.
pub fn workarea(area: Rect, struts: &[Strut], screen_w: i32, screen_h: i32) -> Rect {
    let mut out = area;
    for s in struts {
        let mut next = out;
        for (edge, strip) in s.strips(screen_w, screen_h) {
            if strip.overlap(area) == 0 {
                continue;
            }
            match edge {
                0 => {
                    let x = next.x.max(strip.right());
                    next.w = next.right() - x;
                    next.x = x;
                }
                1 => next.w = next.right().min(strip.x) - next.x,
                2 => {
                    let y = next.y.max(strip.bottom());
                    next.h = next.bottom() - y;
                    next.y = y;
                }
                _ => next.h = next.bottom().min(strip.y) - next.y,
            }
        }
        if next.w >= area.w / 4 && next.h >= area.h / 4 {
            out = next;
        }
    }
    out
}

/// Index of the monitor that shares most area with `r` (nearest by centre when off-screen).
pub fn monitor_for(monitors: &[Rect], r: Rect) -> usize {
    let best = monitors
        .iter()
        .enumerate()
        .max_by_key(|(i, m)| (m.overlap(r), std::cmp::Reverse(*i)));
    if let Some((i, m)) = best {
        if m.overlap(r) > 0 {
            return i;
        }
    }
    let (cx, cy) = (r.x + r.w / 2, r.y + r.h / 2);
    monitors
        .iter()
        .enumerate()
        .min_by_key(|(_, m)| {
            let dx = i64::from(cx - cx.clamp(m.x, m.right()));
            let dy = i64::from(cy - cy.clamp(m.y, m.bottom()));
            dx * dx + dy * dy
        })
        .map_or(0, |(i, _)| i)
}

/// Move `r` so that it sits inside `area`; the top-left corner wins when it does not fit.
pub fn clamp_into(r: Rect, area: Rect) -> Rect {
    Rect {
        x: r.x.min(area.right() - r.w).max(area.x),
        y: r.y.min(area.bottom() - r.h).max(area.y),
        ..r
    }
}

/// `r` moved (never resized) so that [`monitor_for`] gives `m`: as it is when it already does,
/// else pulled into `area` (`m`'s workarea), else centred on `m`. Keeps a fullscreen, maximized or
/// snapped window on its output when its floating size changes.
pub fn pin_to_monitor(monitors: &[Rect], r: Rect, m: usize, area: Rect) -> Rect {
    let Some(&mon) = monitors.get(m) else { return r };
    if monitor_for(monitors, r) == m {
        return r;
    }
    let pulled = clamp_into(r, area);
    if monitor_for(monitors, pulled) == m {
        return pulled;
    }
    Rect { x: mon.x + (mon.w - r.w) / 2, y: mon.y + (mon.h - r.h) / 2, ..r }
}

/// Most spots [`cascade_slot`] tries before giving up.
pub const CASCADE_TRIES: usize = 64;

/// First free spot for a frame that wants to start at `first`: while another frame's top-left
/// (`taken`) lies within `near` px on both axes, step `step` px down-right. A step that would leave
/// `area` wraps back to its top edge, one column further right each time. `first` itself is returned
/// untouched when it is free, and when every spot tried is taken.
pub fn cascade_slot(first: Rect, area: Rect, step: i32, near: i32, taken: &[(i32, i32)]) -> Rect {
    let free = |r: Rect| !taken.iter().any(|&(x, y)| (x - r.x).abs() <= near && (y - r.y).abs() <= near);
    if free(first) {
        return first;
    }
    let step = step.max(1);
    let mut r = clamp_into(first, area);
    let mut wraps = 0;
    for _ in 0..CASCADE_TRIES {
        if free(r) {
            return r;
        }
        let next = Rect { x: r.x + step, y: r.y + step, ..r };
        r = if next.right() <= area.right() && next.bottom() <= area.bottom() {
            next
        } else {
            wraps += 1;
            clamp_into(Rect { x: area.x + wraps * step, y: area.y, ..r }, area)
        };
    }
    first
}

/// Centre a `w` x `h` box on `over`.
pub fn centred(w: i32, h: i32, over: Rect) -> Rect {
    Rect::new(over.x + (over.w - w) / 2, over.y + (over.h - h) / 2, w, h)
}

/// Super+Shift+Left/Right: the monitor `delta` places away from the one holding the centre of
/// `outer`, counted left to right (then top to bottom) and wrapping around. `(from, to)` as indexes
/// into `monitors`; `None` with fewer than two monitors.
pub fn monitor_step(monitors: &[Rect], outer: Rect, delta: i32) -> Option<(usize, usize)> {
    if monitors.len() < 2 {
        return None;
    }
    let mut order: Vec<usize> = (0..monitors.len()).collect();
    order.sort_by_key(|&i| (monitors[i].x, monitors[i].y));
    let (cx, cy) = (outer.x + outer.w / 2, outer.y + outer.h / 2);
    let from = monitors.iter().position(|m| m.contains(cx, cy)).unwrap_or_else(|| monitor_for(monitors, outer));
    let at = order.iter().position(|&i| i == from).unwrap_or(0) as i32;
    let to = order[(at + delta).rem_euclid(order.len() as i32) as usize];
    Some((from, to))
}

/// `r` moved from workarea `from` to workarea `to`, keeping its offset from the workarea corner and
/// its size; shrunk to fit and clamped inside `to` when the destination is smaller.
pub fn transfer_rect(r: Rect, from: Rect, to: Rect) -> Rect {
    let (w, h) = (r.w.min(to.w).max(1), r.h.min(to.h).max(1));
    clamp_into(Rect::new(r.x - from.x + to.x, r.y - from.y + to.y, w, h), to)
}

/// The subset of `WM_NORMAL_HINTS` the WM acts on.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SizeHints {
    pub min: (i32, i32),
    pub max: (i32, i32),
    pub base: (i32, i32),
    pub inc: (i32, i32),
    /// `(min, max)` width/height ratio.
    pub aspect: Option<(f64, f64)>,
    pub gravity: Gravity,
    /// USPosition or PPosition was given.
    pub positioned: bool,
    /// USPosition / USSize: the user chose it (command line), so the WM must not.
    pub user_position: bool,
    pub user_size: bool,
}

/// Largest window dimension the X protocol can express for us.
pub const MAX_DIM: i32 = 32_000;

impl Default for SizeHints {
    fn default() -> Self {
        Self {
            min: (1, 1),
            max: (MAX_DIM, MAX_DIM),
            base: (0, 0),
            inc: (1, 1),
            aspect: None,
            gravity: Gravity::NORTH_WEST,
            positioned: false,
            user_position: false,
            user_size: false,
        }
    }
}

impl SizeHints {
    pub fn resizable(&self) -> bool {
        self.min.0 < self.max.0 || self.min.1 < self.max.1
    }

    /// Nearest allowed client size. `snap_increments` is off for maximized windows.
    pub fn constrain(&self, w: i32, h: i32, snap_increments: bool) -> (i32, i32) {
        let mut w = w.clamp(self.min.0, self.max.0.max(self.min.0));
        let mut h = h.clamp(self.min.1, self.max.1.max(self.min.1));
        if let Some((lo, hi)) = self.aspect {
            let (aw, ah) = (f64::from((w - self.base.0).max(1)), f64::from((h - self.base.1).max(1)));
            if aw / ah > hi {
                w = (ah * hi).round() as i32 + self.base.0;
            } else if aw / ah < lo {
                h = (aw / lo).round() as i32 + self.base.1;
            }
        }
        if snap_increments {
            let snap = |v: i32, base: i32, inc: i32, min: i32| {
                let s = v - (v - base).rem_euclid(inc);
                if s < min { s + inc } else { s }
            };
            w = snap(w, self.base.0, self.inc.0, self.min.0);
            h = snap(h, self.base.1, self.inc.1, self.min.1);
        }
        (w.clamp(1, MAX_DIM), h.clamp(1, MAX_DIM))
    }
}

/// Which edges an interactive resize drags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ResizeEdges {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

impl ResizeEdges {
    pub const fn new(left: bool, right: bool, top: bool, bottom: bool) -> Self {
        Self { left, right, top, bottom }
    }

    /// Decode `_NET_WM_MOVERESIZE` directions 0 (top-left) clockwise to 7 (left).
    pub fn from_net_direction(dir: u32) -> Option<Self> {
        Some(match dir {
            0 => Self::new(true, false, true, false),
            1 => Self::new(false, false, true, false),
            2 => Self::new(false, true, true, false),
            3 => Self::new(false, true, false, false),
            4 => Self::new(false, true, false, true),
            5 => Self::new(false, false, false, true),
            6 => Self::new(true, false, false, true),
            7 => Self::new(true, false, false, false),
            _ => return None,
        })
    }

    /// New client geometry after dragging by `(dx, dy)`, keeping the opposite edges fixed.
    /// `start` holds the frame origin with the client size.
    pub fn apply(self, start: Rect, dx: i32, dy: i32, hints: &SizeHints, min: (i32, i32)) -> Rect {
        let want_w = start.w + if self.right { dx } else if self.left { -dx } else { 0 };
        let want_h = start.h + if self.bottom { dy } else if self.top { -dy } else { 0 };
        let (w, h) = hints.constrain(want_w.max(min.0), want_h.max(min.1), true);
        Rect {
            x: if self.left { start.x + start.w - w } else { start.x },
            y: if self.top { start.y + start.h - h } else { start.y },
            w,
            h,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const E: Extents = Extents { left: 2, right: 2, top: 62, bottom: 2 };
    const FULL: Rect = Rect::new(0, 0, 3840, 2160);

    #[test]
    fn a_held_window_stays_on_the_output_it_is_shown_on() {
        // Two 1920 px monitors side by side. A floating restore rect 500 wide at x=1650 overlaps
        // LEFT by 270 and RIGHT by 230: LEFT. Doubled by a scale change it overlaps RIGHT by 730.
        let mons = [Rect::new(0, 0, 1920, 1080), Rect::new(1920, 0, 1920, 1080)];
        let before = Rect::new(1650, 100, 500, 400);
        assert_eq!(monitor_for(&mons, before), 0);
        let grown = Rect::new(1650, 100, 1000, 800);
        assert_eq!(monitor_for(&mons, grown), 1, "this is how fullscreen used to jump outputs");
        let pinned = pin_to_monitor(&mons, grown, 0, mons[0]);
        assert_eq!(monitor_for(&mons, pinned), 0);
        assert_eq!((pinned.w, pinned.h), (1000, 800), "moved, never resized");
        // Already right: untouched. Larger than the monitor: centred on it, still its output.
        assert_eq!(pin_to_monitor(&mons, before, 0, mons[0]), before);
        let huge = Rect::new(3000, 0, 2500, 1000);
        let p = pin_to_monitor(&mons, huge, 0, mons[0]);
        assert_eq!(monitor_for(&mons, p), 0);
        assert_eq!(pin_to_monitor(&mons, huge, 7, mons[0]), huge, "no such monitor");
    }

    fn bottom_strut(px: u32, x0: u32, x1: u32) -> Strut {
        Strut::from_cardinals(&[0, 0, 0, px, 0, 0, 0, 0, 0, 0, x0, x1], 3840, 2160).unwrap()
    }

    #[test]
    fn gravity_round_trips_for_every_gravity() {
        for g in [
            Gravity::NORTH_WEST, Gravity::NORTH, Gravity::NORTH_EAST, Gravity::WEST, Gravity::CENTER,
            Gravity::EAST, Gravity::SOUTH_WEST, Gravity::SOUTH, Gravity::SOUTH_EAST, Gravity::STATIC,
        ] {
            let (fx, fy) = frame_origin(500, 400, g, E);
            assert_eq!(client_origin_without_frame(fx, fy, g, E), (500, 400), "{g:?}");
        }
        assert_eq!(frame_origin(500, 400, Gravity::NORTH_WEST, E), (500, 400));
        assert_eq!(frame_origin(500, 400, Gravity::STATIC, E), (498, 338));
        assert_eq!(frame_origin(500, 400, Gravity::SOUTH_EAST, E), (496, 336));
    }

    #[test]
    fn bottom_strut_shrinks_workarea() {
        assert_eq!(workarea(FULL, &[bottom_strut(80, 0, 3839)], 3840, 2160), Rect::new(0, 0, 3840, 2080));
    }

    #[test]
    fn struts_on_all_edges_combine_and_overlapping_ones_do_not_add_up() {
        let left = Strut::from_cardinals(&[100, 0, 0, 0], 3840, 2160).unwrap();
        let right = Strut::from_cardinals(&[0, 50, 0, 0], 3840, 2160).unwrap();
        let top = Strut::from_cardinals(&[0, 0, 30, 0], 3840, 2160).unwrap();
        let all = [left, right, top, bottom_strut(80, 0, 3839), bottom_strut(40, 0, 3839)];
        assert_eq!(workarea(FULL, &all, 3840, 2160), Rect::new(100, 30, 3690, 2050));
    }

    #[test]
    fn partial_strut_only_affects_its_own_monitor() {
        let (a, b) = (Rect::new(0, 0, 1920, 1080), Rect::new(1920, 0, 1920, 1080));
        let s = [bottom_strut(40, 0, 1919)];
        // Screen height 1080 for this pair of monitors.
        assert_eq!(workarea(a, &s, 3840, 1080), Rect::new(0, 0, 1920, 1040));
        assert_eq!(workarea(b, &s, 3840, 1080), b);
    }

    #[test]
    fn absurd_strut_is_ignored() {
        assert_eq!(workarea(FULL, &[bottom_strut(2100, 0, 3839)], 3840, 2160), FULL);
        assert_eq!(Strut::from_cardinals(&[0, 0, 0, 0], 10, 10), None);
        assert_eq!(Strut::from_cardinals(&[1, 2], 10, 10), None);
    }

    #[test]
    fn monitor_selection_by_overlap_then_distance() {
        let m = [Rect::new(0, 0, 1920, 1080), Rect::new(1920, 0, 2560, 1440)];
        assert_eq!(monitor_for(&m, Rect::new(100, 100, 400, 400)), 0);
        assert_eq!(monitor_for(&m, Rect::new(1800, 100, 400, 400)), 1);
        assert_eq!(monitor_for(&m, Rect::new(9000, 100, 400, 400)), 1);
        assert_eq!(monitor_for(&m, Rect::new(-900, 100, 400, 400)), 0);
        assert_eq!(monitor_for(&m, m[0]), 0);
    }

    #[test]
    fn size_hints_respect_min_max_increment_and_aspect() {
        let h = SizeHints { min: (100, 50), max: (1000, 800), base: (4, 4), inc: (10, 20), ..Default::default() };
        assert_eq!(h.constrain(10, 10, false), (100, 50));
        assert_eq!(h.constrain(5000, 5000, false), (1000, 800));
        assert_eq!(h.constrain(457, 333, true), (454, 324));
        assert!(h.constrain(100, 50, true).0 >= 100);
        let a = SizeHints { aspect: Some((16.0 / 9.0, 16.0 / 9.0)), ..Default::default() };
        assert_eq!(a.constrain(1600, 400, false), (711, 400));
        assert_eq!(a.constrain(1600, 2000, false), (1600, 900));
        let fixed = SizeHints { min: (300, 200), max: (300, 200), ..Default::default() };
        assert!(!fixed.resizable());
        assert!(h.resizable());
    }

    #[test]
    fn resizing_keeps_the_opposite_edge_fixed() {
        let start = Rect::new(100, 100, 400, 300);
        let h = SizeHints::default();
        let tl = ResizeEdges::from_net_direction(0).unwrap();
        assert_eq!(tl.apply(start, 50, -20, &h, (1, 1)), Rect::new(150, 80, 350, 320));
        let br = ResizeEdges::from_net_direction(4).unwrap();
        assert_eq!(br.apply(start, 50, -20, &h, (1, 1)), Rect::new(100, 100, 450, 280));
        // Shrinking past the minimum pins the dragged edge, not the fixed one.
        let left = ResizeEdges::from_net_direction(7).unwrap();
        assert_eq!(left.apply(start, 900, 0, &h, (200, 1)), Rect::new(300, 100, 200, 300));
        assert_eq!(ResizeEdges::from_net_direction(8), None);
    }

    #[test]
    fn union_and_intersection() {
        let (a, b) = (Rect::new(0, 0, 10, 10), Rect::new(5, -5, 10, 10));
        assert_eq!(a.union(b), Rect::new(0, -5, 15, 15));
        assert_eq!(a.intersect(b), Some(Rect::new(5, 0, 5, 5)));
        assert_eq!(a.intersect(Rect::new(10, 0, 5, 5)), None);
    }

    #[test]
    fn clamp_prefers_top_left_when_too_large() {
        let wa = Rect::new(0, 0, 1000, 800);
        assert_eq!(clamp_into(Rect::new(900, 700, 300, 200), wa), Rect::new(700, 600, 300, 200));
        assert_eq!(clamp_into(Rect::new(-50, -50, 3000, 2000), wa), Rect::new(0, 0, 3000, 2000));
        assert_eq!(centred(200, 100, wa), Rect::new(400, 350, 200, 100));
    }

    // Listed out of order on purpose: the step follows the left-to-right order, not the list.
    const RIGHT: Rect = Rect::new(3840, 0, 1920, 1080);
    const LEFT: Rect = Rect::new(-1920, 0, 1920, 1080);
    const MIDDLE: Rect = Rect::new(0, 0, 3840, 2160);

    #[test]
    fn monitor_step_needs_two_monitors() {
        assert_eq!(monitor_step(&[], Rect::new(0, 0, 10, 10), 1), None);
        assert_eq!(monitor_step(&[MIDDLE], Rect::new(0, 0, 10, 10), 1), None);
        assert_eq!(monitor_step(&[MIDDLE], Rect::new(0, 0, 10, 10), -1), None);
    }

    #[test]
    fn monitor_step_goes_left_to_right_and_wraps() {
        let ms = [RIGHT, LEFT, MIDDLE];
        let on_middle = Rect::new(100, 100, 800, 600);
        assert_eq!(monitor_step(&ms, on_middle, 1), Some((2, 0)));
        assert_eq!(monitor_step(&ms, on_middle, -1), Some((2, 1)));
        let on_right = Rect::new(4000, 100, 800, 600);
        assert_eq!(monitor_step(&ms, on_right, 1), Some((0, 1)), "wraps to the leftmost");
        assert_eq!(monitor_step(&ms, Rect::new(-1000, 0, 400, 300), -1), Some((1, 0)), "wraps to the rightmost");
        // The centre decides, not the larger overlap: mostly on the middle, centre on the right.
        let straddling = Rect::new(3000, 0, 1900, 500);
        assert_eq!(monitor_step(&ms, straddling, -1), Some((0, 2)));
        // Stacked monitors with the same x: top before bottom.
        let (top, bottom) = (Rect::new(0, 0, 1920, 1080), Rect::new(0, 1080, 1920, 1080));
        assert_eq!(monitor_step(&[bottom, top], Rect::new(10, 10, 100, 100), 1), Some((1, 0)));
    }

    #[test]
    fn transfer_keeps_offset_and_size() {
        let (from, to) = (Rect::new(0, 0, 3840, 2100), Rect::new(3840, 0, 3840, 2100));
        let r = Rect::new(200, 150, 1200, 800);
        assert_eq!(transfer_rect(r, from, to), Rect::new(4040, 150, 1200, 800));
        assert_eq!(transfer_rect(transfer_rect(r, from, to), to, from), r, "round trip");
    }

    #[test]
    fn transfer_clamps_and_shrinks_into_a_smaller_workarea() {
        let from = Rect::new(0, 0, 3840, 2100);
        let to = Rect::new(3840, 0, 1920, 1040);
        // Fits in size, but its offset would push it past the edge: clamped inside.
        let r = Rect::new(2000, 1200, 1000, 600);
        assert_eq!(transfer_rect(r, from, to), Rect::new(3840 + 920, 440, 1000, 600));
        // Larger than the destination: shrunk to fit and pinned to the workarea corner.
        let big = Rect::new(100, 100, 3000, 1800);
        assert_eq!(transfer_rect(big, from, to), to);
        let out = transfer_rect(Rect::new(-50, -50, 400, 300), from, to);
        assert!(out.x >= to.x && out.y >= to.y && out.right() <= to.right() && out.bottom() <= to.bottom());
    }

    /// A maximized (or snapped) window's frame is derived from the monitor of its floating geometry,
    /// so carrying the floating geometry carries the maximized frame along to the new workarea.
    #[test]
    fn maximized_window_follows_its_floating_geometry() {
        let ms = [MIDDLE, RIGHT];
        let mut taskbar = [0; 12];
        (taskbar[3], taskbar[10], taskbar[11]) = (60, 0, 3839);
        let struts = [Strut(taskbar)];
        let areas: Vec<Rect> = ms.iter().map(|&m| workarea(m, &struts, 5760, 2160)).collect();
        let float = Rect::new(300, 200, 1600, 1000);
        let maximized_frame = areas[monitor_for(&ms, float)];
        assert_eq!(maximized_frame, areas[0]);
        let (from, to) = monitor_step(&ms, maximized_frame, 1).unwrap();
        assert_eq!((from, to), (0, 1));
        let moved = transfer_rect(float, areas[monitor_for(&ms, float)], areas[to]);
        assert_eq!(monitor_for(&ms, moved), 1);
        assert_eq!(areas[monitor_for(&ms, moved)], areas[1], "re-maximizes on the destination workarea");
        // And back again with the opposite key.
        let (_, back) = monitor_step(&ms, areas[1], -1).unwrap();
        assert_eq!(back, 0);
    }

    #[test]
    fn cascade_slot_keeps_a_free_spot() {
        let area = Rect::new(0, 0, 3840, 2080);
        let r = Rect::new(500, 400, 1000, 700);
        assert_eq!(cascade_slot(r, area, 62, 32, &[]), r);
        assert_eq!(cascade_slot(r, area, 62, 32, &[(600, 400), (500, 500)]), r, "far enough on one axis");
        // Even outside the workarea: a free spot is the caller's business.
        let off = Rect::new(-50, 3000, 100, 100);
        assert_eq!(cascade_slot(off, area, 62, 32, &[]), off);
    }

    #[test]
    fn cascade_slot_steps_down_right_past_near_misses() {
        let area = Rect::new(0, 0, 3840, 2080);
        let r = Rect::new(500, 400, 1000, 700);
        let taken = [(500, 400), (570, 455), (624, 524)];
        assert_eq!(cascade_slot(r, area, 62, 32, &taken), Rect::new(686, 586, 1000, 700));
        // Five windows wanting the same spot all end up apart.
        let mut taken = Vec::new();
        for _ in 0..5 {
            let s = cascade_slot(r, area, 62, 32, &taken);
            assert!(area.x <= s.x && s.right() <= area.right() && area.y <= s.y && s.bottom() <= area.bottom());
            taken.push((s.x, s.y));
        }
        assert_eq!(taken, [(500, 400), (562, 462), (624, 524), (686, 586), (748, 648)]);
    }

    #[test]
    fn cascade_slot_wraps_to_the_top_and_gives_up_cleanly() {
        let area = Rect::new(0, 0, 1000, 800);
        let r = Rect::new(300, 400, 400, 400);
        // (300,400) is taken and one step would cross the bottom: next column at the top.
        assert_eq!(cascade_slot(r, area, 50, 10, &[(300, 400)]), Rect::new(50, 0, 400, 400));
        let mut taken: Vec<(i32, i32)> = Vec::new();
        for _ in 0..20 {
            let s = cascade_slot(r, area, 50, 10, &taken);
            assert!(s.x >= 0 && s.y >= 0 && s.right() <= area.right() && s.bottom() <= area.bottom());
            taken.push((s.x, s.y));
        }
        let mut uniq = taken.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), taken.len(), "no two alike: {taken:?}");
        // A frame as big as the area has nowhere else to go: it stays where it asked to be.
        let full = Rect::new(0, 0, 1000, 800);
        assert_eq!(cascade_slot(full, area, 50, 10, &[(0, 0)]), full);
    }
}

#[cfg(test)]
mod hostile_struts {
    use super::*;

    #[test]
    fn extreme_strut_values_never_overflow() {
        let screen = Rect::new(0, 0, 3840, 2160);
        for v in [0x7fff_ffffu32, u32::MAX, 0x4000_0000] {
            for len in [4usize, 12] {
                let mut raw = vec![v; len];
                raw[0] = 40;
                if let Some(s) = Strut::from_cardinals(&raw, 3840, 2160) {
                    let wa = workarea(screen, &[s], 3840, 2160);
                    assert!(wa.w >= screen.w / 4 && wa.h >= screen.h / 4, "{v:#x}/{len}: {wa:?}");
                }
            }
        }
    }
}
