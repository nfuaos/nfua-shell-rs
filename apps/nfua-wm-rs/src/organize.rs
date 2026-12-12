//! Power-user window organizing: multi-layout tiling, Snap Assist IPC, glued seam resize,
//! Top-Edge Snap Bar, Maximize-hover / `Super+Z` Layout Flyout, and Shift-Drag Power Zones.
//!
//! All geometry, layout arithmetic, seam solving, and hit-testing are pure and unit-tested
//! without an X server. Overlay windows reuse [`crate::frame::Renderer`] and remain unallocated
//! when hidden (0% idle CPU, 0 idle SHM).

use crate::frame::{self, Palette, Renderer};
use crate::geom::{Extents, Rect, ResizeEdges, SizeHints};
use crate::snap::Zone;
use nfua_common_rs::ipc;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use std::ffi::CString;
use std::mem;
use std::path::Path;
use x11rb::connection::Connection;
use x11rb::protocol::shape::{self, SK, SO};
use x11rb::protocol::xproto::{
    ClipOrdering, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask, Rectangle,
    StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

type Rgb = (u8, u8, u8);

/// Fixed-point denominator for fractional tile bounds (`0..=10_000`).
pub const TILE_SCALE: u16 = 10_000;

/// Fractional rectangle inside a monitor workarea (`0..=10_000` per axis).
///
/// Using integer ten-thousandths guarantees adjacent tiles share exact pixel edges with zero
/// rounding drift, supports arbitrary user-resized split ratios, and converts cleanly to/from
/// classic half/quarter [`Zone`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileRect {
    pub x0: u16,
    pub y0: u16,
    pub x1: u16,
    pub y1: u16,
}

impl TileRect {
    pub const FULL: Self = Self { x0: 0, y0: 0, x1: TILE_SCALE, y1: TILE_SCALE };

    pub const fn new(x0: u16, y0: u16, x1: u16, y1: u16) -> Self {
        Self { x0, y0, x1, y1 }
    }

    pub fn is_valid(self) -> bool {
        self.x0 < self.x1 && self.y0 < self.y1 && self.x1 <= TILE_SCALE && self.y1 <= TILE_SCALE
    }

    /// Bounding-box union of two tiles (used for multi-zone Shift+Ctrl spanning).
    pub fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    pub fn from_zone(z: Zone) -> Self {
        match z {
            Zone::Left => Self::new(0, 0, 5000, 10000),
            Zone::Right => Self::new(5000, 0, 10000, 10000),
            Zone::TopLeft => Self::new(0, 0, 5000, 5000),
            Zone::TopRight => Self::new(5000, 0, 10000, 5000),
            Zone::BottomLeft => Self::new(0, 5000, 5000, 10000),
            Zone::BottomRight => Self::new(5000, 5000, 10000, 10000),
        }
    }

    pub fn to_zone(self) -> Option<Zone> {
        match (self.x0, self.y0, self.x1, self.y1) {
            (0, 0, 5000, 10000) => Some(Zone::Left),
            (5000, 0, 10000, 10000) => Some(Zone::Right),
            (0, 0, 5000, 5000) => Some(Zone::TopLeft),
            (5000, 0, 10000, 5000) => Some(Zone::TopRight),
            (0, 5000, 5000, 10000) => Some(Zone::BottomLeft),
            (5000, 5000, 10000, 10000) => Some(Zone::BottomRight),
            _ => None,
        }
    }

    /// Convert an actual outer rectangle inside `wa` back to a fractional [`TileRect`].
    pub fn from_outer(outer: Rect, wa: Rect, gap: i32) -> Option<Self> {
        if wa.w <= 0 || wa.h <= 0 {
            return None;
        }
        let g = gap.max(0);
        let half_g = g / 2;
        let tol = (g + 4).max(4);
        let left_edge = (outer.x - wa.x).abs() <= tol;
        let right_edge = (wa.right() - outer.right()).abs() <= tol;
        let top_edge = (outer.y - wa.y).abs() <= tol;
        let bottom_edge = (wa.bottom() - outer.bottom()).abs() <= tol;

        let map_x = |px: i32| -> u16 {
            let num = i64::from(px - wa.x) * i64::from(TILE_SCALE);
            ((num + i64::from(wa.w) / 2) / i64::from(wa.w)).clamp(0, i64::from(TILE_SCALE)) as u16
        };
        let map_y = |py: i32| -> u16 {
            let num = i64::from(py - wa.y) * i64::from(TILE_SCALE);
            ((num + i64::from(wa.h) / 2) / i64::from(wa.h)).clamp(0, i64::from(TILE_SCALE)) as u16
        };

        let x0 = if left_edge { 0 } else { map_x(outer.x - half_g) };
        let x1 = if right_edge { TILE_SCALE } else { map_x(outer.right() + (g - half_g)) };
        let y0 = if top_edge { 0 } else { map_y(outer.y - half_g) };
        let y1 = if bottom_edge { TILE_SCALE } else { map_y(outer.bottom() + (g - half_g)) };
        let t = Self { x0, y0, x1, y1 };
        t.is_valid().then_some(t)
    }

    /// Exact pixel rectangle inside `wa` with optional uniform `gap` (physical px, `0` = flush).
    pub fn to_rect(self, wa: Rect, gap: i32) -> Rect {
        let px_x = |u: u16| wa.x + ((i64::from(wa.w) * i64::from(u)) / i64::from(TILE_SCALE)) as i32;
        let px_y = |u: u16| wa.y + ((i64::from(wa.h) * i64::from(u)) / i64::from(TILE_SCALE)) as i32;
        let mut x0 = px_x(self.x0);
        let mut x1 = px_x(self.x1);
        let mut y0 = px_y(self.y0);
        let mut y1 = px_y(self.y1);
        let g = gap.max(0);
        if g > 0 {
            let half = g / 2;
            let other = g - half;
            x0 += if self.x0 == 0 { g } else { half };
            x1 -= if self.x1 == TILE_SCALE { g } else { other };
            y0 += if self.y0 == 0 { g } else { half };
            y1 -= if self.y1 == TILE_SCALE { g } else { other };
        }
        Rect::new(x0, y0, (x1 - x0).max(1), (y1 - y0).max(1))
    }

    /// Like [`Self::to_rect`], honoring client minimum size hints while keeping anchored edges fixed.
    pub fn fit(self, wa: Rect, gap: i32, hints: &SizeHints, e: Extents) -> Rect {
        let r = self.to_rect(wa, gap);
        let (min_w, min_h) = e.outer_size(hints.min.0, hints.min.1);
        let w = r.w.max(min_w.min(wa.w));
        let h = r.h.max(min_h.min(wa.h));
        let x = if self.x1 == TILE_SCALE && self.x0 > 0 {
            (r.right() - w).max(wa.x)
        } else {
            r.x.min((wa.right() - w).max(wa.x))
        };
        let y = if self.y1 == TILE_SCALE && self.y0 > 0 {
            (r.bottom() - h).max(wa.y)
        } else {
            r.y.min((wa.bottom() - h).max(wa.y))
        };
        Rect::new(x, y, w, h)
    }
}

/// Curated window-organizing layouts available in the Snap Bar, Layout Flyout, and Power Zones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayoutId {
    /// 50 / 50 left-right split.
    Split50,
    /// 67 / 33 wide main + side column.
    Focus67,
    /// 33 / 67 side column + wide main.
    Focus33,
    /// 33 / 33 / 33 equal three columns.
    ThreeCol,
    /// 25 / 50 / 25 priority center + twin sidebars (ideal for 4K / ultrawide).
    PriorityCenter,
    /// 50% left main + two stacked right quarters.
    MainTwoStack,
    /// 2x2 four equal quarters.
    Quad2x2,
    /// 3x2 six-zone power grid.
    Grid2x3,
    /// 50 / 50 top-bottom horizontal split.
    TopBottom,
}

