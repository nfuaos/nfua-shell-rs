//! Pure geometry, resize-zone hit-testing, multi-monitor workarea struts, and tile matching.
//!
//! 1:1 faithful port of `edge-grab.c`'s `zone_at`, `edge_at`, `rect_cut`, per-monitor strut
//! carving, `tile_area`, and vertical-maximize validation.

use nfua_common_rs::xcursor::CursorKind;
use x11rb::protocol::xproto::Window;

use crate::scale::ZoneSizes;

/// Signed device-pixel rectangle.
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

    pub const fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w && py < self.y + self.h
    }
}

/// Resize direction matching `_NET_WM_MOVERESIZE` constants (`0..=7`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Dir {
    TopLeft = 0,
    Top = 1,
    TopRight = 2,
    Right = 3,
    BottomRight = 4,
    Bottom = 5,
    BottomLeft = 6,
    Left = 7,
}

impl Dir {
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    /// Map resize direction to desktop-themed HiDPI Xcursor kind (1 distinct shape per axis).
    pub const fn cursor_kind(self) -> CursorKind {
        match self {
            Dir::TopLeft | Dir::BottomRight => CursorKind::ResizeNWSE,
            Dir::Top | Dir::Bottom => CursorKind::ResizeNS,
            Dir::TopRight | Dir::BottomLeft => CursorKind::ResizeNESW,
            Dir::Left | Dir::Right => CursorKind::ResizeEW,
        }
    }
}

/// `_NET_WM_MOVERESIZE_CANCEL` constant.
pub const MOVERESIZE_CANCEL: u32 = 11;

/// Tracked managed frame geometry & visible (shadow-stripped) rectangle.
#[derive(Debug, Clone, Copy)]
pub struct Frame {
    pub frame: Window,
    pub client: Window,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub csd: bool,
    pub border: i32,
    pub vx: i32,
    pub vy: i32,
    pub vw: i32,
    pub vh: i32,
}

impl Frame {
    /// Compute visible rectangle from frame geometry, `_NET_FRAME_EXTENTS`, and `_GTK_FRAME_EXTENTS`.
    pub fn with_extents(
        frame: Window,
        client: Window,
        rect: Rect,
        net_fe: [i32; 4],
        gtk_ext: [i32; 4],
    ) -> Self {
        let csd = net_fe == [0, 0, 0, 0];
        let g = if csd { gtk_ext } else { [0, 0, 0, 0] };
        let mut vx = rect.x + g[0];
        let mut vy = rect.y + g[2];
        let mut vw = rect.w - g[0] - g[1];
        let mut vh = rect.h - g[2] - g[3];
        if vw < 1 || vh < 1 {
            vx = rect.x;
            vy = rect.y;
            vw = rect.w;
            vh = rect.h;
        }
        Self {
            frame,
            client,
            x: rect.x,
            y: rect.y,
            w: rect.w,
            h: rect.h,
            csd,
            border: net_fe[0],
            vx,
            vy,
            vw,
            vh,
        }
    }
}

