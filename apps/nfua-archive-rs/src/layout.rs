//! Window geometry in logical pixels, snapped edge by edge to the physical grid.
//!
//! Every band (toolbar, address bar, tree, splitter, list, status bar) starts exactly where the
//! previous one ends, so at 125/150/175 % there is never a 1-px seam or overlap between them.

use nfua_common_rs::snap::{snap, snap_border, snap_rect};

/// Physical `(x, y, w, h)`.
pub type R = (i32, i32, i32, i32);

pub const TOOLBAR_H: f32 = 40.0;
pub const ADDRESS_H: f32 = 28.0;
pub const TREE_W: f32 = 220.0;
pub const SPLIT_W: f32 = 4.0;
pub const HEADER_H: f32 = 24.0;
pub const ROW_H: f32 = 22.0;
pub const STATUS_H: f32 = 24.0;
pub const MIN_W: f32 = 640.0;
pub const MIN_H: f32 = 420.0;
pub const DEFAULT_W: f32 = 900.0;
pub const DEFAULT_H: f32 = 600.0;
const SEARCH_W: f32 = 200.0;
/// Right-hand list columns: Size, Packed, Modified, lock.
const COL_SIZE: f32 = 84.0;
const COL_PACKED: f32 = 84.0;
const COL_MTIME: f32 = 136.0;
const COL_LOCK: f32 = 24.0;

pub fn sr(lx: f32, ly: f32, lw: f32, lh: f32, s: f32) -> R {
    let r = snap_rect(lx, ly, lw, lh, s);
    (r[0], r[1], r[2], r[3])
}

pub fn contains(r: R, x: i32, y: i32) -> bool {
    x >= r.0 && x < r.0 + r.2 && y >= r.1 && y < r.1 + r.3
}

/// Everything the painter and the hit tests need.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub s: f32,
    /// Logical window size.
    pub wl: f32,
    pub hl: f32,
    /// Uniform border width.
    pub b: i32,
    pub toolbar: R,
    pub buttons: [R; 4],
    pub search: R,
    pub address: R,
    pub crumb: R,
    pub tree: R,
    pub splitter: R,
    pub list: R,
    pub header: R,
    /// Name, Size, Packed, Modified, lock: horizontal extents (y and h are the header's).
    pub cols: [R; 5],
    pub status: R,
    body_top: f32,
    rows_top: f32,
    body_bottom: f32,
}

impl Layout {
    /// Lay out a `w` x `h` physical window at scale `s`; `btn_w` are the toolbar buttons'
    /// logical widths.
    pub fn new(w: i32, h: i32, s: f32, btn_w: [f32; 4]) -> Self {
        let wl = w as f32 / s;
        let hl = h as f32 / s;
        let mut buttons = [(0, 0, 0, 0); 4];
        let mut x = 8.0;
        for (i, bw) in btn_w.into_iter().enumerate() {
            buttons[i] = sr(x, 6.0, bw, 28.0, s);
            x += bw + 4.0;
        }
        let search_w = SEARCH_W.min((wl - x - 16.0).max(80.0));
        let body_top = TOOLBAR_H + ADDRESS_H;
        let body_bottom = hl - STATUS_H;
        let list_x = TREE_W + SPLIT_W;
        let list_w = wl - list_x;
        let right = [COL_SIZE, COL_PACKED, COL_MTIME, COL_LOCK];
        let name_w = (list_w - right.iter().sum::<f32>()).max(60.0);
        let mut cols = [(0, 0, 0, 0); 5];
        let mut cx = list_x;
        for (i, cw) in std::iter::once(name_w).chain(right).enumerate() {
            cols[i] = sr(cx, body_top, cw, HEADER_H, s);
            cx += cw;
        }
        Self {
            s,
            wl,
            hl,
            b: snap_border(1.0, s),
            toolbar: sr(0.0, 0.0, wl, TOOLBAR_H, s),
            buttons,
            search: sr(wl - 8.0 - search_w, 7.0, search_w, 26.0, s),
            address: sr(0.0, TOOLBAR_H, wl, ADDRESS_H, s),
            crumb: sr(8.0, TOOLBAR_H + 3.0, wl - 16.0, ADDRESS_H - 6.0, s),
            tree: sr(0.0, body_top, TREE_W, body_bottom - body_top, s),
            splitter: sr(TREE_W, body_top, SPLIT_W, body_bottom - body_top, s),
            list: sr(list_x, body_top, list_w, body_bottom - body_top, s),
            header: sr(list_x, body_top, list_w, HEADER_H, s),
            cols,
            status: sr(0.0, body_bottom, wl, STATUS_H, s),
            body_top,
            rows_top: body_top + HEADER_H,
            body_bottom,
        }
    }