const SLOTS_SPLIT_50: &[TileRect] = &[
    TileRect::new(0, 0, 5000, 10000),
    TileRect::new(5000, 0, 10000, 10000),
];
const SLOTS_FOCUS_67: &[TileRect] = &[
    TileRect::new(0, 0, 6667, 10000),
    TileRect::new(6667, 0, 10000, 10000),
];
const SLOTS_FOCUS_33: &[TileRect] = &[
    TileRect::new(0, 0, 3333, 10000),
    TileRect::new(3333, 0, 10000, 10000),
];
const SLOTS_THREE_COL: &[TileRect] = &[
    TileRect::new(0, 0, 3333, 10000),
    TileRect::new(3333, 0, 6667, 10000),
    TileRect::new(6667, 0, 10000, 10000),
];
const SLOTS_PRIORITY_CENTER: &[TileRect] = &[
    TileRect::new(0, 0, 2500, 10000),
    TileRect::new(2500, 0, 7500, 10000),
    TileRect::new(7500, 0, 10000, 10000),
];
const SLOTS_MAIN_TWO_STACK: &[TileRect] = &[
    TileRect::new(0, 0, 5000, 10000),
    TileRect::new(5000, 0, 10000, 5000),
    TileRect::new(5000, 5000, 10000, 10000),
];
const SLOTS_QUAD_2X2: &[TileRect] = &[
    TileRect::new(0, 0, 5000, 5000),
    TileRect::new(5000, 0, 10000, 5000),
    TileRect::new(0, 5000, 5000, 10000),
    TileRect::new(5000, 5000, 10000, 10000),
];
const SLOTS_GRID_2X3: &[TileRect] = &[
    TileRect::new(0, 0, 3333, 5000),
    TileRect::new(3333, 0, 6667, 5000),
    TileRect::new(6667, 0, 10000, 5000),
    TileRect::new(0, 5000, 3333, 10000),
    TileRect::new(3333, 5000, 6667, 10000),
    TileRect::new(6667, 5000, 10000, 10000),
];
const SLOTS_TOP_BOTTOM: &[TileRect] = &[
    TileRect::new(0, 0, 10000, 5000),
    TileRect::new(0, 5000, 10000, 10000),
];

impl LayoutId {
    /// The 6 flagship layouts shown in the Top Snap Bar and Maximize-hover / `Super+Z` Flyout.
    pub const FEATURED: [Self; 6] = [
        Self::Split50,
        Self::Focus67,
        Self::ThreeCol,
        Self::PriorityCenter,
        Self::MainTwoStack,
        Self::Quad2x2,
    ];

    /// All preset names accepted by `wm/config.json`'s `zone_preset` key.
    pub const PRESET_NAMES: &'static [&'static str] = &[
        "split_50",
        "focus_67",
        "focus_33",
        "three_col",
        "priority_center",
        "main_two",
        "quad_2x2",
        "grid_2x3",
        "top_bottom",
    ];

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "split_50" | "50_50" => Some(Self::Split50),
            "focus_67" | "67_33" => Some(Self::Focus67),
            "focus_33" | "33_67" => Some(Self::Focus33),
            "three_col" | "3col" => Some(Self::ThreeCol),
            "priority_center" | "priority" | "25_50_25" => Some(Self::PriorityCenter),
            "main_two" | "main_two_stack" => Some(Self::MainTwoStack),
            "quad_2x2" | "quad" => Some(Self::Quad2x2),
            "grid_2x3" | "six_grid" => Some(Self::Grid2x3),
            "top_bottom" | "stack" => Some(Self::TopBottom),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Split50 => "split_50",
            Self::Focus67 => "focus_67",
            Self::Focus33 => "focus_33",
            Self::ThreeCol => "three_col",
            Self::PriorityCenter => "priority_center",
            Self::MainTwoStack => "main_two",
            Self::Quad2x2 => "quad_2x2",
            Self::Grid2x3 => "grid_2x3",
            Self::TopBottom => "top_bottom",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Split50 => "50 / 50",
            Self::Focus67 => "67 / 33",
            Self::Focus33 => "33 / 67",
            Self::ThreeCol => nfua_common_rs::i18n::tr("3 Columns"),
            Self::PriorityCenter => "25 / 50 / 25",
            Self::MainTwoStack => nfua_common_rs::i18n::tr("Main + 2"),
            Self::Quad2x2 => nfua_common_rs::i18n::tr("2 x 2 Grid"),
            Self::Grid2x3 => nfua_common_rs::i18n::tr("3 x 2 Grid"),
            Self::TopBottom => nfua_common_rs::i18n::tr("Top / Bottom"),
        }
    }

    pub fn code(self) -> u32 {
        match self {
            Self::Split50 => 1,
            Self::Focus67 => 2,
            Self::Focus33 => 3,
            Self::ThreeCol => 4,
            Self::PriorityCenter => 5,
            Self::MainTwoStack => 6,
            Self::Quad2x2 => 7,
            Self::Grid2x3 => 8,
            Self::TopBottom => 9,
        }
    }

    pub fn from_code(code: u32) -> Option<Self> {
        match code {
            1 => Some(Self::Split50),
            2 => Some(Self::Focus67),
            3 => Some(Self::Focus33),
            4 => Some(Self::ThreeCol),
            5 => Some(Self::PriorityCenter),
            6 => Some(Self::MainTwoStack),
            7 => Some(Self::Quad2x2),
            8 => Some(Self::Grid2x3),
            9 => Some(Self::TopBottom),
            _ => None,
        }
    }

    pub fn slots(self) -> &'static [TileRect] {
        match self {
            Self::Split50 => SLOTS_SPLIT_50,
            Self::Focus67 => SLOTS_FOCUS_67,
            Self::Focus33 => SLOTS_FOCUS_33,
            Self::ThreeCol => SLOTS_THREE_COL,
            Self::PriorityCenter => SLOTS_PRIORITY_CENTER,
            Self::MainTwoStack => SLOTS_MAIN_TWO_STACK,
            Self::Quad2x2 => SLOTS_QUAD_2X2,
            Self::Grid2x3 => SLOTS_GRID_2X3,
            Self::TopBottom => SLOTS_TOP_BOTTOM,
        }
    }
}

/// A window's active tiled placement (fractional tile + optional layout origin for Snap Assist).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TilePlacement {
    pub tile: TileRect,
    pub layout: Option<LayoutId>,
    pub slot: Option<usize>,
}

impl TilePlacement {
    pub fn from_zone(z: Zone) -> Self {
        let (layout, slot) = match z {
            Zone::Left => (LayoutId::Split50, 0),
            Zone::Right => (LayoutId::Split50, 1),
            Zone::TopLeft => (LayoutId::Quad2x2, 0),
            Zone::TopRight => (LayoutId::Quad2x2, 1),
            Zone::BottomLeft => (LayoutId::Quad2x2, 2),
            Zone::BottomRight => (LayoutId::Quad2x2, 3),
        };
        Self { tile: TileRect::from_zone(z), layout: Some(layout), slot: Some(slot) }
    }

    pub fn from_layout(layout: LayoutId, slot: usize) -> Option<Self> {
        let tile = *layout.slots().get(slot)?;
        Some(Self { tile, layout: Some(layout), slot: Some(slot) })
    }

    pub fn custom(tile: TileRect, layout: Option<LayoutId>) -> Self {
        Self { tile, layout, slot: None }
    }
}

// -------------------------------------------------------------------------------------------------
// Snap Assist: next unoccupied slot computation + non-blocking Unix IPC to nfua-alttab
// -------------------------------------------------------------------------------------------------

/// True if `candidate` overlaps significantly with an already-occupied visible window frame.
fn slot_occupied(candidate: Rect, occupied: &[Rect]) -> bool {
    let area = i64::from(candidate.w.max(1)) * i64::from(candidate.h.max(1));
    occupied.iter().any(|&o| {
        let x0 = candidate.x.max(o.x);
        let y0 = candidate.y.max(o.y);
        let x1 = candidate.right().min(o.right());
        let y1 = candidate.bottom().min(o.bottom());
        if x1 <= x0 || y1 <= y0 {
            return false;
        }
        let inter = i64::from(x1 - x0) * i64::from(y1 - y0);
        // Same tile (or a half covering a quarter / quarter filling most of a half).
        let o_area = i64::from(o.w.max(1)) * i64::from(o.h.max(1));
        inter * 100 >= area * 60 || (inter * 100 >= o_area * 80 && o_area * 100 >= area * 40)
    })
}

