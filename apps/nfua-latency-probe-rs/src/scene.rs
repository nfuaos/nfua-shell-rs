//! The camera-filmable proof scene: rectangles only, in physical pixels, identical for the
//! Present and the GLX backend.
//!
//! Everything is keyed to `τ`, the VBlank the frame was *targeted* at, never to a frame counter:
//! a repeated VBlank leaves a visible gap in a photo instead of silently shifting the pattern.
//!
//! Bands, top to bottom (edges snapped as `y0 = round(H·a)`, `y1 = round(H·b)` so neighbours
//! share an edge and there are no seams at any scale):
//! 1. stats strip (10 %): 7-segment digits built from rectangles; the three error counters sit
//!    at its right end as `MISS n  LATE n  DROP n` (labels in a 5×7 pixel font on an integer
//!    grid), each value green at 0 and red as soon as it counts;
//! 2. frame cells (14 %): 16 cells, cell `τ mod 16` lit;
//! 3. binary counter (10 %): 16 bits of `τ` plus a parity block;
//! 4. sweep bar (36 %): `x = (τ·v) mod W`, tile (`w = v`) or ghost (`w = v/2`) mode;
//! 5. tear strip (15 %): 16 px columns that invert every frame;
//! 6. cursor latch (15 %): a drawn crosshair at the pointer sampled just before drawing.

/// A physical-pixel rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
    pub fn right(&self) -> i32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }
    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }
}

pub type Rgb = (u8, u8, u8);

pub const BLACK: Rgb = (0, 0, 0);
pub const WHITE: Rgb = (255, 255, 255);
pub const DIM: Rgb = (40, 40, 40);
/// The one accent colour (NFUA cyan).
pub const ACCENT: Rgb = (0x38, 0xbd, 0xf8);
pub const RED: Rgb = (0xff, 0x30, 0x30);
/// A counter that is still zero.
pub const GREEN: Rgb = (0x3d, 0xd6, 0x8c);
/// Counter labels.
pub const LABEL: Rgb = (0xa0, 0xa6, 0xb0);

/// Band boundaries as fractions of the height.
pub const BANDS: [f64; 7] = [0.0, 0.10, 0.24, 0.34, 0.70, 0.85, 1.0];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sweep {
    /// Bar width = step: one exposure shows a solid block.
    Tile,
    /// Bar width = step/2: one exposure shows evenly spaced bars.
    Ghost,
}

/// The numbers shown in the stats strip.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatsLine {
    pub frame: u64,
    pub vblanks: u64,
    pub hz_milli: u64,
    /// `FLIP`, `COPY`, `SUbC`, `drOP`, `SYnC` (7-segment friendly).
    pub mode: [u8; 4],
    pub missed: u64,
    pub late: u64,
    pub discarded: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SceneOpts {
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    pub sweep: Sweep,
    /// Whole pixels per frame (default `round(8·s)`).
    pub step: i32,
    /// Pointer in window coordinates, sampled just before drawing.
    pub pointer: Option<(i32, i32)>,
}

impl SceneOpts {
    pub fn new(width: i32, height: i32, scale: f64) -> Self {
        Self { width, height, scale, sweep: Sweep::Tile, step: default_step(scale), pointer: None }
    }
}

pub fn default_step(scale: f64) -> i32 {
    ((8.0 * scale).round() as i32).max(1)
}

/// `[y0, y1)` of band `i` (0-based).
pub fn band(height: i32, i: usize) -> (i32, i32) {
    let e = |f: f64| (f64::from(height) * f).round() as i32;
    (e(BANDS[i]), e(BANDS[i + 1]))
}

/// Snapped `[x0, x1)` of column `i` of `n` across `width`.
pub fn column(width: i32, i: i32, n: i32) -> (i32, i32) {
    let e = |k: i32| (f64::from(width) * f64::from(k) / f64::from(n)).round() as i32;
    (e(i), e(i + 1))
}