/// Which resize zone of `f` contains `(px, py)`, and the exact strip rectangle covering only
/// zone pixels (so the strip never covers window content, tab strips, or title bar below `in_top`).
pub fn zone_at(f: &Frame, px: i32, py: i32, sizes: &ZoneSizes) -> Option<(Dir, Rect)> {
    let (vx, vy, vw, vh) = (f.vx, f.vy, f.vw, f.vh);
    let x1 = vx + vw;
    let y1 = vy + vh;
    let ro = sizes.outside_depth();
    let rt = sizes.in_top.min(vh / 2);
    let c = sizes.corner.min(vw / 2).min(vh / 2).max(rt);

    if !Rect::new(vx - ro, vy - ro, vw + 2 * ro, vh + 2 * ro).contains(px, py) {
        return None;
    }
    let top = py < vy + rt;
    let bottom = py >= y1;
    let left = px < vx;
    let right = px >= x1;
    if !(top || bottom || left || right) {
        return None;
    }
    let nl = px < vx + c;
    let nr = px >= x1 - c;
    let nt = py < vy + c;
    let nb = py >= y1 - c;

    if (top && nl) || (left && nt) {
        let piece = if top {
            Rect::new(vx - ro, vy - ro, c + ro, ro + rt)
        } else {
            Rect::new(vx - ro, vy + rt, ro, c - rt)
        };
        return Some((Dir::TopLeft, piece));
    }
    if (top && nr) || (right && nt) {
        let piece = if top {
            Rect::new(x1 - c, vy - ro, c + ro, ro + rt)
        } else {
            Rect::new(x1, vy + rt, ro, c - rt)
        };
        return Some((Dir::TopRight, piece));
    }
    if (bottom && nl) || (left && nb) {
        let piece = if bottom {
            Rect::new(vx - ro, y1, c + ro, ro)
        } else {
            Rect::new(vx - ro, y1 - c, ro, c)
        };
        return Some((Dir::BottomLeft, piece));
    }
    if (bottom && nr) || (right && nb) {
        let piece = if bottom {
            Rect::new(x1 - c, y1, c + ro, ro)
        } else {
            Rect::new(x1, y1 - c, ro, c)
        };
        return Some((Dir::BottomRight, piece));
    }
    if top {
        return Some((Dir::Top, Rect::new(vx + c, vy - ro, vw - 2 * c, ro + rt)));
    }
    if bottom {
        return Some((Dir::Bottom, Rect::new(vx + c, y1, vw - 2 * c, ro)));
    }
    if left {
        return Some((Dir::Left, Rect::new(vx - ro, vy + c, ro, vh - 2 * c)));
    }
    Some((Dir::Right, Rect::new(x1, vy + c, ro, vh - 2 * c)))
}

/// Top or bottom resize handle of the topmost window at `(px, py)` (zone plus xfwm4's own bottom border).
pub fn edge_at<'a>(
    px: i32,
    py: i32,
    stack: &[Window],
    others: &[Rect],
    frames: &'a [Frame],
    sizes: &ZoneSizes,
) -> Option<(Dir, &'a Frame)> {
    for i in (0..stack.len()).rev() {
        let o = others[i];
        let f = frames.iter().find(|fr| fr.frame == stack[i]);
        let over = o.contains(px, py);
        if let Some(fr) = f {
            if let Some((d, _)) = zone_at(fr, px, py, sizes) {
                return if d == Dir::Top || d == Dir::Bottom {
                    Some((d, fr))
                } else {
                    None
                };
            }
        }
        if over {
            let fr = f?;
            if fr.csd {
                return None;
            }
            if px < fr.x + sizes.corner || px >= fr.x + fr.w - sizes.corner {
                return None;
            }
            if py >= fr.y + fr.h - fr.border {
                return Some((Dir::Bottom, fr));
            }
            return None;
        }
    }
    None
}

/// Intersection of two rectangles; `None` if empty.
pub fn rect_cut(a: Rect, b: Rect) -> Option<Rect> {
    let x1 = a.x.max(b.x);
    let y1 = a.y.max(b.y);
    let x2 = (a.x + a.w).min(b.x + b.w);
    let y2 = (a.y + a.h).min(b.y + b.h);
    if x2 <= x1 || y2 <= y1 {
        None
    } else {
        Some(Rect::new(x1, y1, x2 - x1, y2 - y1))
    }
}