/// Choose the best open neighbor slot to offer via Snap Assist right after placing `placed`.
///
/// For classic quarters (`TopLeft`, `TopRight`, `BottomLeft`, `BottomRight`), this prefers the
/// opposite full half if completely open, falling back to the vertical sibling quarter, matching
/// familiar split-screen muscle memory. For multi-column / custom layouts, it offers the next
/// open slot in reading order (wrapping around).
pub fn next_free_slot(
    placed: TilePlacement,
    wa: Rect,
    gap: i32,
    occupied: &[Rect],
) -> Option<(TileRect, Rect, Option<LayoutId>, Option<usize>)> {
    if let Some(zone) = placed.tile.to_zone() {
        match zone {
            Zone::Left => {
                let t = TileRect::from_zone(Zone::Right);
                let r = t.to_rect(wa, gap);
                return (!slot_occupied(r, occupied)).then_some((t, r, Some(LayoutId::Split50), Some(1)));
            }
            Zone::Right => {
                let t = TileRect::from_zone(Zone::Left);
                let r = t.to_rect(wa, gap);
                return (!slot_occupied(r, occupied)).then_some((t, r, Some(LayoutId::Split50), Some(0)));
            }
            Zone::TopLeft | Zone::BottomLeft | Zone::TopRight | Zone::BottomRight => {
                let on_left = matches!(zone, Zone::TopLeft | Zone::BottomLeft);
                let opp_half = if on_left { Zone::Right } else { Zone::Left };
                let opp_tile = TileRect::from_zone(opp_half);
                let opp_rect = opp_tile.to_rect(wa, gap);
                if !slot_occupied(opp_rect, occupied) {
                    return Some((opp_tile, opp_rect, Some(LayoutId::Split50), Some(if on_left { 1 } else { 0 })));
                }
                let vert_sib = match zone {
                    Zone::TopLeft => Zone::BottomLeft,
                    Zone::BottomLeft => Zone::TopLeft,
                    Zone::TopRight => Zone::BottomRight,
                    Zone::BottomRight => Zone::TopRight,
                    _ => unreachable!(),
                };
                let vt = TileRect::from_zone(vert_sib);
                let vr = vt.to_rect(wa, gap);
                if !slot_occupied(vr, occupied) {
                    let sidx = match vert_sib {
                        Zone::TopLeft => 0,
                        Zone::TopRight => 1,
                        Zone::BottomLeft => 2,
                        Zone::BottomRight => 3,
                        _ => 0,
                    };
                    return Some((vt, vr, Some(LayoutId::Quad2x2), Some(sidx)));
                }
                // Check remaining quad slots.
                for (idx, &t) in LayoutId::Quad2x2.slots().iter().enumerate() {
                    if t == placed.tile {
                        continue;
                    }
                    let r = t.to_rect(wa, gap);
                    if !slot_occupied(r, occupied) {
                        return Some((t, r, Some(LayoutId::Quad2x2), Some(idx)));
                    }
                }
                return None;
            }
        }
    }

    if let Some(layout) = placed.layout {
        let slots = layout.slots();
        let n = slots.len();
        let start = placed.slot.map_or(0, |s| (s + 1) % n);
        for offset in 0..n {
            let idx = (start + offset) % n;
            let t = slots[idx];
            // Skip any slot contained in or identical to the placed span.
            if t.x0 >= placed.tile.x0 && t.x1 <= placed.tile.x1 && t.y0 >= placed.tile.y0 && t.y1 <= placed.tile.y1 {
                continue;
            }
            let r = t.to_rect(wa, gap);
            if !slot_occupied(r, occupied) {
                return Some((t, r, Some(layout), Some(idx)));
            }
        }
        return None;
    }

    // Custom full-height left/right ratio: offer the remaining horizontal complement if wide enough.
    if placed.tile.y0 == 0 && placed.tile.y1 == TILE_SCALE {
        let comp = if placed.tile.x0 == 0 && placed.tile.x1 <= 8500 {
            Some(TileRect::new(placed.tile.x1, 0, TILE_SCALE, TILE_SCALE))
        } else if placed.tile.x1 == TILE_SCALE && placed.tile.x0 >= 1500 {
            Some(TileRect::new(0, 0, placed.tile.x0, TILE_SCALE))
        } else {
            None
        };
        if let Some(t) = comp {
            let r = t.to_rect(wa, gap);
            if !slot_occupied(r, occupied) {
                return Some((t, r, None, None));
            }
        }
    }
    None
}

/// Default Unix socket path for `nfua-alttab` on the current `$DISPLAY`.
pub fn alttab_socket_path() -> String {
    if let Ok(p) = std::env::var("NFUA_SNAP_ASSIST_SOCKET") {
        if !p.is_empty() {
            return p;
        }
    }
    let disp = ipc::display_id(None);
    let rt = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/tmp".to_string());
    format!("{rt}/nfua-alttab:{disp}.sock")
}

/// Format the Snap Assist IPC message sent to `nfua-alttab`.
pub fn format_snap_rect_line(
    win: Window,
    free: Rect,
    tile: TileRect,
    layout: Option<LayoutId>,
    slot: Option<usize>,
) -> String {
    let lcode = layout.map_or(0, LayoutId::code);
    let scode = slot.map_or(255, |s| s.min(254));
    format!(
        "snap_rect {} {} {} {} {} {} {} {} {} {} {}\n",
        win, free.x, free.y, free.w, free.h, tile.x0, tile.y0, tile.x1, tile.y1, lcode, scode
    )
}

/// Notify `nfua-alttab` non-blockingly to open Snap Assist inside `free`. Never blocks the WM.
pub fn notify_snap_assist(
    win: Window,
    free: Rect,
    tile: TileRect,
    layout: Option<LayoutId>,
    slot: Option<usize>,
) -> bool {
    let sock = alttab_socket_path();
    let line = format_snap_rect_line(win, free, tile, layout, slot);
    send_unix_nonblock(&sock, line.as_bytes())
}

/// Non-blocking `AF_UNIX` connect + send, with `/proc/self/fd` fallback for long test paths.
pub fn send_unix_nonblock(sock_path: &str, payload: &[u8]) -> bool {
    if sock_path.is_empty() {
        return false;
    }
    unsafe {
        let fd = libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        );
        if fd < 0 {
            return false;
        }
        let mut sa: libc::sockaddr_un = mem::zeroed();
        sa.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let max_len = sa.sun_path.len();

        let mut dfd: libc::c_int = -1;
        let target: Vec<u8> = if sock_path.len() < max_len {
            sock_path.as_bytes().to_vec()
        } else {
            let p = Path::new(sock_path);
            let (Some(parent), Some(file)) = (
                p.parent().and_then(|d| d.to_str()),
                p.file_name().and_then(|f| f.to_str()),
            ) else {
                libc::close(fd);
                return false;
            };
            let Ok(c_dir) = CString::new(parent) else {
                libc::close(fd);
                return false;
            };
            dfd = libc::open(c_dir.as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
            if dfd < 0 {
                libc::close(fd);
                return false;
            }
            let short = format!("/proc/self/fd/{dfd}/{file}");
            if short.len() >= max_len {
                libc::close(dfd);
                libc::close(fd);
                return false;
            }
            short.into_bytes()
        };
        for (i, &b) in target.iter().enumerate() {
            sa.sun_path[i] = b as libc::c_char;
        }
        sa.sun_path[target.len()] = 0;

        let rc = libc::connect(
            fd,
            (&sa as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
            mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        );
        if dfd >= 0 {
            libc::close(dfd);
        }
        let ok = rc == 0;
        if ok {
            let _ = libc::send(
                fd,
                payload.as_ptr().cast::<libc::c_void>(),
                payload.len(),
                libc::MSG_NOSIGNAL,
            );
            let _ = libc::shutdown(fd, libc::SHUT_WR);
        }
        libc::close(fd);
        ok
    }
}

// -------------------------------------------------------------------------------------------------
// Glued Seam Resize (simultaneous resize of adjacent snapped / tiled windows)
// -------------------------------------------------------------------------------------------------

/// A neighboring window whose edge is glued to the actively resized edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GluedPartner {
    pub win: Window,
    pub origin_outer: Rect,
    pub min_outer: (i32, i32),
    /// Which edge of THIS partner moves opposite to the primary dragged edge.
    pub edges: ResizeEdges,
    pub was_snapped: bool,
}