/// Pieces of `[x, x+w)` wrapped into `[0, width)`.
pub fn wrap_span(x: i64, w: i64, width: i64) -> Vec<(i32, i32)> {
    if width <= 0 || w <= 0 {
        return Vec::new();
    }
    let w = w.min(width);
    let x = x.rem_euclid(width);
    if x + w <= width {
        vec![(x as i32, (x + w) as i32)]
    } else {
        vec![(x as i32, width as i32), (0, (x + w - width) as i32)]
    }
}

/// The sweep bar pieces for target VBlank `tau`.
pub fn sweep_spans(tau: u64, step: i32, sweep: Sweep, width: i32) -> Vec<(i32, i32)> {
    let step = i64::from(step.max(1));
    let w = match sweep {
        Sweep::Tile => step,
        Sweep::Ghost => (step / 2).max(1),
    };
    let x = (i128::from(tau) * i128::from(step)).rem_euclid(i128::from(width.max(1))) as i64;
    wrap_span(x, w, i64::from(width))
}

/// 7-segment masks: bit 0 = a (top), 1 = b, 2 = c, 3 = d, 4 = e, 5 = f, 6 = g (middle).
pub fn seg_mask(ch: u8) -> u8 {
    match ch {
        b'0' | b'O' => 0x3f,
        b'1' | b'I' => 0x06,
        b'2' => 0x5b,
        b'3' => 0x4f,
        b'4' => 0x66,
        b'5' | b'S' => 0x6d,
        b'6' => 0x7d,
        b'7' => 0x07,
        b'8' => 0x7f,
        b'9' => 0x6f,
        b'-' => 0x40,
        b'A' => 0x77,
        b'b' => 0x7c,
        b'C' => 0x39,
        b'd' => 0x5e,
        b'E' => 0x79,
        b'F' => 0x71,
        b'H' => 0x76,
        b'L' => 0x38,
        b'n' => 0x54,
        b'P' => 0x73,
        b'r' => 0x50,
        b'U' => 0x3e,
        b'Y' | b'y' => 0x6e,
        _ => 0,
    }
}

/// Rectangles of one 7-segment glyph in the cell `(x, y, w, h)`.
pub fn glyph_rects(ch: u8, x: i32, y: i32, w: i32, h: i32, out: &mut Vec<Rect>) {
    let m = seg_mask(ch);
    let t = (h / 8).max(1);
    let mid = y + (h - t) / 2;
    let segs = [
        Rect::new(x, y, w, t),
        Rect::new(x + w - t, y, t, mid - y + t),
        Rect::new(x + w - t, mid, t, y + h - mid),
        Rect::new(x, y + h - t, w, t),
        Rect::new(x, mid, t, y + h - mid),
        Rect::new(x, y, t, mid - y + t),
        Rect::new(x, mid, w, t),
    ];
    for (i, r) in segs.iter().enumerate() {
        if m & (1 << i) != 0 && !r.is_empty() {
            out.push(*r);
        }
    }
}

fn push(out: &mut Vec<(Rect, Rgb)>, r: Rect, c: Rgb) {
    if !r.is_empty() {
        out.push((r, c));
    }
}

/// The text of the stats strip.
pub fn stats_text(s: &StatsLine) -> String {
    let hz = format!("{}.{:02}", s.hz_milli / 1000, (s.hz_milli % 1000) / 10);
    format!(
        "{:08} {:07} {} {} {} {} {}",
        s.frame % 100_000_000,
        s.vblanks % 10_000_000,
        hz,
        String::from_utf8_lossy(&s.mode),
        s.missed.min(9999),
        s.late.min(9999),
        s.discarded.min(9999)
    )
}

/// The left part of the strip: frame, VBlanks, Hz and mode.
pub fn stats_left(s: &StatsLine) -> String {
    let t = stats_text(s);
    t.split(' ').take(4).collect::<Vec<_>>().join(" ")
}

