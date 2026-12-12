//! Exact pixel-for-pixel Alt+Tab panel, Task View, and Snap Assist layout geometry
//! mirroring `nfua-alttab/panel.py`, `taskview.py`, and `nfua_alttab.py`.

pub const MARGIN: i32 = 24;
pub const GAP: i32 = 8;
pub const PAD: i32 = 8;
pub const TITLE_H: i32 = 24;
pub const TITLE_GAP: i32 = 6;
pub const FRAME: i32 = 2;
pub const ICON: i32 = 16;
pub const BIG_ICON: i32 = 48;
pub const CLOSE_SIZE: i32 = 28;
/// Space between a title's end and the hover close button.
pub const TITLE_CLOSE_GAP: i32 = 4;
pub const MIN_THUMB_H: i32 = 48;

// Task View constants (`taskview.py`)
pub const TV_SIDE: i32 = 24;
pub const TV_TOP: i32 = 16;
pub const TV_NEW_H: i32 = 40;
pub const TV_DESK_H: i32 = 100;
pub const TV_DESK_GAP: i32 = 24;
pub const TV_NAME_GAP: i32 = 4;
pub const TV_THUMB: i32 = 360;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TilePalette {
    pub bg: (u8, u8, u8),
    pub strip: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub current: (u8, u8, u8),
    pub empty: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub dim: (u8, u8, u8),
    pub frame: (u8, u8, u8),
    pub border: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub close_idle: (u8, u8, u8),
    pub close_hot: (u8, u8, u8),
    pub close_x: (u8, u8, u8),
    /// × glyph on the hot (red) close box: white in both themes for contrast.
    pub close_x_hot: (u8, u8, u8),
}

/// Exact `panel.py` classic dark Alt+Tab palette.
pub const ALT_TAB_DARK: TilePalette = TilePalette {
    bg: (28, 28, 28),
    strip: (28, 28, 28),
    hover: (60, 60, 60),
    current: (51, 51, 51),
    empty: (43, 43, 43),
    text: (255, 255, 255),
    dim: (166, 166, 166),
    frame: (255, 255, 255),
    border: (0x4c, 0x4e, 0x51),
    accent: (0x00, 0x78, 0xd7),
    close_idle: (77, 77, 77),
    close_hot: (0xe8, 0x11, 0x23),
    close_x: (255, 255, 255),
    close_x_hot: (255, 255, 255),
};

/// Exact `taskview.py` `LOOKS["dark"]` palette.
pub const TASKVIEW_DARK: TilePalette = TilePalette {
    bg: (0x1b, 0x1b, 0x1b),
    strip: (0x26, 0x26, 0x26),
    hover: (0x3d, 0x3d, 0x3d),
    current: (0x33, 0x33, 0x33),
    empty: (0x2b, 0x2b, 0x2b),
    text: (0xff, 0xff, 0xff),
    dim: (0xa6, 0xa6, 0xa6),
    frame: (0xff, 0xff, 0xff),
    border: (0x4c, 0x4e, 0x51),
    accent: (0x00, 0x78, 0xd7),
    close_idle: (0x4d, 0x4d, 0x4d),
    close_hot: (0xe8, 0x11, 0x23),
    close_x: (0xff, 0xff, 0xff),
    close_x_hot: (0xff, 0xff, 0xff),
};

/// Exact `taskview.py` `LOOKS["light"]` palette.
pub const TASKVIEW_LIGHT: TilePalette = TilePalette {
    bg: (0xe3, 0xe3, 0xe3),
    strip: (0xec, 0xec, 0xec),
    hover: (0xcd, 0xcd, 0xcd),
    current: (0xd6, 0xd6, 0xd6),
    empty: (0xd9, 0xd9, 0xd9),
    text: (0x00, 0x00, 0x00),
    dim: (0x57, 0x57, 0x57),
    frame: (0x00, 0x00, 0x00),
    border: (0xad, 0xad, 0xad),
    accent: (0x00, 0x78, 0xd7),
    close_idle: (0xbd, 0xbd, 0xbd),
    close_hot: (0xe8, 0x11, 0x23),
    close_x: (0x00, 0x00, 0x00),
    close_x_hot: (0xff, 0xff, 0xff),
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub row: usize,
    pub tx: i32,
    pub ty: i32,
    pub tw: i32,
    pub th: i32,
}