/// Candidate window info passed into [`find_glued_partners`].
#[derive(Debug, Clone, Copy)]
pub struct SeamCandidate {
    pub win: Window,
    pub outer: Rect,
    pub min_outer: (i32, i32),
    pub snapped: bool,
}

/// True when intervals `[a0, a1)` and `[b0, b1)` overlap by at least `min_px`.
fn span_overlaps(a0: i32, a1: i32, b0: i32, b1: i32, min_px: i32) -> bool {
    a1.min(b1) - a0.max(b0) >= min_px
}

/// Find every visible adjacent window glued along the dragged edge(s) of `primary`.
///
/// Only activates when `primary_snapped` is true (or when both windows are snapped tiles) so
/// normal floating-window resizes never unexpectedly move unrelated background windows.
pub fn find_glued_partners(
    primary_win: Window,
    primary_outer: Rect,
    primary_snapped: bool,
    drag_edges: ResizeEdges,
    candidates: &[SeamCandidate],
    gap_px: i32,
) -> Vec<GluedPartner> {
    if !primary_snapped {
        return Vec::new();
    }
    let tol = gap_px.max(0) + 6;
    let mut out = Vec::new();
    for c in candidates {
        if c.win == primary_win || !c.snapped {
            continue;
        }
        let mut pe = ResizeEdges::new(false, false, false, false);
        if drag_edges.right
            && (c.outer.x - primary_outer.right()).abs() <= tol
            && span_overlaps(primary_outer.y, primary_outer.bottom(), c.outer.y, c.outer.bottom(), 24)
        {
            pe.left = true;
        }
        if drag_edges.left
            && (primary_outer.x - c.outer.right()).abs() <= tol
            && span_overlaps(primary_outer.y, primary_outer.bottom(), c.outer.y, c.outer.bottom(), 24)
        {
            pe.right = true;
        }
        if drag_edges.bottom
            && (c.outer.y - primary_outer.bottom()).abs() <= tol
            && span_overlaps(primary_outer.x, primary_outer.right(), c.outer.x, c.outer.right(), 24)
        {
            pe.top = true;
        }
        if drag_edges.top
            && (primary_outer.y - c.outer.bottom()).abs() <= tol
            && span_overlaps(primary_outer.x, primary_outer.right(), c.outer.x, c.outer.right(), 24)
        {
            pe.bottom = true;
        }
        if pe.left || pe.right || pe.top || pe.bottom {
            out.push(GluedPartner {
                win: c.win,
                origin_outer: c.outer,
                min_outer: c.min_outer,
                edges: pe,
                was_snapped: c.snapped,
            });
        }
    }
    out
}

/// Clamp `(dx, dy)` jointly across `primary` and all `partners` so every window respects its
/// minimum size and the monitor workarea, then return the resulting outer rectangles.
pub fn solve_glued_resize(
    primary_origin: Rect,
    primary_min: (i32, i32),
    drag_edges: ResizeEdges,
    dx: i32,
    dy: i32,
    partners: &[GluedPartner],
    wa: Rect,
) -> (Rect, Vec<(Window, Rect)>) {
    let mut min_dx = i32::MIN / 4;
    let mut max_dx = i32::MAX / 4;
    let mut min_dy = i32::MIN / 4;
    let mut max_dy = i32::MAX / 4;

    if drag_edges.right {
        min_dx = min_dx.max(primary_min.0 - primary_origin.w);
        max_dx = max_dx.min(wa.right() - primary_origin.right());
        for p in partners.iter().filter(|p| p.edges.left) {
            max_dx = max_dx.min(p.origin_outer.w - p.min_outer.0);
        }
    } else if drag_edges.left {
        min_dx = min_dx.max(wa.x - primary_origin.x);
        max_dx = max_dx.min(primary_origin.w - primary_min.0);
        for p in partners.iter().filter(|p| p.edges.right) {
            min_dx = min_dx.max(p.min_outer.0 - p.origin_outer.w);
        }
    }

    if drag_edges.bottom {
        min_dy = min_dy.max(primary_min.1 - primary_origin.h);
        max_dy = max_dy.min(wa.bottom() - primary_origin.bottom());
        for p in partners.iter().filter(|p| p.edges.top) {
            max_dy = max_dy.min(p.origin_outer.h - p.min_outer.1);
        }
    } else if drag_edges.top {
        min_dy = min_dy.max(wa.y - primary_origin.y);
        max_dy = max_dy.min(primary_origin.h - primary_min.1);
        for p in partners.iter().filter(|p| p.edges.bottom) {
            min_dy = min_dy.max(p.min_outer.1 - p.origin_outer.h);
        }
    }

    let cdx = if min_dx <= max_dx { dx.clamp(min_dx, max_dx) } else { 0 };
    let cdy = if min_dy <= max_dy { dy.clamp(min_dy, max_dy) } else { 0 };

    let apply_outer = |orig: Rect, e: ResizeEdges, rx: i32, ry: i32| -> Rect {
        let mut r = orig;
        if e.left {
            r.x += rx;
            r.w -= rx;
        }
        if e.right {
            r.w += rx;
        }
        if e.top {
            r.y += ry;
            r.h -= ry;
        }
        if e.bottom {
            r.h += ry;
        }
        r
    };

    let primary_next = apply_outer(primary_origin, drag_edges, cdx, cdy);
    let partner_rects = partners
        .iter()
        .map(|p| (p.win, apply_outer(p.origin_outer, p.edges, cdx, cdy)))
        .collect();
    (primary_next, partner_rects)
}

// -------------------------------------------------------------------------------------------------
// Shared overlay geometry & drawing helpers
// -------------------------------------------------------------------------------------------------

/// Hit box for one miniature slot inside a layout card (in overlay-local physical px).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotHit {
    pub layout: LayoutId,
    pub slot: usize,
    pub rect: Rect,
}

#[derive(Debug, Clone)]
pub struct CardGridGeom {
    pub bounds: Rect,
    pub cards: Vec<(LayoutId, Rect)>,
    pub slots: Vec<SlotHit>,
}

/// Compute crisp physical pixel geometry for the Top-Edge Snap Bar (1 row x 6 cards).
pub fn top_bar_geometry(monitor: Rect, scale: f32) -> CardGridGeom {
    let px = |l: f32| ((l * scale).round() as i32).max(1);
    let pad = px(12.0);
    let card_w = px(92.0);
    let card_h = px(54.0);
    let label_h = px(18.0);
    let card_gap = px(10.0);
    let n = LayoutId::FEATURED.len() as i32;
    let total_w = (pad * 2 + n * card_w + (n - 1) * card_gap).min(monitor.w - px(24.0));
    let total_h = pad * 2 + card_h + label_h;
    let bx = monitor.x + (monitor.w - total_w) / 2;
    let by = monitor.y + px(4.0);
    let bounds = Rect::new(bx, by, total_w, total_h);

    let inner_w = total_w - pad * 2;
    let cw = (inner_w - (n - 1) * card_gap) / n;
    let slot_gap = px(3.0);
    let mut cards = Vec::with_capacity(n as usize);
    let mut slots = Vec::new();
    for (i, &layout) in LayoutId::FEATURED.iter().enumerate() {
        let cx = pad + (i as i32) * (cw + card_gap);
        let cy = pad;
        let card_rect = Rect::new(cx, cy, cw, card_h);
        cards.push((layout, card_rect));
        for (si, &tile) in layout.slots().iter().enumerate() {
            let sr = tile.to_rect(card_rect, slot_gap);
            slots.push(SlotHit { layout, slot: si, rect: sr });
        }
    }
    CardGridGeom { bounds, cards, slots }
}

