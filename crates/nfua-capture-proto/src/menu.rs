//! Alt+Z control bar geometry, shared by the layer (draws it inside the game's swapchain) and
//! the daemon (hit-tests the virtual cursor), so both always agree to the pixel.
//!
//! Strict 90-degree corners, logical sizes scaled by the swapchain size, every edge snapped with
//! `x0 = (lx * s).round()`, `x1 = ((lx + lw) * s).round()` so fractional scales never seam.

/// The cards, left to right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Card {
    Replay,
    SaveReplay,
    Record,
    Hud,
    Shot,
    Mic,
    Clips,
    Settings,
    Close,
}

impl Card {
    pub const ALL: [Card; 9] = [
        Card::Replay,
        Card::SaveReplay,
        Card::Record,
        Card::Hud,
        Card::Shot,
        Card::Mic,
        Card::Clips,
        Card::Settings,
        Card::Close,
    ];

    pub fn index(self) -> usize {
        Card::ALL.iter().position(|&c| c == self).unwrap_or(0)
    }

    pub fn from_index(i: u32) -> Option<Card> {
        Card::ALL.get(i as usize).copied()
    }

    /// Card title (the in-game atlas is ASCII).
    pub fn title(self) -> &'static str {
        match self {
            Card::Replay => "INSTANT REPLAY",
            Card::SaveReplay => "SAVE REPLAY",
            Card::Record => "RECORD",
            Card::Hud => "PERF HUD",
            Card::Shot => "SCREENSHOT",
            Card::Mic => "MIC",
            Card::Clips => "CAPTURES",
            Card::Settings => "SETTINGS",
            Card::Close => "CLOSE",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

/// Logical (100 %) sizes.
const CARD_W: f32 = 116.0;
const CARD_H: f32 = 62.0;
const GAP: f32 = 6.0;
const PAD: f32 = 10.0;
const TITLE_H: f32 = 28.0;
const MARGIN_BOTTOM: f32 = 56.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MenuGeom {
    /// Scale in permille (also the font atlas level).
    pub scale_milli: u32,
    /// Bar size in swapchain pixels.
    pub w: i32,
    pub h: i32,
    /// Bar position in the swapchain.
    pub x: i32,
    pub y: i32,
    /// Card rectangles relative to the bar.
    pub cards: [Rect; 9],
    pub title_h: i32,
    pub border: i32,
}

fn logical_w(cols: usize) -> f32 {
    PAD * 2.0 + cols as f32 * CARD_W + (cols as f32 - 1.0) * GAP
}

/// Cards per row: one row when it fits, else 5 or 3 per row (small windows).
pub fn columns(sw: u32, milli: u32) -> usize {
    [9, 5, 3].into_iter().find(|&c| logical_w(c) * milli as f32 / 1000.0 <= sw as f32).unwrap_or(3)
}

/// Scale for a swapchain: 4K 200 %, 1440p 150 %, 1080p 125 % (only if one row fits), else 100 %.
pub fn scale_milli(sw: u32, sh: u32) -> u32 {
    let logical_w = |m: u32| (logical_w(9) * m as f32 / 1000.0) as u32;
    let want = if sh >= 2160 {
        2000
    } else if sh >= 1440 {
        1500
    } else if sh >= 1080 {
        1250
    } else {
        1000
    };
    [want, 1750, 1500, 1250, 1000].into_iter().filter(|&m| m <= want).find(|&m| logical_w(m) <= sw).unwrap_or(1000)
}

fn snap(l: f32, s: f32) -> i32 {
    (l * s).round() as i32
}

/// Edge-snapped rectangle of a logical box.
fn rect(lx: f32, ly: f32, lw: f32, lh: f32, s: f32) -> Rect {
    let (x0, y0) = (snap(lx, s), snap(ly, s));
    Rect { x: x0, y: y0, w: snap(lx + lw, s) - x0, h: snap(ly + lh, s) - y0 }
}

pub fn geom(sw: u32, sh: u32) -> MenuGeom {
    let m = scale_milli(sw, sh);
    let s = m as f32 / 1000.0;
    let cols = columns(sw, m);
    let rows = 9_usize.div_ceil(cols);
    let lw = logical_w(cols);
    let lh = PAD * 2.0 + TITLE_H + rows as f32 * CARD_H + (rows as f32 - 1.0) * GAP;
    let mut cards = [Rect::default(); 9];
    for (i, c) in cards.iter_mut().enumerate() {
        let (col, row) = ((i % cols) as f32, (i / cols) as f32);
        *c = rect(PAD + col * (CARD_W + GAP), PAD + TITLE_H + row * (CARD_H + GAP), CARD_W, CARD_H, s);
    }
    let (w, h) = (snap(lw, s), snap(lh, s));
    let x = (sw as i32 - w).max(0) / 2;
    let y = (sh as i32 - h - snap(MARGIN_BOTTOM, s)).max(0);
    MenuGeom { scale_milli: m, w, h, x, y, cards, title_h: snap(TITLE_H, s), border: (s.round() as i32).max(1) }
}

impl MenuGeom {
    /// Card under a swapchain-space point.
    pub fn hit(&self, x: i32, y: i32) -> Option<Card> {
        let (bx, by) = (x - self.x, y - self.y);
        self.cards.iter().position(|r| r.contains(bx, by)).and_then(|i| Card::from_index(i as u32))
    }

    /// Clamp a swapchain-space cursor into the bar (the cursor is drawn only inside it).
    pub fn clamp(&self, x: i32, y: i32) -> (i32, i32) {
        (x.clamp(self.x, self.x + self.w - 1), y.clamp(self.y, self.y + self.h - 1))
    }

    /// Centre of a card in swapchain space (keyboard navigation moves the cursor there).
    pub fn centre(&self, c: Card) -> (i32, i32) {
        let r = self.cards[c.index()];
        (self.x + r.x + r.w / 2, self.y + r.y + r.h / 2)
    }
}

/// Pack a cursor position for `UiState::cursor_xy`.
pub fn pack_xy(x: i32, y: i32) -> u64 {
    ((x.max(0) as u64) << 32) | y.max(0) as u64
}

pub fn unpack_xy(v: u64) -> (i32, i32) {
    ((v >> 32) as i32, (v & 0xffff_ffff) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_follow_the_swapchain_and_always_fit() {
        assert_eq!(scale_milli(3840, 2160), 2000);
        assert_eq!(scale_milli(2560, 1440), 1500);
        assert_eq!(scale_milli(1920, 1080), 1250);
        assert_eq!(scale_milli(1366, 768), 1000);
        assert_eq!(scale_milli(1280, 2160), 1000, "portrait/narrow falls back until it fits");
        for (w, h) in [(3840, 2160), (2560, 1440), (1920, 1080), (1366, 768), (1280, 720)] {
            let g = geom(w, h);
            assert!(g.x >= 0 && g.x + g.w <= w as i32, "{w}x{h}");
            assert!(g.y >= 0 && g.y + g.h <= h as i32);
        }
    }

    #[test]
    fn fractional_edges_never_gap_or_overlap() {
        let g = geom(2560, 1440); // 150 %
        for pair in g.cards.windows(2) {
            let gap = pair[1].x - (pair[0].x + pair[0].w);
            assert_eq!(gap, 9, "6 px * 1.5, identical between every card");
        }
        let widths: Vec<i32> = g.cards.iter().map(|c| c.w).collect();
        assert!(widths.iter().all(|&w| (173..=175).contains(&w)), "{widths:?}");
        assert!(g.border >= 1);
    }

    #[test]
    fn small_windows_wrap_the_cards() {
        assert_eq!(columns(1920, 1000), 9);
        assert_eq!(columns(800, 1000), 5);
        assert_eq!(columns(500, 1000), 3);
        let g = geom(500, 500);
        assert!(g.w <= 500 && g.h <= 500, "{}x{}", g.w, g.h);
        for c in Card::ALL {
            let (x, y) = g.centre(c);
            assert_eq!(g.hit(x, y), Some(c));
        }
    }

    #[test]
    fn hit_test_and_clamp_agree_with_card_centres() {
        let g = geom(3840, 2160);
        for c in Card::ALL {
            let (x, y) = g.centre(c);
            assert_eq!(g.hit(x, y), Some(c));
        }
        assert_eq!(g.hit(0, 0), None);
        let (cx, cy) = g.clamp(-100, 99_999);
        assert!(cx == g.x && cy == g.y + g.h - 1);
        assert_eq!(unpack_xy(pack_xy(1234, 567)), (1234, 567));
    }
}