impl TileRect {
    /// Close button box `(x, y, w, h)` in logical pixels at the tile's top-right corner,
    /// matching `panel.py::Panel.close_rect` (`x + w - CLOSE - FRAME, y + FRAME, CLOSE, CLOSE`).
    /// Right edge (exclusive, logical px) the title text may use. While the close button is
    /// shown (hovered tile) the title stops `TITLE_CLOSE_GAP` before it, so its `…` stays
    /// visible instead of running underneath the button.
    pub fn title_right(&self, close_shown: bool) -> i32 {
        let right = self.x + self.w - PAD;
        if close_shown {
            right.min(self.close_rect().0 - TITLE_CLOSE_GAP)
        } else {
            right
        }
    }

    pub fn close_rect(&self) -> (i32, i32, i32, i32) {
        (
            self.x + self.w - CLOSE_SIZE - FRAME,
            self.y + FRAME,
            CLOSE_SIZE,
            CLOSE_SIZE,
        )
    }

    pub fn contains(&self, lx: i32, ly: i32) -> bool {
        lx >= self.x && lx < self.x + self.w && ly >= self.y && ly < self.y + self.h
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeskTileRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub tx: i32,
    pub ty: i32,
    pub tw: i32,
    pub th: i32,
    pub name_box: (i32, i32, i32, i32),
}

impl DeskTileRect {
    /// Desktop close button box matching `taskview.py::TaskView.desk_close_rect`.
    pub fn close_rect(&self) -> (i32, i32, i32, i32) {
        (self.x + self.w - CLOSE_SIZE, self.y, CLOSE_SIZE, CLOSE_SIZE)
    }