/// True when the pointer enters the top-center trigger strip that reveals the Top Snap Bar.
pub fn top_bar_trigger(x: i32, y: i32, monitor: Rect, scale: f32, bar_open: bool) -> bool {
    if !monitor.contains(x, y) {
        return false;
    }
    let px = |l: f32| ((l * scale).round() as i32).max(1);
    let geom = top_bar_geometry(monitor, scale);
    if bar_open {
        // Stay open while pointer is inside the bar or a generous margin below/beside it.
        let margin = px(20.0);
        x >= geom.bounds.x - margin
            && x < geom.bounds.right() + margin
            && y >= monitor.y
            && y < geom.bounds.bottom() + margin
    } else {
        // Trigger strip: top 14 logical px along the bar's horizontal span (leaves corners for quarters
        // and outer top edges for instant maximize).
        let strip_h = px(14.0);
        x >= geom.bounds.x && x < geom.bounds.right() && y < monitor.y + strip_h
    }
}

/// Compute crisp physical pixel geometry for the 2x3 Snap Layouts Flyout anchored near `anchor`.
pub fn flyout_geometry(anchor: (i32, i32), wa: Rect, scale: f32) -> CardGridGeom {
    let px = |l: f32| ((l * scale).round() as i32).max(1);
    let pad = px(12.0);
    let hdr_h = px(22.0);
    let card_w = px(98.0);
    let card_h = px(56.0);
    let label_h = px(18.0);
    let col_gap = px(10.0);
    let row_gap = px(10.0);
    let cols = 3;
    let rows = 2;
    let total_w = pad * 2 + cols * card_w + (cols - 1) * col_gap;
    let total_h = pad * 2 + hdr_h + rows * (card_h + label_h) + (rows - 1) * row_gap;

    let lo_x = wa.x + px(6.0);
    let hi_x = (wa.right() - total_w - px(6.0)).max(lo_x);
    let bx = (anchor.0 - total_w + px(36.0)).clamp(lo_x, hi_x);
    let lo_y = wa.y + px(6.0);
    let hi_y = (wa.bottom() - total_h - px(6.0)).max(lo_y);
    let by = (anchor.1 + px(4.0)).clamp(lo_y, hi_y);
    let bounds = Rect::new(bx, by, total_w, total_h);

    let slot_gap = px(3.0);
    let mut cards = Vec::with_capacity(6);
    let mut slots = Vec::new();
    for (i, &layout) in LayoutId::FEATURED.iter().enumerate() {
        let col = (i as i32) % cols;
        let row = (i as i32) / cols;
        let cx = pad + col * (card_w + col_gap);
        let cy = pad + hdr_h + row * (card_h + label_h + row_gap);
        let card_rect = Rect::new(cx, cy, card_w, card_h);
        cards.push((layout, card_rect));
        for (si, &tile) in layout.slots().iter().enumerate() {
            let sr = tile.to_rect(card_rect, slot_gap);
            slots.push(SlotHit { layout, slot: si, rect: sr });
        }
    }
    CardGridGeom { bounds, cards, slots }
}

impl CardGridGeom {
    /// Hit-test a root coordinate against all miniature layout slots.
    pub fn hit(&self, root_x: i32, root_y: i32) -> Option<(LayoutId, usize)> {
        let lx = root_x - self.bounds.x;
        let ly = root_y - self.bounds.y;
        self.slots
            .iter()
            .find(|s| s.rect.contains(lx, ly))
            .map(|s| (s.layout, s.slot))
    }

    pub fn contains_root(&self, root_x: i32, root_y: i32) -> bool {
        self.bounds.contains(root_x, root_y)
    }
}

/// Visual state and style parameters for [`draw_card_grid`].
#[derive(Debug, Clone, Copy)]
pub struct CardGridStyle<'a> {
    pub hovered: Option<(LayoutId, usize)>,
    pub header: Option<&'a str>,
    pub scale: f32,
    pub accent: Rgb,
    pub dark: bool,
}

/// Pure software rendering of a Snap Bar or Layout Flyout into a [`ShmSurface`].
pub fn draw_card_grid(
    s: &mut ShmSurface,
    text: Option<&mut TextEngine>,
    geom: &CardGridGeom,
    style: CardGridStyle<'_>,
) {
    let CardGridStyle { hovered, header, scale, accent, dark } = style;
    let w = geom.bounds.w;
    let h = geom.bounds.h;
    let px = |l: f32| ((l * scale).round() as i32).max(1);
    let b = px(1.0);

    let (bg, border, card_bg, cell_bg, cell_border, ink, muted) = if dark {
        (
            (22, 26, 34),
            (62, 72, 92),
            (30, 36, 48),
            (46, 54, 70),
            (84, 98, 124),
            (236, 242, 250),
            (156, 168, 190),
        )
    } else {
        (
            (244, 246, 250),
            (184, 194, 210),
            (232, 236, 244),
            (210, 218, 232),
            (148, 160, 182),
            (24, 28, 36),
            (92, 104, 124),
        )
    };

    // Sharp outer frame (NFUA crisp 90-degree geometry).
    s.fill_rect(0, 0, w, h, border);
    s.fill_rect(b, b, w - 2 * b, h - 2 * b, bg);
    // Subtle 2px top accent strip.
    s.fill_rect(b, b, w - 2 * b, px(2.0), accent);

    let mut text = text;
    if let Some(title) = header {
        if let Some(ref mut te) = text {
            let pad = px(12.0);
            let baseline = pad + px(13.0);
            let hw = px(56.0);
            s.draw_text(te, pad, baseline, w - pad - hw - px(8.0), title, 11.0, scale, FontRole::UiBold, ink);
            s.draw_text(te, w - pad - hw, baseline, w - pad, "Super+Z", 10.0, scale, FontRole::UiRegular, muted);
        }
    }

    for &(layout, cr) in &geom.cards {
        let card_hovered = hovered.is_some_and(|(l, _)| l == layout);
        let cborder = if card_hovered { accent } else { border };
        s.fill_rect(cr.x - b, cr.y - b, cr.w + 2 * b, cr.h + 2 * b, cborder);
        s.fill_rect(cr.x, cr.y, cr.w, cr.h, card_bg);
        if let Some(ref mut te) = text {
            let ly = cr.bottom() + px(13.0);
            let lbl_ink = if card_hovered { ink } else { muted };
            s.draw_text(te, cr.x, ly, cr.right(), layout.label(), 9.5, scale, FontRole::UiRegular, lbl_ink);
        }
    }

    for sh in &geom.slots {
        let active = hovered == Some((sh.layout, sh.slot));
        let fill = if active { accent } else { cell_bg };
        let edge = if active { ink } else { cell_border };
        let r = sh.rect;
        s.fill_rect(r.x, r.y, r.w, r.h, edge);
        if r.w > 2 * b && r.h > 2 * b {
            s.fill_rect(r.x + b, r.y + b, r.w - 2 * b, r.h - 2 * b, fill);
        }
    }
}

fn current_accent(palette: &Palette) -> Rgb {
    palette.accent
}

fn current_dark(palette: &Palette) -> bool {
    let (r, g, b) = palette.title_active;
    (u32::from(r) * 299 + u32::from(g) * 587 + u32::from(b) * 114) / 1000 < 128
}

// -------------------------------------------------------------------------------------------------
// Overlay 1: Top-Edge Snap Bar (shown during DragOp::Move near top-center edge)
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct TopSnapBar {
    win: Option<Window>,
    geom: Option<CardGridGeom>,
    pub hovered: Option<(LayoutId, usize)>,
    monitor: Option<Rect>,
    /// Scale of that monitor.
    scale: f32,
}

impl TopSnapBar {
    pub fn is_open(&self) -> bool {
        self.win.is_some()
    }