    /// Rows of the list that fit completely.
    pub fn list_rows(&self) -> usize {
        ((self.body_bottom - self.rows_top) / ROW_H).floor().max(0.0) as usize
    }

    /// Row `i` (counted from the first visible one) across the list.
    pub fn list_row(&self, i: usize) -> R {
        sr(TREE_W + SPLIT_W, self.rows_top + i as f32 * ROW_H, self.wl - TREE_W - SPLIT_W, ROW_H, self.s)
    }

    /// Visible list row under a physical point.
    pub fn list_row_at(&self, x: i32, y: i32) -> Option<usize> {
        if !contains(self.list, x, y) || y < snap(self.rows_top, self.s) {
            return None;
        }
        (0..self.list_rows()).find(|&i| contains(self.list_row(i), x, y))
    }

    /// Rows of the folder tree that fit completely.
    pub fn tree_rows(&self) -> usize {
        ((self.body_bottom - self.body_top - 4.0) / ROW_H).floor().max(0.0) as usize
    }

    pub fn tree_row(&self, i: usize) -> R {
        sr(0.0, self.body_top + 4.0 + i as f32 * ROW_H, TREE_W, ROW_H, self.s)
    }

    pub fn tree_row_at(&self, x: i32, y: i32) -> Option<usize> {
        if !contains(self.tree, x, y) {
            return None;
        }
        (0..self.tree_rows()).find(|&i| contains(self.tree_row(i), x, y))
    }

    /// Logical x of a tree row's expander at `depth`.
    pub fn tree_indent(&self, depth: usize) -> f32 {
        8.0 + depth as f32 * 14.0
    }
}

/// Physical window size for a logical size, never under the minimum.
pub fn window_size(s: f32, wl: f32, hl: f32) -> (i32, i32) {
    (snap(wl.max(MIN_W), s), snap(hl.max(MIN_H), s))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCALES: [f32; 5] = [1.0, 1.25, 1.5, 1.75, 2.0];

    #[test]
    fn bands_touch_without_seams_at_every_scale() {
        for s in SCALES {
            let (w, h) = window_size(s, DEFAULT_W, DEFAULT_H);
            assert_eq!((w, h), (snap(900.0, s), snap(600.0, s)));
            let l = Layout::new(w, h, s, [80.0, 90.0, 60.0, 50.0]);
            assert_eq!(l.toolbar.1 + l.toolbar.3, l.address.1, "scale {s}");
            assert_eq!(l.address.1 + l.address.3, l.tree.1);
            assert_eq!(l.tree.0 + l.tree.2, l.splitter.0);
            assert_eq!(l.splitter.0 + l.splitter.2, l.list.0);
            assert_eq!(l.list.0 + l.list.2, w);
            assert_eq!(l.list.1 + l.list.3, l.status.1);
            assert_eq!(l.status.1 + l.status.3, h);
            assert_eq!(l.toolbar.2, w);
            // Columns tile the list exactly.
            assert_eq!(l.cols[0].0, l.list.0);
            for i in 1..5 {
                assert_eq!(l.cols[i - 1].0 + l.cols[i - 1].2, l.cols[i].0);
            }
            assert_eq!(l.cols[4].0 + l.cols[4].2, w);
            // Rows tile too, and the last full row stays above the status bar.
            for i in 1..l.list_rows() {
                let (a, b) = (l.list_row(i - 1), l.list_row(i));
                assert_eq!(a.1 + a.3, b.1);
            }
            let last = l.list_row(l.list_rows() - 1);
            assert!(last.1 + last.3 <= l.status.1);
            assert_eq!(l.list_row(0).1, l.header.1 + l.header.3);
            assert_eq!(l.list_row_at(l.list.0 + 3, l.list_row(2).1 + 1), Some(2));
            assert_eq!(l.list_row_at(l.list.0 + 3, l.header.1 + 1), None);
            assert_eq!(l.tree_row_at(3, l.tree_row(1).1), Some(1));
            assert_eq!(l.b, ((s).round() as i32).max(1));
            // Toolbar buttons sit inside the toolbar and left of the search field.
            assert!(l.buttons[3].0 + l.buttons[3].2 < l.search.0);
            assert!(l.search.0 + l.search.2 < w);
        }
    }

    #[test]
    fn minimum_size_still_lays_out() {
        let (w, h) = window_size(1.5, 100.0, 100.0);
        assert_eq!((w, h), (snap(640.0, 1.5), snap(420.0, 1.5)));
        let l = Layout::new(w, h, 1.5, [80.0, 90.0, 60.0, 50.0]);
        assert!(l.cols[0].2 > 0);
        assert!(l.list_rows() >= 10);
    }
}