/// Apply one dock's 12-cardinal `_NET_WM_STRUT_PARTIAL` to every monitor's workarea.
///
/// Every strut value is clamped to `0..=0xFFFF` first, so garbage `_NET_WM_STRUT_PARTIAL`
/// values (e.g. `0xFFFFFFFF` cast to `-1`) can never overflow the `i32` rectangle math.
pub fn apply_strut_to_monitors(mon_wa: &mut [Rect], screen_w: i32, screen_h: i32, s: [i32; 12]) {
    let s = s.map(|v| v.clamp(0, 0xFFFF));
    let screen_w = screen_w.clamp(0, 0xFFFF);
    let screen_h = screen_h.clamp(0, 0xFFFF);
    let cuts = [
        Rect::new(0, s[4], s[0], s[5] - s[4] + 1),
        Rect::new(screen_w - s[1], s[6], s[1], s[7] - s[6] + 1),
        Rect::new(s[8], 0, s[9] - s[8] + 1, s[2]),
        Rect::new(s[10], screen_h - s[3], s[11] - s[10] + 1, s[3]),
    ];
    for a in mon_wa.iter_mut() {
        if cuts[0].w > 0 {
            if let Some(o) = rect_cut(cuts[0], *a) {
                a.x += o.w;
                a.w -= o.w;
            }
        }
        if cuts[1].w > 0 {
            if let Some(o) = rect_cut(cuts[1], *a) {
                a.w -= o.w;
            }
        }
        if cuts[2].h > 0 {
            if let Some(o) = rect_cut(cuts[2], *a) {
                a.y += o.h;
                a.h -= o.h;
            }
        }
        if cuts[3].h > 0 {
            if let Some(o) = rect_cut(cuts[3], *a) {
                a.h -= o.h;
            }
        }
    }
}

/// Pick the workarea of the monitor containing `(px, py)` (else nearest by center).
pub fn pick_monitor_workarea(
    px: i32,
    py: i32,
    mons: &[Rect],
    mon_wa: &[Rect],
    net_wa: Rect,
) -> Rect {
    if mons.len() <= 1 {
        return net_wa;
    }
    let mut best = 0usize;
    let mut best_dist: Option<i64> = None;
    for (i, m) in mons.iter().enumerate() {
        if m.contains(px, py) {
            best = i;
            break;
        }
        let dx = i64::from(px) - i64::from(m.x + m.w / 2);
        let dy = i64::from(py) - i64::from(m.y + m.h / 2);
        let d = dx * dx + dy * dy;
        if best_dist.map_or(true, |bd| d < bd) {
            best_dist = Some(d);
            best = i;
        }
    }
    mon_wa.get(best).copied().unwrap_or(net_wa)
}

/// Tile areas matching xfwm4's `clientNewTileSize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TileArea {
    Left = 1,
    Right = 2,
    TopLeft = 3,
    TopRight = 4,
    BottomLeft = 5,
    BottomRight = 6,
}

impl TileArea {
    pub const fn as_str(self) -> &'static str {
        match self {
            TileArea::Left => "left",
            TileArea::Right => "right",
            TileArea::TopLeft => "topleft",
            TileArea::TopRight => "topright",
            TileArea::BottomLeft => "bottomleft",
            TileArea::BottomRight => "bottomright",
        }
    }
}

/// Match a frame rectangle against xfwm4's halves and quarters of `wa`.
pub fn tile_area_in_workarea(r: Rect, wa: Rect) -> Option<TileArea> {
    let hw = wa.w / 2;
    let hh = wa.h / 2;
    let col = if r.x == wa.x && r.w == hw {
        0
    } else if r.x == wa.x + hw && r.w == wa.w - hw {
        1
    } else {
        return None;
    };
    if r.y == wa.y && r.h == wa.h {
        return Some(if col == 0 {
            TileArea::Left
        } else {
            TileArea::Right
        });
    }
    if r.y == wa.y && r.h == hh {
        return Some(if col == 0 {
            TileArea::TopLeft
        } else {
            TileArea::TopRight
        });
    }
    if r.y == wa.y + hh && r.h == wa.h - hh {
        return Some(if col == 0 {
            TileArea::BottomLeft
        } else {
            TileArea::BottomRight
        });
    }
    None
}