    pub fn update(
        &mut self,
        conn: &RustConnection,
        root: Window,
        renderer: &mut Renderer,
        monitor: Rect,
        x: i32,
        y: i32,
    ) -> Option<(LayoutId, usize)> {
        let scale = renderer.ui_scale;
        if self.win.is_none() || self.monitor != Some(monitor) || self.scale != scale {
            self.hide(conn);
            self.scale = scale;
            let geom = top_bar_geometry(monitor, scale);
            let Ok(win) = conn.generate_id() else { return None };
            let _ = conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                root,
                geom.bounds.x as i16,
                geom.bounds.y as i16,
                geom.bounds.w.max(1) as u16,
                geom.bounds.h.max(1) as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().override_redirect(1),
            );
            // Click-through: the WM already holds the active pointer grab during drag.
            let _ = shape::rectangles(conn, SO::SET, SK::INPUT, ClipOrdering::UNSORTED, win, 0, 0, &[]);
            self.win = Some(win);
            self.geom = Some(geom);
            self.monitor = Some(monitor);
            self.hovered = None;
            self.paint(conn, renderer);
            let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
            let _ = conn.map_window(win);
        }
        let next = self.geom.as_ref().and_then(|g| g.hit(x, y));
        if next != self.hovered {
            self.hovered = next;
            self.paint(conn, renderer);
        }
        self.hovered
    }

    fn paint(&self, conn: &RustConnection, renderer: &mut Renderer) {
        let (Some(win), Some(geom)) = (self.win, self.geom.as_ref()) else { return };
        let accent = current_accent(&renderer.palette);
        let dark = current_dark(&renderer.palette);
        let scale = self.scale;
        let hovered = self.hovered;
        let _ = renderer.paint_overlay(conn, win, geom.bounds.w, geom.bounds.h, |s, text| {
            draw_card_grid(s, text, geom, CardGridStyle { hovered, header: None, scale, accent, dark });
        });
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        self.hovered = None;
        self.geom = None;
        self.monitor = None;
        if let Some(win) = self.win.take() {
            let _ = conn.destroy_window(win);
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Overlay 2: Maximize-Hover / Super+Z Snap Layouts Flyout
// -------------------------------------------------------------------------------------------------

#[derive(Debug)]
pub struct LayoutFlyout {
    pub win: Window,
    pub target: Window,
    pub geom: CardGridGeom,
    pub hovered: Option<(LayoutId, usize)>,
    pub keyboard_mode: bool,
    pub flat_index: usize,
    /// Scale of the monitor it opened on.
    pub scale: f32,
}

impl LayoutFlyout {
    /// All `(LayoutId, slot)` pairs in reading order for keyboard arrow / Tab navigation.
    pub fn all_slots() -> Vec<(LayoutId, usize)> {
        let mut v = Vec::with_capacity(17);
        for &l in &LayoutId::FEATURED {
            for si in 0..l.slots().len() {
                v.push((l, si));
            }
        }
        v
    }

    pub fn open(
        conn: &RustConnection,
        root: Window,
        renderer: &mut Renderer,
        target: Window,
        anchor: (i32, i32),
        wa: Rect,
        keyboard_mode: bool,
    ) -> Option<Self> {
        let scale = renderer.ui_scale;
        let geom = flyout_geometry(anchor, wa, scale);
        let win = conn.generate_id().ok()?;
        let mask = EventMask::BUTTON_PRESS
            | EventMask::BUTTON_RELEASE
            | EventMask::POINTER_MOTION
            | EventMask::ENTER_WINDOW
            | EventMask::LEAVE_WINDOW
            | EventMask::EXPOSURE;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            root,
            geom.bounds.x as i16,
            geom.bounds.y as i16,
            geom.bounds.w.max(1) as u16,
            geom.bounds.h.max(1) as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().override_redirect(1).event_mask(mask),
        )
        .ok()?;
        let hovered = keyboard_mode.then_some((LayoutId::FEATURED[0], 0));
        let mut f = Self { win, target, geom, hovered, keyboard_mode, flat_index: 0, scale };
        f.paint(conn, renderer);
        let _ = conn.configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
        let _ = conn.map_window(win);
        Some(f)
    }

    pub fn paint(&mut self, conn: &RustConnection, renderer: &mut Renderer) {
        let accent = current_accent(&renderer.palette);
        let dark = current_dark(&renderer.palette);
        let scale = self.scale;
        let hovered = self.hovered;
        let geom = &self.geom;
        let header = nfua_common_rs::i18n::tr("Snap Layout");
        let _ = renderer.paint_overlay(conn, self.win, geom.bounds.w, geom.bounds.h, |s, text| {
            draw_card_grid(
                s,
                text,
                geom,
                CardGridStyle { hovered, header: Some(header), scale, accent, dark },
            );
        });
    }

    pub fn set_hover(&mut self, conn: &RustConnection, renderer: &mut Renderer, root_x: i32, root_y: i32) -> bool {
        let next = self.geom.hit(root_x, root_y);
        if next != self.hovered {
            self.hovered = next;
            if let Some(pair) = next {
                if let Some(i) = Self::all_slots().iter().position(|&p| p == pair) {
                    self.flat_index = i;
                }
            }
            self.paint(conn, renderer);
            return true;
        }
        false
    }

    pub fn step_keyboard(&mut self, conn: &RustConnection, renderer: &mut Renderer, delta: i32) {
        let slots = Self::all_slots();
        let n = slots.len() as i32;
        self.flat_index = (self.flat_index as i32 + delta).rem_euclid(n) as usize;
        self.hovered = Some(slots[self.flat_index]);
        self.paint(conn, renderer);
    }

    pub fn jump_layout(&mut self, conn: &RustConnection, renderer: &mut Renderer, card_idx: usize) {
        let Some(&layout) = LayoutId::FEATURED.get(card_idx) else { return };
        let slots = Self::all_slots();
        // Cycle slot within this card if already on it, else pick slot 0.
        let next_slot = match self.hovered {
            Some((l, s)) if l == layout => (s + 1) % layout.slots().len(),
            _ => 0,
        };
        self.hovered = Some((layout, next_slot));
        if let Some(i) = slots.iter().position(|&p| p == (layout, next_slot)) {
            self.flat_index = i;
        }
        self.paint(conn, renderer);
    }

    pub fn destroy(self, conn: &RustConnection) {
        let _ = conn.destroy_window(self.win);
    }
}

// -------------------------------------------------------------------------------------------------
// Overlay 3: Shift-Drag Power Zones (uncomposited XShape crisp hollow frames + zone badges)
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct PowerZonesOverlay {
    win: Option<Window>,
    wa: Option<Rect>,
    preset: Option<LayoutId>,
    gap_px: i32,
    /// Anchor slot when holding Shift+Ctrl to span multiple zones.
    anchor_slot: Option<usize>,
    active_tile: Option<TileRect>,
    active_slot: Option<usize>,
}

/// Pointer and layout parameters for [`PowerZonesOverlay::update`].
#[derive(Debug, Clone, Copy)]
pub struct PowerZonesInput {
    pub wa: Rect,
    pub preset: LayoutId,
    pub gap_px: i32,
    pub x: i32,
    pub y: i32,
    pub span_multi: bool,
}

impl PowerZonesOverlay {
    pub fn is_open(&self) -> bool {
        self.win.is_some()
    }

    /// Update the Power Zones overlay for pointer `(x, y)` on `wa`.
    /// Returns the currently highlighted `(TileRect, Option<slot>)` to snap into on release.
    pub fn update(
        &mut self,
        conn: &RustConnection,
        root: Window,
        renderer: &mut Renderer,
        input: PowerZonesInput,
    ) -> Option<(TileRect, Option<usize>)> {
        let PowerZonesInput { wa, preset, gap_px, x, y, span_multi } = input;
        let slots = preset.slots();
        let hovered_idx = slots.iter().enumerate().find_map(|(i, &t)| {
            t.to_rect(wa, gap_px).contains(x, y).then_some(i)
        });
        if !span_multi || self.anchor_slot.is_none() {
            self.anchor_slot = hovered_idx;
        }

        let next_tile = match (self.anchor_slot, hovered_idx) {
            (Some(a), Some(b)) if span_multi && a != b => Some(slots[a].union(slots[b])),
            (_, Some(b)) => Some(slots[b]),
            _ => None,
        };
        let next_slot = if span_multi && self.anchor_slot != hovered_idx { None } else { hovered_idx };

        let need_rebuild = self.win.is_none()
            || self.wa != Some(wa)
            || self.preset != Some(preset)
            || self.gap_px != gap_px
            || self.active_tile != next_tile;

        self.active_tile = next_tile;
        self.active_slot = next_slot;

        if need_rebuild {
            self.wa = Some(wa);
            self.preset = Some(preset);
            self.gap_px = gap_px;
            self.render(conn, root, renderer, next_tile);
        }
        next_tile.map(|t| (t, next_slot))
    }

    fn render(
        &mut self,
        conn: &RustConnection,
        root: Window,
        renderer: &mut Renderer,
        active: Option<TileRect>,
    ) {
        let (Some(wa), Some(preset)) = (self.wa, self.preset) else { return };
        let gap_px = self.gap_px;
        let scale = renderer.ui_scale;
        let px = |l: f32| ((l * scale).round() as i32).max(1);
        let t = px(3.0);
        let badge_w = px(44.0);
        let badge_h = px(32.0);
        let inset = px(6.0);

        if self.win.is_none() {
            let Ok(win) = conn.generate_id() else { return };
            let _ = conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                win,
                root,
                wa.x as i16,
                wa.y as i16,
                wa.w.max(1) as u16,
                wa.h.max(1) as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().override_redirect(1),
            );
            let _ = shape::rectangles(conn, SO::SET, SK::INPUT, ClipOrdering::UNSORTED, win, 0, 0, &[]);
            self.win = Some(win);
        }
        let Some(win) = self.win else { return };
        let _ = conn.configure_window(
            win,
            &ConfigureWindowAux::new()
                .x(wa.x)
                .y(wa.y)
                .width(wa.w.max(1) as u32)
                .height(wa.h.max(1) as u32)
                .stack_mode(StackMode::ABOVE),
        );

        let bar = |x: i32, y: i32, w: i32, h: i32| Rectangle {
            x: x as i16,
            y: y as i16,
            width: w.max(1) as u16,
            height: h.max(1) as u16,
        };

        let mut shape_rects = Vec::new();
        let mut draw_zones: Vec<(Rect, Rect, usize, bool)> = Vec::new();
        for (i, &tile) in preset.slots().iter().enumerate() {
            let abs = tile.to_rect(wa, gap_px);
            let lr = Rect::new(
                (abs.x - wa.x) + inset,
                (abs.y - wa.y) + inset,
                (abs.w - 2 * inset).max(t * 4),
                (abs.h - 2 * inset).max(t * 4),
            );
            let is_active = active.is_some_and(|a| {
                tile.x0 >= a.x0 && tile.x1 <= a.x1 && tile.y0 >= a.y0 && tile.y1 <= a.y1
            });
            let thick = if is_active { t + px(1.0) } else { t };
            shape_rects.push(bar(lr.x, lr.y, lr.w, thick));
            shape_rects.push(bar(lr.x, lr.bottom() - thick, lr.w, thick));
            shape_rects.push(bar(lr.x, lr.y, thick, lr.h));
            shape_rects.push(bar(lr.right() - thick, lr.y, thick, lr.h));

            let bx = lr.x + (lr.w - badge_w) / 2;
            let by = lr.y + (lr.h - badge_h) / 2;
            let badge = Rect::new(bx, by, badge_w, badge_h);
            shape_rects.push(bar(badge.x, badge.y, badge.w, badge.h));
            draw_zones.push((lr, badge, i + 1, is_active));
        }

        // Extra thick highlight border around the merged active span if spanning multiple zones.
        if let Some(a) = active {
            let abs = a.to_rect(wa, gap_px);
            let lr = Rect::new(abs.x - wa.x, abs.y - wa.y, abs.w, abs.h);
            let thick = t + px(2.0);
            shape_rects.push(bar(lr.x, lr.y, lr.w, thick));
            shape_rects.push(bar(lr.x, lr.bottom() - thick, lr.w, thick));
            shape_rects.push(bar(lr.x, lr.y, thick, lr.h));
            shape_rects.push(bar(lr.right() - thick, lr.y, thick, lr.h));
        }

        let accent = current_accent(&renderer.palette);
        let dark = current_dark(&renderer.palette);
        let idle_frame: Rgb = if dark { (110, 126, 154) } else { (86, 102, 128) };
        let badge_bg: Rgb = if dark { (22, 26, 34) } else { (244, 246, 250) };
        let badge_ink: Rgb = if dark { (240, 246, 255) } else { (20, 24, 32) };

        let _ = shape::rectangles(conn, SO::SET, SK::BOUNDING, ClipOrdering::UNSORTED, win, 0, 0, &shape_rects);
        let _ = renderer.paint_overlay(conn, win, wa.w, wa.h, |s, text| {
            // Paint only the shaped regions' solid colors + centered zone numbers.
            s.fill_rect(0, 0, wa.w, wa.h, idle_frame);
            let mut text = text;
            for &(lr, badge, num, is_active) in &draw_zones {
                let col = if is_active { accent } else { idle_frame };
                let thick = if is_active { t + px(1.0) } else { t };
                s.fill_rect(lr.x, lr.y, lr.w, thick, col);
                s.fill_rect(lr.x, lr.bottom() - thick, lr.w, thick, col);
                s.fill_rect(lr.x, lr.y, thick, lr.h, col);
                s.fill_rect(lr.right() - thick, lr.y, thick, lr.h, col);

                let b_border = if is_active { accent } else { idle_frame };
                let b_fill = if is_active { accent } else { badge_bg };
                let b_ink = if is_active { (12, 16, 24) } else { badge_ink };
                let bt = px(2.0);
                s.fill_rect(badge.x, badge.y, badge.w, badge.h, b_border);
                s.fill_rect(badge.x + bt, badge.y + bt, badge.w - 2 * bt, badge.h - 2 * bt, b_fill);
                if let Some(ref mut te) = text {
                    let label = num.to_string();
                    let tx = badge.x + (badge.w - px(10.0 * label.len() as f32)) / 2;
                    let ty = badge.y + badge.h / 2 + px(6.0);
                    s.draw_text(te, tx, ty, badge.right(), &label, 14.0, scale, FontRole::UiBold, b_ink);
                }
            }
            if let Some(a) = active {
                let abs = a.to_rect(wa, gap_px);
                let lr = Rect::new(abs.x - wa.x, abs.y - wa.y, abs.w, abs.h);
                let thick = t + px(2.0);
                s.fill_rect(lr.x, lr.y, lr.w, thick, accent);
                s.fill_rect(lr.x, lr.bottom() - thick, lr.w, thick, accent);
                s.fill_rect(lr.x, lr.y, thick, lr.h, accent);
                s.fill_rect(lr.right() - thick, lr.y, thick, lr.h, accent);
            }
        });
        let _ = conn.map_window(win);
        let _ = frame::pixel(accent);
    }

    pub fn hide(&mut self, conn: &RustConnection) {
        self.wa = None;
        self.preset = None;
        self.anchor_slot = None;
        self.active_tile = None;
        self.active_slot = None;
        if let Some(win) = self.win.take() {
            let _ = conn.destroy_window(win);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixListener;

    const WA: Rect = Rect::new(0, 0, 3840, 2080);

    #[test]
    fn every_layout_tiles_the_workarea_with_zero_gap_and_zero_overlap() {
        for &layout in &[
            LayoutId::Split50,
            LayoutId::Focus67,
            LayoutId::Focus33,
            LayoutId::ThreeCol,
            LayoutId::PriorityCenter,
            LayoutId::MainTwoStack,
            LayoutId::Quad2x2,
            LayoutId::Grid2x3,
            LayoutId::TopBottom,
        ] {
            let rects: Vec<Rect> = layout.slots().iter().map(|t| t.to_rect(WA, 0)).collect();
            let total_area: i64 = rects.iter().map(|r| i64::from(r.w) * i64::from(r.h)).sum();
            assert_eq!(total_area, i64::from(WA.w) * i64::from(WA.h), "layout {layout:?}");
            for (i, a) in rects.iter().enumerate() {
                for b in &rects[i + 1..] {
                    let overlap_x = a.right().min(b.right()) - a.x.max(b.x);
                    let overlap_y = a.bottom().min(b.bottom()) - a.y.max(b.y);
                    assert!(overlap_x <= 0 || overlap_y <= 0, "overlap in {layout:?}: {a:?} vs {b:?}");
                }
            }
        }
    }

    #[test]
    fn uniform_snap_gap_insets_outer_and_splits_interior_edges() {
        let gap = 16;
        let l = LayoutId::Split50.slots()[0].to_rect(WA, gap);
        let r = LayoutId::Split50.slots()[1].to_rect(WA, gap);
        assert_eq!(l.x, WA.x + gap);
        assert_eq!(r.x - l.right(), gap);
        assert_eq!(WA.right() - r.right(), gap);
        assert_eq!(l.y, WA.y + gap);
        assert_eq!(WA.bottom() - l.bottom(), gap);
    }

    #[test]
    fn multi_zone_union_spans_adjacent_columns() {
        let s = LayoutId::ThreeCol.slots();
        let merged = s[0].union(s[1]);
        assert_eq!(merged, TileRect::new(0, 0, 6667, 10000));
        let r = merged.to_rect(WA, 0);
        assert_eq!(r.x, 0);
        assert_eq!(r.right(), s[2].to_rect(WA, 0).x);
    }

    #[test]
    fn next_free_slot_covers_halves_quarters_and_multi_column_chaining() {
        let left = TilePlacement::from_zone(Zone::Left);
        let (ft, fr, _, _) = next_free_slot(left, WA, 0, &[]).expect("right half free");
        assert_eq!(ft, TileRect::from_zone(Zone::Right));
        assert_eq!(fr, Rect::new(1920, 0, 1920, 2080));

        // If right half is already taken, nothing offered.
        assert!(next_free_slot(left, WA, 0, &[Rect::new(1920, 0, 1920, 2080)]).is_none());

        // Quarter top-left offers full right half if free, else bottom-left.
        let tl = TilePlacement::from_zone(Zone::TopLeft);
        let (ft, _, _, _) = next_free_slot(tl, WA, 0, &[]).unwrap();
        assert_eq!(ft, TileRect::from_zone(Zone::Right));
        let (ft, _, _, _) = next_free_slot(tl, WA, 0, &[Rect::new(1920, 0, 1920, 2080)]).unwrap();
        assert_eq!(ft, TileRect::from_zone(Zone::BottomLeft));

        // 3-Column chaining: slot 0 -> slot 1 -> slot 2 -> done.
        let c0 = TilePlacement::from_layout(LayoutId::ThreeCol, 0).unwrap();
        let (ft1, fr1, _, s1) = next_free_slot(c0, WA, 0, &[]).unwrap();
        assert_eq!(s1, Some(1));
        assert_eq!(ft1, LayoutId::ThreeCol.slots()[1]);
        let c1 = TilePlacement::from_layout(LayoutId::ThreeCol, 1).unwrap();
        let occupied = [c0.tile.to_rect(WA, 0), fr1];
        let (ft2, _, _, s2) = next_free_slot(c1, WA, 0, &occupied).unwrap();
        assert_eq!(s2, Some(2));
        assert_eq!(ft2, LayoutId::ThreeCol.slots()[2]);
    }

    #[test]
    fn glued_seam_resize_moves_shared_border_and_clamps_both_min_sizes() {
        let left = Rect::new(0, 0, 1920, 2080);
        let right = Rect::new(1920, 0, 1920, 2080);
        let edges = ResizeEdges::new(false, true, false, false);
        let cands = [
            SeamCandidate { win: 1, outer: left, min_outer: (400, 300), snapped: true },
            SeamCandidate { win: 2, outer: right, min_outer: (500, 300), snapped: true },
        ];
        let partners = find_glued_partners(1, left, true, edges, &cands, 0);
        assert_eq!(partners.len(), 1);
        assert_eq!(partners[0].win, 2);
        assert!(partners[0].edges.left);

        // Drag seam +300px right: left grows to 2220, right shrinks to 1620, zero gap.
        let (p_rect, moved) = solve_glued_resize(left, (400, 300), edges, 300, 0, &partners, WA);
        assert_eq!(p_rect, Rect::new(0, 0, 2220, 2080));
        assert_eq!(moved, vec![(2, Rect::new(2220, 0, 1620, 2080))]);

        // Drag seam +2000px right: clamped by partner's 500px minimum width!
        let (p_rect, moved) = solve_glued_resize(left, (400, 300), edges, 2000, 0, &partners, WA);
        assert_eq!(p_rect.w, 3340);
        assert_eq!(moved[0].1.x, 3340);
        assert_eq!(moved[0].1.w, 500);
    }

    #[test]
    fn glued_seam_resize_handles_one_left_against_two_stacked_right_windows() {
        let left = Rect::new(0, 0, 1920, 2080);
        let tr = Rect::new(1920, 0, 1920, 1040);
        let br = Rect::new(1920, 1040, 1920, 1040);
        let edges = ResizeEdges::new(false, true, false, false);
        let cands = [
            SeamCandidate { win: 1, outer: left, min_outer: (400, 300), snapped: true },
            SeamCandidate { win: 2, outer: tr, min_outer: (600, 300), snapped: true },
            SeamCandidate { win: 3, outer: br, min_outer: (800, 300), snapped: true },
        ];
        let partners = find_glued_partners(1, left, true, edges, &cands, 0);
        assert_eq!(partners.len(), 2);

        // Clamped by the strictest partner (br needs 800px wide -> max x = 3040).
        let (p_rect, moved) = solve_glued_resize(left, (400, 300), edges, 1500, 0, &partners, WA);
        assert_eq!(p_rect.w, 3040);
        assert_eq!(moved[0].1, Rect::new(3040, 0, 800, 1040));
        assert_eq!(moved[1].1, Rect::new(3040, 1040, 800, 1040));
    }

    #[test]
    fn top_bar_and_flyout_hit_testing_and_offscreen_render_work() {
        let bar = top_bar_geometry(WA, 2.0);
        assert_eq!(bar.cards.len(), 6);
        for sh in &bar.slots {
            let cx = bar.bounds.x + sh.rect.x + sh.rect.w / 2;
            let cy = bar.bounds.y + sh.rect.y + sh.rect.h / 2;
            assert_eq!(bar.hit(cx, cy), Some((sh.layout, sh.slot)));
        }
        assert!(top_bar_trigger(WA.w / 2, 4, WA, 2.0, false));
        assert!(!top_bar_trigger(10, 4, WA, 2.0, false), "top-left corner stays free for quarter snap");

        let fly = flyout_geometry((3600, 62), WA, 2.0);
        assert!(fly.bounds.right() <= WA.right());
        assert!(fly.bounds.x >= WA.x);
        // Tiny workarea at 200% scale must never panic in clamp(min > max).
        let tiny = Rect::new(100, 50, 200, 150);
        let tiny_fly = flyout_geometry((150, 80), tiny, 2.0);
        assert_eq!(tiny_fly.bounds.x, tiny.x + 12);
        assert_eq!(tiny_fly.bounds.y, tiny.y + 12);
        let mut s = ShmSurface::new_offscreen(fly.bounds.w as u32, fly.bounds.h as u32);
        let mut te = TextEngine::new(None);
        draw_card_grid(
            &mut s,
            te.as_mut(),
            &fly,
            CardGridStyle {
                hovered: Some((LayoutId::Focus67, 0)),
                header: Some("Snap Layout"),
                scale: 2.0,
                accent: (56, 189, 248),
                dark: true,
            },
        );
    }

    #[test]
    fn snap_assist_unix_socket_roundtrip() {
        let dir = std::env::temp_dir().join(format!("nfua-wm-snap-ipc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("alttab.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();

        let line = format_snap_rect_line(42, Rect::new(1920, 0, 1920, 2080), TileRect::from_zone(Zone::Right), Some(LayoutId::Split50), Some(1));
        assert!(send_unix_nonblock(sock.to_str().unwrap(), line.as_bytes()));
        let (mut stream, _) = listener.accept().unwrap();
        let mut got = String::new();
        stream.read_to_string(&mut got).unwrap();
        assert_eq!(got, "snap_rect 42 1920 0 1920 2080 5000 0 10000 10000 1 1\n");

        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_dir(&dir);
    }
}