    pub fn contains(&self, lx: i32, ly: i32) -> bool {
        lx >= self.x && lx < self.x + self.w && ly >= self.y && ly < self.y + self.h
    }
}

#[derive(Debug, Clone)]
pub struct PanelLayout {
    pub panel_w: i32,
    pub panel_h: i32,
    pub thumb_h: i32,
    pub tiles: Vec<TileRect>,
}

#[derive(Debug, Clone)]
pub struct TaskViewLayout {
    pub strip_h: i32,
    pub new_box: (i32, i32, i32, i32),
    pub desk_tiles: Vec<DeskTileRect>,
    pub tiles: Vec<TileRect>,
}

pub fn rect_contains(r: (i32, i32, i32, i32), lx: i32, ly: i32) -> bool {
    lx >= r.0 && lx < r.0 + r.2 && ly >= r.1 && ly < r.1 + r.3
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TvDragTarget {
    Desktop(usize),
    NewDesktop,
}

/// Resolve a Task View drag pointer `(lx, ly)` in logical pixels to a drop target:
/// either a virtual desktop thumbnail (`Desktop(idx)`) or the `+ New desktop` button.
pub fn resolve_tv_drag_target(lay: &TaskViewLayout, lx: i32, ly: i32) -> Option<TvDragTarget> {
    if rect_contains(lay.new_box, lx, ly) {
        return Some(TvDragTarget::NewDesktop);
    }
    for (d, dt) in lay.desk_tiles.iter().enumerate() {
        if dt.contains(lx, ly) {
            return Some(TvDragTarget::Desktop(d));
        }
    }
    None
}

/// Python-style round-to-even is tiny; `panel.py` uses `round(w / h * thumb_h)`.
pub fn tile_width(win_w: i32, win_h: i32, thumb_h: i32) -> i32 {
    let w = win_w.max(1) as f64;
    let h = win_h.max(1) as f64;
    let th = thumb_h.max(1) as f64;
    let min_w = (th * 0.8).round() as i32;
    let max_w = (th * 1.9).round() as i32;
    let natural = ((w / h) * th).round() as i32;
    natural.clamp(min_w, max_w)
}

/// Compute exact panel dimensions and per-tile logical coordinates matching `panel.py::layout`.
pub fn compute_layout(sizes: &[(i32, i32)], mon_w: i32, mon_h: i32, thumb_h: i32) -> PanelLayout {
    if sizes.is_empty() {
        return PanelLayout {
            panel_w: 2 * MARGIN,
            panel_h: 2 * MARGIN,
            thumb_h: thumb_h.max(MIN_THUMB_H),
            tiles: Vec::new(),
        };
    }

    let avail_w = ((mon_w as f64 * 0.9) as i32 - 2 * MARGIN).max(160);
    let avail_h = ((mon_h as f64 * 0.9) as i32 - 2 * MARGIN).max(160);
    let mut h_cur = thumb_h.max(MIN_THUMB_H);

    let (rows, tile_h, total_h) = loop {
        let th_full = PAD + TITLE_H + TITLE_GAP + h_cur + PAD;
        type LayoutRow = (Vec<(usize, i32, i32)>, i32);
        let mut rows: Vec<LayoutRow> = Vec::new();
        let mut row: Vec<(usize, i32, i32)> = Vec::new();
        let mut row_w = 0i32;

        for (i, &(ww, wh)) in sizes.iter().enumerate() {
            let tw = tile_width(ww, wh, h_cur);
            let full = tw + 2 * PAD;
            if !row.is_empty() && row_w + GAP + full > avail_w {
                rows.push((row, row_w));
                row = Vec::new();
                row_w = 0;
            }
            if !row.is_empty() {
                row_w += GAP;
            }
            row_w += full;
            row.push((i, tw, full));
        }
        if !row.is_empty() {
            rows.push((row, row_w));
        }

        let tot_h = (rows.len() as i32) * th_full + ((rows.len().saturating_sub(1)) as i32) * GAP;
        if tot_h <= avail_h || h_cur <= MIN_THUMB_H {
            break (rows, th_full, tot_h);
        }
        h_cur = (h_cur - 4).max(MIN_THUMB_H);
    };

    let inner_w = rows.iter().map(|(_, rw)| *rw).max().unwrap_or(0);
    let panel_w = inner_w + 2 * MARGIN;
    let panel_h = total_h + 2 * MARGIN;

    let mut tiles: Vec<Option<TileRect>> = vec![None; sizes.len()];
    let mut y = MARGIN;
    for (r_idx, (row, row_w)) in rows.into_iter().enumerate() {
        let mut x = MARGIN + (inner_w - row_w) / 2;
        for (i, tw, full) in row {
            tiles[i] = Some(TileRect {
                x,
                y,
                w: full,
                h: tile_h,
                row: r_idx,
                tx: x + PAD,
                ty: y + PAD + TITLE_H + TITLE_GAP,
                tw,
                th: h_cur,
            });
            x += full + GAP;
        }
        y += tile_h + GAP;
    }

    PanelLayout {
        panel_w,
        panel_h,
        thumb_h: h_cur,
        tiles: tiles.into_iter().flatten().collect(),
    }
}

/// Center a `PanelLayout` inside an explicit Snap Assist area `(aw, ah)` in logical px.
pub fn center_layout_in_area(mut lay: PanelLayout, aw: i32, ah: i32) -> PanelLayout {
    let dx = ((aw - lay.panel_w) / 2).max(0);
    let dy = ((ah - lay.panel_h) / 2).max(0);
    for t in &mut lay.tiles {
        t.x += dx;
        t.tx += dx;
        t.y += dy;
        t.ty += dy;
    }
    lay.panel_w = aw;
    lay.panel_h = ah;
    lay
}

/// Compute exact Task View layout matching `taskview.py::TaskView.layout`.
pub fn compute_taskview_layout(
    sizes: &[(i32, i32)],
    area_w: i32,
    area_h: i32,
    screen_w: i32,
    screen_h: i32,
    desk_count: usize,
    new_label_w_logical: i32,
) -> TaskViewLayout {
    let nw = 16 + 24 + new_label_w_logical + 16;
    let new_box = (TV_SIDE, TV_TOP, nw, TV_NEW_H);
    let mut desk_tiles = Vec::new();

    let strip_h = if desk_count >= 2 {
        let sw = screen_w.max(1) as f64;
        let sh = screen_h.max(1) as f64;
        let avail = (area_w - 2 * (TV_SIDE + nw + TV_DESK_GAP)).max(80);
        let mut dh = TV_DESK_H;
        let (dw, tw, total) = loop {
            let dw = ((dh as f64) * sw / sh).round() as i32;
            let tw = dw + 2 * PAD;
            let total = (desk_count as i32) * tw + ((desk_count - 1) as i32) * TV_DESK_GAP;
            if total <= avail || dh <= 36 {
                break (dw, tw, total);
            }
            dh -= 4;
        };
        let th = PAD + TITLE_H + TV_NAME_GAP + dh + PAD;
        let x0 = (TV_SIDE + nw + TV_DESK_GAP).max((area_w - total) / 2);
        for d in 0..desk_count {
            let x = x0 + (d as i32) * (tw + TV_DESK_GAP);
            desk_tiles.push(DeskTileRect {
                x,
                y: TV_TOP,
                w: tw,
                h: th,
                tx: x + PAD,
                ty: TV_TOP + PAD + TITLE_H + TV_NAME_GAP,
                tw: dw,
                th: dh,
                name_box: (x + PAD, TV_TOP + PAD, dw, TITLE_H),
            });
        }
        TV_TOP + th + TV_TOP
    } else {
        TV_TOP + TV_NEW_H + TV_TOP
    };

    let gh = (area_h - strip_h).max(60);
    let mut grid_lay = compute_layout(sizes, area_w, gh, TV_THUMB);
    let dx = (area_w - grid_lay.panel_w) / 2;
    let dy = strip_h + ((gh - grid_lay.panel_h) / 2).max(0);
    for t in &mut grid_lay.tiles {
        t.x += dx;
        t.tx += dx;
        t.y += dy;
        t.ty += dy;
    }

    TaskViewLayout {
        strip_h,
        new_box,
        desk_tiles,
        tiles: grid_lay.tiles,
    }
}

/// Move selection up or down by one row with wrap-around (matching `nfua_alttab.py:step_row`).
pub fn step_vertical_wrap(tiles: &[TileRect], cur: usize, delta_row: isize) -> usize {
    if tiles.is_empty() || cur >= tiles.len() {
        return 0;
    }
    let rows = tiles.iter().map(|t| t.row).max().unwrap_or(0) + 1;
    if rows <= 1 {
        return cur;
    }
    let cur_t = &tiles[cur];
    let target_row = ((cur_t.row as isize + delta_row).rem_euclid(rows as isize)) as usize;
    let cur_cx = cur_t.x + cur_t.w / 2;
    let mut best: Option<(usize, i32)> = None;
    for (i, t) in tiles.iter().enumerate() {
        if t.row == target_row {
            let dist = (t.x + t.w / 2 - cur_cx).abs();
            if best.is_none_or(|(_, bd)| dist < bd) {
                best = Some((i, dist));
            }
        }
    }
    best.map(|(i, _)| i).unwrap_or(cur)
}

/// Move selection up or down by one row without wrap-around (Task View grid -> strip on Up).
pub fn step_vertical_nowrap(tiles: &[TileRect], cur: usize, delta_row: isize) -> Option<usize> {
    if tiles.is_empty() || cur >= tiles.len() {
        return None;
    }
    let cur_t = &tiles[cur];
    let target_row = cur_t.row as isize + delta_row;
    if target_row < 0 {
        return None;
    }
    let target_row = target_row as usize;
    let cur_cx = cur_t.x + cur_t.w / 2;
    let mut best: Option<(usize, i32)> = None;
    for (i, t) in tiles.iter().enumerate() {
        if t.row == target_row {
            let dist = (t.x + t.w / 2 - cur_cx).abs();
            if best.is_none_or(|(_, bd)| dist < bd) {
                best = Some((i, dist));
            }
        }
    }
    best.map(|(i, _)| i)
}

// ---------------------------------------------------------------------------
// Snap Assist arithmetic (`nfua_alttab.py:tile_rect` / `free_area`)
// ---------------------------------------------------------------------------

pub const SNAP_AREAS: &[&str] = &[
    "left",
    "right",
    "topleft",
    "topright",
    "bottomleft",
    "bottomright",
];

pub fn snap_tile_rect(area: &str, wa: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
    let (ax, ay, aw, ah) = wa;
    let hw = aw / 2;
    let hh = ah / 2;
    let x = if area.contains("left") { ax } else { ax + hw };
    if area == "left" || area == "right" {
        (x, ay, hw, ah)
    } else {
        (x, if area.starts_with("top") { ay } else { ay + hh }, hw, hh)
    }
}

pub fn snap_free_area(
    area: &str,
    wa: (i32, i32, i32, i32),
    other_frames: &[(i32, i32, i32, i32)],
) -> Option<(i32, i32, i32, i32)> {
    let taken = |rect: (i32, i32, i32, i32)| -> bool {
        let (x, y, w, h) = rect;
        let mut tiles = vec![rect];
        if h == wa.3 {
            tiles.push((x, y, w, wa.3 / 2));
            tiles.push((x, y + wa.3 / 2, w, wa.3 / 2));
        }
        other_frames.iter().any(|&(fx, fy, fw, fh)| {
            tiles.iter().any(|&(tx, ty, tw, th)| {
                (fx - tx).abs() <= 2
                    && (fy - ty).abs() <= 2
                    && (fw - tw).abs() <= 2
                    && (fh - th).abs() <= 2
            })
        })
    };

    match area {
        "left" => {
            let r = snap_tile_rect("right", wa);
            (!taken(r)).then_some(r)
        }
        "right" => {
            let r = snap_tile_rect("left", wa);
            (!taken(r)).then_some(r)
        }
        _ => {
            let side = if area.contains("left") { "left" } else { "right" };
            let other_side = if side == "left" { "right" } else { "left" };
            let other = snap_tile_rect(other_side, wa);
            if !taken(other) {
                return Some(other);
            }
            let vert = format!(
                "{}{}",
                if area.starts_with("top") { "bottom" } else { "top" },
                side
            );
            let r = snap_tile_rect(&vert, wa);
            (!taken(r)).then_some(r)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_layout_matches_panel_py_geometry() {
        // 4 windows matching the Python reference capture on 3840x2160 @ 200% (1920x1080 logical):
        // (1320,820), (1600,960), (1440,900), (1200,800)
        let sizes = vec![(1320, 820), (1600, 960), (1440, 900), (1200, 800)];
        let lay = compute_layout(&sizes, 1920, 1080, 180);
        assert_eq!(lay.thumb_h, 180);
        assert_eq!(lay.tiles.len(), 4);
        // Python reported panel: [636, 806, 2568, 548] at 200% => logical 1284 x 274!
        assert_eq!(lay.panel_w, 1284);
        assert_eq!(lay.panel_h, 274);
        // Exact close_rect matches panel.py: x + w - 28 - 2, y + 2
        let t0 = &lay.tiles[0];
        assert_eq!(t0.close_rect(), (t0.x + t0.w - 30, t0.y + 2, 28, 28));
        // QA regression: a hovered card's title must end before its close button.
        assert_eq!(t0.title_right(false), t0.x + t0.w - PAD);
        assert_eq!(t0.title_right(true), t0.close_rect().0 - TITLE_CLOSE_GAP);
        assert!(t0.title_right(true) < t0.close_rect().0);
    }

    #[test]
    fn test_layout_wrapping_and_vertical_step() {
        let sizes = vec![(1920, 1080); 5];
        let lay = compute_layout(&sizes, 1920, 1080, 180);
        assert_eq!(lay.thumb_h, 180);
        assert_eq!(lay.tiles[0].row, 0);
        assert_eq!(lay.tiles[4].row, 1);
        assert_eq!(step_vertical_wrap(&lay.tiles, 1, 1), 4);
        assert_eq!(step_vertical_wrap(&lay.tiles, 4, -1), 1);
        // Wrap around from row 0 going Up lands on row 1
        assert_eq!(step_vertical_wrap(&lay.tiles, 1, -1), 4);
        // No-wrap from row 0 going Up returns None (moves focus to Task View strip)
        assert_eq!(step_vertical_nowrap(&lay.tiles, 1, -1), None);
        assert_eq!(step_vertical_nowrap(&lay.tiles, 1, 1), Some(4));
    }

    #[test]
    fn test_taskview_layout_two_desktops() {
        let sizes = vec![(1320, 820), (1600, 960), (1440, 900), (1200, 800)];
        let tv = compute_taskview_layout(&sizes, 1920, 1080, 3840, 2160, 2, 72);
        assert_eq!(tv.desk_tiles.len(), 2);
        assert_eq!(tv.tiles.len(), 4);
        assert!(tv.strip_h > TV_TOP + TV_NEW_H + TV_TOP);
        assert!(tv.tiles[0].y >= tv.strip_h);
    }

    #[test]
    fn test_snap_assist_free_area() {
        let wa = (0, 0, 3840, 2080);
        assert_eq!(snap_free_area("left", wa, &[]), Some((1920, 0, 1920, 2080)));
        assert_eq!(
            snap_free_area("left", wa, &[(1920, 0, 1920, 2080)]),
            None
        );
        assert_eq!(
            snap_free_area("topleft", wa, &[(1920, 0, 1920, 2080)]),
            Some((0, 1040, 1920, 1040))
        );
    }
}