/// Validate that a vertical edge drag actually resized the window (height changed and
/// the opposite edge stayed within 24 px, so a title-bar move never triggers vertical maximize).
pub fn is_vertical_resize_valid(
    edge: Dir,
    old_y: i32,
    old_h: i32,
    new_y: i32,
    new_h: i32,
) -> bool {
    if new_h == old_h {
        return false;
    }
    match edge {
        Dir::Top => ((new_y + new_h) - (old_y + old_h)).abs() <= 24,
        Dir::Bottom => (new_y - old_y).abs() <= 24,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_frame() -> Frame {
        Frame::with_extents(
            100,
            101,
            Rect::new(500, 300, 1000, 600),
            [2, 2, 32, 2],
            [0, 0, 0, 0],
        )
    }

    #[test]
    fn test_zone_at_edges_corners_and_interior() {
        let f = sample_frame();
        let sz = ZoneSizes::from_scale(2.0); // frame=13, in_top=13, corner=24

        // Outside right edge (1..13 px outside)
        let (d, r) = zone_at(&f, 1500, 600, &sz).unwrap();
        assert_eq!(d, Dir::Right);
        assert_eq!(r, Rect::new(1500, 324, 13, 552));

        // 13 px outside right (last pixel) vs 14 px outside (none)
        assert!(zone_at(&f, 1512, 600, &sz).is_some());
        assert!(zone_at(&f, 1513, 600, &sz).is_none());

        // Top band: 13 px outside to 12 px inside
        assert_eq!(zone_at(&f, 1000, 287, &sz).unwrap().0, Dir::Top);
        assert_eq!(zone_at(&f, 1000, 312, &sz).unwrap().0, Dir::Top);
        // 13 px inside title bar -> None (title bar move!)
        assert!(zone_at(&f, 1000, 313, &sz).is_none());

        // Corners
        assert_eq!(zone_at(&f, 495, 295, &sz).unwrap().0, Dir::TopLeft);
        assert_eq!(zone_at(&f, 1505, 295, &sz).unwrap().0, Dir::TopRight);
        assert_eq!(zone_at(&f, 495, 905, &sz).unwrap().0, Dir::BottomLeft);
        assert_eq!(zone_at(&f, 1505, 905, &sz).unwrap().0, Dir::BottomRight);
    }

    #[test]
    fn test_csd_visible_edge_subtracts_gtk_extents() {
        let f = Frame::with_extents(
            200,
            201,
            Rect::new(400, 200, 1020, 620),
            [0, 0, 0, 0],
            [10, 10, 10, 10],
        );
        assert!(f.csd);
        assert_eq!((f.vx, f.vy, f.vw, f.vh), (410, 210, 1000, 600));
        let sz = ZoneSizes::from_scale(2.0);
        // Inside the invisible 10 px left shadow is part of the Left resize zone
        assert_eq!(zone_at(&f, 405, 500, &sz).unwrap().0, Dir::Left);
        // Visible interior below top band is NOT in any zone
        assert!(zone_at(&f, 415, 250, &sz).is_none());
    }

    #[test]
    fn test_multimon_struts_and_tile_area() {
        let mons = [Rect::new(0, 0, 2560, 2160), Rect::new(2560, 0, 1280, 1024)];
        let mut mon_wa = mons;
        // Bottom taskbar 92 px on MA only (x 0..2559)
        let strut = [0, 0, 0, 92, 0, 0, 0, 0, 0, 0, 0, 2559];
        apply_strut_to_monitors(&mut mon_wa, 3840, 2160, strut);
        assert_eq!(mon_wa[0], Rect::new(0, 0, 2560, 2068));
        assert_eq!(mon_wa[1], Rect::new(2560, 0, 1280, 1024));

        // MB halves & quarters
        let wa_b = pick_monitor_workarea(2800, 500, &mons, &mon_wa, Rect::new(0, 0, 3840, 2068));
        assert_eq!(wa_b, Rect::new(2560, 0, 1280, 1024));
        assert_eq!(
            tile_area_in_workarea(Rect::new(2560, 0, 640, 1024), wa_b),
            Some(TileArea::Left)
        );
        assert_eq!(
            tile_area_in_workarea(Rect::new(3200, 0, 640, 512), wa_b),
            Some(TileArea::TopRight)
        );
        assert_eq!(
            tile_area_in_workarea(Rect::new(2560, 512, 640, 512), wa_b),
            Some(TileArea::BottomLeft)
        );

        // Whole-screen half (0,0,1920,2068) is NOT a snap on MA
        let wa_a = pick_monitor_workarea(960, 1000, &mons, &mon_wa, Rect::new(0, 0, 3840, 2068));
        assert_eq!(
            tile_area_in_workarea(Rect::new(0, 0, 1920, 2068), wa_a),
            None
        );
        assert_eq!(
            tile_area_in_workarea(Rect::new(0, 0, 1280, 2068), wa_a),
            Some(TileArea::Left)
        );
    }

    #[test]
    fn test_hostile_struts_never_overflow() {
        let mons = [Rect::new(0, 0, 2560, 2160), Rect::new(2560, 0, 1280, 1024)];
        let mut mon_wa = mons;
        // u32::MAX cast to i32 = -1, plus i32 extremes: must not panic (debug overflow checks).
        let strut = [-1, i32::MAX, i32::MIN, -1, i32::MIN, i32::MAX, -1, -1, i32::MAX, i32::MIN, 0, -1];
        apply_strut_to_monitors(&mut mon_wa, 3840, 2160, strut);
        for wa in mon_wa {
            assert!(wa.w >= 0 && wa.h >= 0, "{wa:?}");
        }
        // Empty strut changes nothing.
        let mut mon_wa = mons;
        apply_strut_to_monitors(&mut mon_wa, 3840, 2160, [0; 12]);
        assert_eq!(mon_wa, mons);
    }

    #[test]
    fn test_pick_monitor_workarea_mismatched_lists_fall_back() {
        let mons = [Rect::new(0, 0, 100, 100), Rect::new(100, 0, 100, 100)];
        let net = Rect::new(0, 0, 200, 90);
        // Workarea list shorter than monitor list (stale cache): no index panic.
        assert_eq!(pick_monitor_workarea(150, 50, &mons, &[], net), net);
        assert_eq!(pick_monitor_workarea(150, 50, &mons[..1], &[], net), net);
    }

    #[test]
    fn test_zone_at_tiny_and_degenerate_frames() {
        let sz = ZoneSizes::from_scale(2.0);
        for (w, h) in [(1, 1), (1, 600), (600, 1), (2, 2), (0, 0)] {
            let f = Frame::with_extents(1, 2, Rect::new(100, 100, w, h), [0; 4], [0; 4]);
            for px in 80..130 {
                for py in 80..130 {
                    let _ = zone_at(&f, px, py, &sz);
                }
            }
        }
        // Oversized GTK extents fall back to the full frame instead of negative sizes.
        let f = Frame::with_extents(1, 2, Rect::new(0, 0, 50, 50), [0; 4], [0xFFFF; 4]);
        assert_eq!((f.vw, f.vh), (50, 50));
    }

    #[test]
    fn test_tile_area_zero_workarea() {
        assert_eq!(tile_area_in_workarea(Rect::new(0, 0, 0, 0), Rect::new(0, 0, 0, 0)), Some(TileArea::Left));
        assert_eq!(tile_area_in_workarea(Rect::new(5, 5, 10, 10), Rect::new(0, 0, 0, 0)), None);
    }

    #[test]
    fn test_vertical_resize_validation() {
        // Top edge dragged up: bottom stayed at 900, height grew from 600 to 900
        assert!(is_vertical_resize_valid(Dir::Top, 300, 600, 0, 900));
        // Title bar moved up: height unchanged
        assert!(!is_vertical_resize_valid(Dir::Top, 300, 600, 0, 600));
        // Both edges shifted by 100 px
        assert!(!is_vertical_resize_valid(Dir::Top, 300, 600, 100, 700));
        // Bottom edge dragged down: top stayed at 300
        assert!(is_vertical_resize_valid(Dir::Bottom, 300, 600, 300, 1000));
    }
}
