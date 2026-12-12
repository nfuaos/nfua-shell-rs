//! Window arrangement engine: Cascade, Show windows stacked, Show windows side by side,
//! and Undo (`arrange.py` parity).

use nfua_common_rs::i18n;
use x11rb::protocol::xproto::Window;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrangeKind {
    Cascade,
    Stacked,
    SideBySide,
}

impl ArrangeKind {
    pub fn undo_label(self) -> &'static str {
        match self {
            Self::Cascade => i18n::tr("Undo Cascade all windows"),
            Self::Stacked => i18n::tr("Undo Show all windows stacked"),
            Self::SideBySide => i18n::tr("Undo Show all windows side by side"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SavedWindowGeom {
    pub win: Window,
    pub frame_rect: [i32; 4],
    pub was_maximized: bool,
}

#[derive(Debug, Clone)]
pub struct ArrangeSnapshot {
    pub kind: ArrangeKind,
    pub saved: Vec<SavedWindowGeom>,
}

/// Compute target frame rectangles `[x, y, w, h]` for `count` windows inside `workarea`
/// (`[ax, ay, aw, ah]`), matching Python `arrange.py` 1:1.
///
/// Note on order:
/// - `Cascade`: returns rectangles in **bottom-to-top** order (matching reversed front-first input)
///   when called with `count` windows so the front-most window ends up on top.
///   Specifically, index `i` corresponds to the `i`-th window in the caller's front-first list!
/// - `Stacked`: column-major grid (`cols = 1` for `n <= 3`, else `ceil(n / 3)`).
/// - `SideBySide`: row-major grid (`cols = n` for `n <= 3`, else `ceil(sqrt(n))`).
pub fn compute_arrange_rects(
    kind: ArrangeKind,
    count: usize,
    workarea: [i32; 4],
    scale: f32,
) -> Vec<[i32; 4]> {
    if count == 0 {
        return Vec::new();
    }
    let [ax, ay, aw, ah] = workarea;
    let aw = aw.max(200);
    let ah = ah.max(150);

    match kind {
        ArrangeKind::Cascade => {
            let step = (30.0 * scale.max(1.0)).round() as i32;
            let cw = ((aw as f64 * 0.6) as i32).max(200).min(aw);
            let ch = ((ah as f64 * 0.6) as i32).max(150).min(ah);
            let max_steps_x = (aw - cw).max(0) / step.max(1);
            let max_steps_y = (ah - ch).max(0) / step.max(1);
            let cycle = (max_steps_x.min(max_steps_y) + 1).max(1) as usize;
            // Front-most window (index 0) gets the furthest offset (bottom-right, raised last).
            (0..count)
                .map(|i| {
                    let rev = count - 1 - i;
                    let k = (rev % cycle) as i32;
                    [ax + k * step, ay + k * step, cw, ch]
                })
                .collect()
        }
        ArrangeKind::Stacked => {
            let cols = if count <= 3 {
                1
            } else {
                (count as f64 / 3.0).ceil() as usize
            };
            let rows = (count as f64 / cols as f64).ceil() as usize;
            (0..count)
                .map(|i| {
                    let c = (i / rows) as i32;
                    let r = (i % rows) as i32;
                    let x0 = ax + aw * c / cols as i32;
                    let x1 = ax + aw * (c + 1) / cols as i32;
                    let y0 = ay + ah * r / rows as i32;
                    let y1 = ay + ah * (r + 1) / rows as i32;
                    [x0, y0, (x1 - x0).max(1), (y1 - y0).max(1)]
                })
                .collect()
        }
        ArrangeKind::SideBySide => {
            let cols = if count <= 3 {
                count
            } else {
                (count as f64).sqrt().ceil() as usize
            };
            let rows = (count as f64 / cols as f64).ceil() as usize;
            (0..count)
                .map(|i| {
                    let c = (i % cols) as i32;
                    let r = (i / cols) as i32;
                    let x0 = ax + aw * c / cols as i32;
                    let x1 = ax + aw * (c + 1) / cols as i32;
                    let y0 = ay + ah * r / rows as i32;
                    let y1 = ay + ah * (r + 1) / rows as i32;
                    [x0, y0, (x1 - x0).max(1), (y1 - y0).max(1)]
                })
                .collect()
        }
    }
}