/// The three labelled error counters, left to right.
pub fn counters(s: &StatsLine) -> [(&'static str, u64); 3] {
    [("MISS", s.missed.min(9999)), ("LATE", s.late.min(9999)), ("DROP", s.discarded.min(9999))]
}

/// Colour of one counter value, judged on its own: green at zero, red once it counts.
pub fn counter_colour(n: u64) -> Rgb {
    if n == 0 {
        GREEN
    } else {
        RED
    }
}

/// 5×7 pixel glyphs of the counter labels (bit 4 = leftmost column).
fn label_glyph(ch: u8) -> [u8; 7] {
    match ch {
        b'A' => [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        b'D' => [0x1e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1e],
        b'E' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f],
        b'I' => [0x0e, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f],
        b'M' => [0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11],
        b'O' => [0x0e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        b'P' => [0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10],
        b'R' => [0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11],
        b'S' => [0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e],
        b'T' => [0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        _ => [0; 7],
    }
}

/// Rectangles of a label at `(x, y)` with pixel size `u` (horizontal runs merged per row).
pub fn label_rects(text: &str, x: i32, y: i32, u: i32, out: &mut Vec<Rect>) {
    for (i, ch) in text.bytes().enumerate() {
        let gx = x + i as i32 * 6 * u;
        for (row, bits) in label_glyph(ch).iter().enumerate() {
            let mut col = 0;
            while col < 5 {
                if bits & (0x10 >> col) == 0 {
                    col += 1;
                    continue;
                }
                let start = col;
                while col < 5 && bits & (0x10 >> col) != 0 {
                    col += 1;
                }
                out.push(Rect::new(gx + start * u, y + row as i32 * u, (col - start) * u, u));
            }
        }
    }
}

/// Sizes of the stats strip for glyph height `gh`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StripMetrics {
    gh: i32,
    gw: i32,
    gap: i32,
    /// Label pixel size (integer grid).
    u: i32,
}

impl StripMetrics {
    fn new(gh: i32) -> Self {
        let gw = ((f64::from(gh) * 0.5).round() as i32).max(1);
        let gap = ((f64::from(gw) * 0.4).round() as i32).max(1);
        let u = ((f64::from(gh) * 0.55 / 7.0).round() as i32).max(1);
        Self { gh, gw, gap, u }
    }
    fn dot(&self) -> i32 {
        (self.gh / 8).max(1)
    }
    fn field_w(&self, field: &str) -> i32 {
        field.bytes().map(|c| if c == b'.' { self.dot() + self.gap } else { self.gw + self.gap }).sum::<i32>() - self.gap
    }
    fn label_w(&self, label: &str) -> i32 {
        label.len() as i32 * 6 * self.u - self.u
    }
    /// `MISS n` and friends with their spacing, as one block.
    fn counters_w(&self, s: &StatsLine) -> i32 {
        let items = counters(s);
        let mut w = 0;
        for (i, (label, n)) in items.iter().enumerate() {
            if i > 0 {
                w += self.gw * 3 / 2;
            }
            w += self.label_w(label) + self.gw * 3 / 4 + self.field_w(&n.to_string());
        }
        w
    }
    fn left_w(&self, s: &StatsLine) -> i32 {
        let left = stats_left(s);
        left.split(' ').map(|f| self.field_w(f) + self.gw).sum::<i32>()
    }
}

/// The stats strip: left fields from `margin`, counters right-aligned; the glyph height shrinks
/// (whole pixels) until both fit side by side.
fn stats_strip(out: &mut Vec<(Rect, Rgb)>, w: i32, y0: i32, y1: i32, s: f64, stats: &StatsLine) {
    let margin = (12.0 * s).round() as i32;
    let mut m = StripMetrics::new(((f64::from(y1 - y0)) * 0.6).round() as i32);
    while m.gh > 8 && margin + m.left_w(stats) + m.gw + m.counters_w(stats) + margin > w {
        m = StripMetrics::new(m.gh - 1);
    }
    let gy = y0 + (y1 - y0 - m.gh) / 2;
    let mut glyphs = Vec::new();
    let mut draw_field = |out: &mut Vec<(Rect, Rgb)>, x: &mut i32, field: &str, colour: Rgb| {
        for ch in field.bytes() {
            if *x + m.gw > w {
                break;
            }
            if ch == b'.' {
                let t = m.dot();
                push(out, Rect::new(*x, gy + m.gh - t, t, t), colour);
                *x += t + m.gap;
                continue;
            }
            glyphs.clear();
            glyph_rects(ch, *x, gy, m.gw, m.gh, &mut glyphs);
            for r in &glyphs {
                push(out, *r, colour);
            }
            *x += m.gw + m.gap;
        }
    };
    let mut x = margin;
    for field in stats_left(stats).split(' ') {
        draw_field(out, &mut x, field, WHITE);
        x += m.gw - m.gap;
    }
    let mut x = (w - margin - m.counters_w(stats)).max(x);
    let ly = gy + (m.gh - 7 * m.u) / 2;
    let mut rects = Vec::new();
    for (i, (label, n)) in counters(stats).iter().enumerate() {
        if i > 0 {
            x += m.gw * 3 / 2;
        }
        rects.clear();
        label_rects(label, x, ly, m.u, &mut rects);
        for r in &rects {
            if r.right() <= w {
                push(out, *r, LABEL);
            }
        }
        x += m.label_w(label) + m.gw * 3 / 4;
        draw_field(out, &mut x, &n.to_string(), counter_colour(*n));
        x -= m.gap;
    }
}

/// The whole scene for target VBlank `tau`, back to front.
pub fn scene(tau: u64, opts: &SceneOpts, stats: &StatsLine) -> Vec<(Rect, Rgb)> {
    let (w, h, s) = (opts.width.max(1), opts.height.max(1), opts.scale.max(0.5));
    let mut out: Vec<(Rect, Rgb)> = Vec::with_capacity(256);
    push(&mut out, Rect::new(0, 0, w, h), BLACK);

    // 1. Stats strip.
    let (y0, y1) = band(h, 0);
    stats_strip(&mut out, w, y0, y1, s, stats);

    // 2. Frame cells.
    let (y0, y1) = band(h, 1);
    let gut = (2.0 * s).round().max(1.0) as i32;
    for i in 0..16 {
        let (x0, x1) = column(w, i, 16);
        let lit = tau % 16 == i as u64;
        push(&mut out, Rect::new(x0, y0, x1 - x0 - gut, y1 - y0 - gut), if lit { WHITE } else { DIM });
    }

    // 3. Binary counter: 16 bits of tau (MSB first) and a parity block.
    let (y0, y1) = band(h, 2);
    let bits = (tau & 0xffff) as u16;
    for i in 0..17 {
        let (x0, x1) = column(w, i, 17);
        let colour = if i == 16 {
            if bits.count_ones() % 2 == 1 { ACCENT } else { DIM }
        } else if bits & (1 << (15 - i)) != 0 {
            WHITE
        } else {
            DIM
        };
        push(&mut out, Rect::new(x0, y0, x1 - x0 - gut, y1 - y0 - gut), colour);
    }

    // 4. Sweep bar.
    let (y0, y1) = band(h, 3);
    for (a, b) in sweep_spans(tau, opts.step, opts.sweep, w) {
        push(&mut out, Rect::new(a, y0, b - a, y1 - y0), WHITE);
    }

    // 5. Tear strip: columns invert every frame.
    let (y0, y1) = band(h, 4);
    let cw = (16.0 * s).round().max(1.0) as i32;
    let mut j = 0i64;
    let mut x = 0;
    while x < w {
        let x1 = (x + cw).min(w);
        if (j + tau as i64) % 2 == 0 {
            push(&mut out, Rect::new(x, y0, x1 - x, y1 - y0), WHITE);
        }
        x = x1;
        j += 1;
    }

    // 6. Cursor latch.
    let (y0, y1) = band(h, 5);
    if let Some((px, _py)) = opts.pointer {
        let t = (2.0 * s).round().max(1.0) as i32;
        let px = px.clamp(0, w - 1);
        push(&mut out, Rect::new((px - t / 2).clamp(0, (w - t).max(0)), y0, t.min(w), y1 - y0), ACCENT);
        let arm = (24.0 * s).round() as i32;
        let cy = (y0 + y1) / 2;
        let left = (px - arm).max(0);
        push(&mut out, Rect::new(left, cy - t / 2, (px + arm).min(w) - left, t), ACCENT);
    }
    out
}

/// Camera helper: bars one exposure of `shutter_s` shows at `hz`.
pub fn bars_per_exposure(hz: f64, shutter_s: f64) -> f64 {
    hz * shutter_s
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCALES: [f64; 5] = [1.0, 1.25, 1.5, 1.75, 2.0];

    #[test]
    fn bands_share_edges_and_cover_the_screen() {
        for &s in &SCALES {
            for h in [768, 1080, 1350, 1620, 2160, 777] {
                let mut prev = 0;
                for i in 0..6 {
                    let (a, b) = band(h, i);
                    assert_eq!(a, prev, "h {h} s {s} band {i}");
                    assert!(b > a);
                    prev = b;
                }
                assert_eq!(prev, h);
            }
        }
        for w in [1366, 1920, 2560, 3840, 1001] {
            let mut prev = 0;
            for i in 0..16 {
                let (a, b) = column(w, i, 16);
                assert_eq!(a, prev);
                prev = b;
            }
            assert_eq!(prev, w);
        }
    }

    #[test]
    fn nothing_leaves_the_screen_at_any_scale() {
        for &s in &SCALES {
            let (w, h) = ((1920.0 * s / 1.0) as i32, (1080.0 * s) as i32);
            let mut o = SceneOpts::new(w, h, s);
            o.pointer = Some((w + 50, 10));
            let stats = StatsLine {
                frame: 123_456_789,
                vblanks: 99_999_999,
                hz_milli: 143_999,
                mode: *b"FLIP",
                missed: 12_345,
                late: 1,
                discarded: 0,
            };
            for tau in [0u64, 1, 15, 16, 65_535, 65_536, u64::MAX / 3] {
                for sweep in [Sweep::Tile, Sweep::Ghost] {
                    o.sweep = sweep;
                    for (r, _) in scene(tau, &o, &stats) {
                        assert!(!r.is_empty());
                        assert!(r.x >= 0 && r.y >= 0 && r.right() <= w && r.bottom() <= h, "{r:?} s {s} tau {tau}");
                    }
                }
            }
        }
    }

    /// Exposure count per sweep column over the VBlanks a camera saw.
    fn expose(shown: &[u64], step: i32, sweep: Sweep, width: i32) -> Vec<u32> {
        let mut acc = vec![0u32; width as usize];
        for &tau in shown {
            for (a, b) in sweep_spans(tau, step, sweep, width) {
                for c in &mut acc[a as usize..b as usize] {
                    *c += 1;
                }
            }
        }
        acc
    }

    #[test]
    fn tile_mode_has_no_gaps_across_frames_even_through_the_wrap() {
        for &s in &SCALES {
            let step = default_step(s);
            let width = 1000; // not a multiple of most steps
            let n = (width / step) as u64;
            for start in [0u64, 7, 123] {
                let shown: Vec<u64> = (start..start + n).collect();
                let acc = expose(&shown, step, Sweep::Tile, width);
                let lit = acc.iter().filter(|&&c| c > 0).count() as i32;
                assert_eq!(lit, n as i32 * step, "s {s} start {start}");
                assert!(acc.iter().all(|&c| c <= 1));
                // The lit columns form one contiguous run (cyclically).
                let edges = (0..width as usize).filter(|&i| (acc[i] > 0) != (acc[(i + 1) % width as usize] > 0)).count();
                assert!(edges <= 2, "s {s} start {start}: {edges} edges");
            }
        }
    }

    #[test]
    fn one_skip_gives_one_gap_and_one_double_bright_slot() {
        let step = 16;
        let width = 3840;
        // VBlank 5 repeats frame 4; frame 5 is never shown, frame 6 lands on its own VBlank.
        let shown = [0u64, 1, 2, 3, 4, 4, 6, 7, 8, 9];
        let acc = expose(&shown, step, Sweep::Tile, width);
        let doubled: Vec<usize> = (0..width as usize).filter(|&i| acc[i] == 2).collect();
        let gap: Vec<usize> = (0..10 * step as usize).filter(|&i| acc[i] == 0).collect();
        assert_eq!(doubled, (4 * 16..5 * 16).collect::<Vec<_>>());
        assert_eq!(gap, (5 * 16..6 * 16).collect::<Vec<_>>());
    }

    #[test]
    fn ghost_mode_shows_evenly_spaced_bars() {
        let acc = expose(&[0, 1, 2, 3], 8, Sweep::Ghost, 100);
        let lit: Vec<usize> = (0..100).filter(|&i| acc[i] > 0).collect();
        assert_eq!(lit, vec![0, 1, 2, 3, 8, 9, 10, 11, 16, 17, 18, 19, 24, 25, 26, 27]);
        assert!((bars_per_exposure(144.0, 1.0 / 30.0) - 4.8).abs() < 1e-9);
    }

    #[test]
    fn cells_counter_and_tear_strip_follow_tau() {
        let o = SceneOpts::new(1600, 900, 1.0);
        let st = StatsLine::default();
        let lit_cell = |tau: u64| {
            let (y0, _) = band(900, 1);
            scene(tau, &o, &st).into_iter().filter(|(r, c)| r.y == y0 && *c == WHITE).map(|(r, _)| r.x).collect::<Vec<_>>()
        };
        assert_eq!(lit_cell(0), vec![0]);
        assert_eq!(lit_cell(17), vec![100]);
        let bits = |tau: u64| {
            let (y0, _) = band(900, 2);
            scene(tau, &o, &st).into_iter().filter(|(r, c)| r.y == y0 && *c != DIM).count()
        };
        assert_eq!(bits(0b1011), 3 + 1, "three bits and an odd parity block");
        assert_eq!(bits(0b11), 2);
        let tear = |tau: u64| {
            let (y0, _) = band(900, 4);
            scene(tau, &o, &st).into_iter().filter(|(r, c)| r.y == y0 && *c == WHITE).map(|(r, _)| r.x).collect::<Vec<_>>()
        };
        let (a, b) = (tear(10), tear(11));
        assert_eq!(a.len() + b.len(), 100);
        assert!(a.iter().all(|x| !b.contains(x)), "the strip inverts every frame");
    }

    #[test]
    fn seven_segment_text() {
        let s = StatsLine { frame: 42, vblanks: 7, hz_milli: 144_000, mode: *b"COPY", missed: 0, late: 0, discarded: 3 };
        assert_eq!(stats_text(&s), "00000042 0000007 144.00 COPY 0 0 3");
        for ch in b"0123456789-FLIPCOPYSUbCdrOPSYnCAEH".iter() {
            assert_ne!(seg_mask(*ch), 0, "{}", *ch as char);
        }
        let mut v = Vec::new();
        glyph_rects(b'8', 0, 0, 10, 20, &mut v);
        assert_eq!(v.len(), 7);
        v.clear();
        glyph_rects(b'1', 0, 0, 10, 20, &mut v);
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn each_counter_is_labelled_and_coloured_on_its_own() {
        assert_eq!(counter_colour(0), GREEN);
        assert_eq!(counter_colour(1), RED);
        assert_eq!(counter_colour(9999), RED);
        for label in ["MISS", "LATE", "DROP"] {
            for ch in label.bytes() {
                assert_ne!(label_glyph(ch), [0; 7], "{}", ch as char);
            }
        }
        let st = StatsLine { frame: 1, vblanks: 1, hz_milli: 144_000, mode: *b"FLIP", missed: 0, late: 3, discarded: 0 };
        assert_eq!(counters(&st), [("MISS", 0), ("LATE", 3), ("DROP", 0)]);
        for &(w, h, s) in &[(1920, 1080, 1.0), (2400, 1350, 1.25), (2880, 1620, 1.5), (3360, 1890, 1.75), (3840, 2160, 2.0), (1366, 768, 1.0)] {
            let o = SceneOpts::new(w, h, s);
            let (y0, y1) = band(h, 0);
            let strip: Vec<(Rect, Rgb)> = scene(0, &o, &st).into_iter().filter(|(r, _)| r.y >= y0 && r.bottom() <= y1 && r.h < y1 - y0).collect();
            let xs = |c: Rgb| strip.iter().filter(|(_, k)| *k == c).map(|(r, _)| r.x).collect::<Vec<_>>();
            let (red, green, label) = (xs(RED), xs(GREEN), xs(LABEL));
            // '3' has five segments, each '0' six.
            assert_eq!(red.len(), 5, "{w}x{h}: only LATE is red");
            assert_eq!(green.len(), 12, "{w}x{h}: MISS and DROP stay green at zero");
            assert!(!label.is_empty());
            let red_min = *red.iter().min().unwrap();
            let red_max = *red.iter().max().unwrap();
            assert!(green.iter().filter(|&&x| x < red_min).count() == 6 && green.iter().filter(|&&x| x > red_max).count() == 6);
            // Every label pixel is on the integer grid and right of the left fields.
            assert!(label.iter().all(|&x| x > w / 3), "{w}x{h}: counters sit at the right end");
            assert!(strip.iter().all(|(r, _)| r.right() <= w - (12.0 * s).round() as i32), "{w}x{h}: inside the right margin");
        }
    }

    #[test]
    fn a_full_strip_still_fits_at_every_size() {
        let st = StatsLine { frame: 99_999_999, vblanks: 9_999_999, hz_milli: 239_999, mode: *b"SUbC", missed: 9999, late: 9999, discarded: 9999 };
        for &(w, h, s) in &[(1280, 720, 1.0), (1366, 768, 1.0), (1920, 1080, 1.0), (2560, 1440, 1.25), (3840, 2160, 2.0), (3840, 2160, 1.0)] {
            let o = SceneOpts::new(w, h, s);
            let (y0, y1) = band(h, 0);
            let strip: Vec<(Rect, Rgb)> = scene(0, &o, &st).into_iter().filter(|(r, _)| r.y >= y0 && r.bottom() <= y1 && r.h < y1 - y0).collect();
            // All 4 × "9999" digits are drawn (none clipped away): 9 has six segments.
            assert_eq!(strip.iter().filter(|(_, c)| *c == RED).count(), 3 * 4 * 6, "{w}x{h}");
            assert!(strip.iter().all(|(r, _)| r.x >= 0 && r.right() <= w));
        }
    }

    /// Writes the 4K 200 % strip to `$NFUA_PROBE_SHOT_DIR/proof-strip.png` when asked (visual check).
    #[test]
    fn strip_shot_on_request() {
        let Some(dir) = std::env::var_os("NFUA_PROBE_SHOT_DIR").map(std::path::PathBuf::from) else { return };
        let (w, h) = (3840, 2160);
        let st = StatsLine { frame: 4321, vblanks: 4320, hz_milli: 144_000, mode: *b"FLIP", missed: 4, late: 0, discarded: 12 };
        let (_, y1) = band(h, 0);
        let mut surf = nfua_common_rs::shm_surface::ShmSurface::new_offscreen(w as u32, (y1 * 2) as u32);
        for (r, c) in scene(7, &SceneOpts::new(w, h, 2.0), &st) {
            if r.y < y1 * 2 {
                surf.fill_rect(r.x, r.y, r.w, r.h.min(y1 * 2 - r.y), c);
            }
        }
        let _ = std::fs::create_dir_all(&dir);
        surf.save_png(&dir.join("proof-strip.png")).unwrap();
    }
}
