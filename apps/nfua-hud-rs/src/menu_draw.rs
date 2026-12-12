//! The capture daemon's Alt+Z control bar and toasts, drawn by the layer's background thread
//! into the overlay texture (inside the game's swapchain: no X11 window, FLIP untouched).
//!
//! Hard pixels only: 1-bit glyphs from the HUD atlases, solid fills, strict 90-degree corners,
//! geometry from `nfua_capture_proto::menu` (the daemon hit-tests the very same rectangles).

use std::sync::atomic::Ordering;

use nfua_capture_proto::ctl::{self, CtlPage};
use nfua_capture_proto::menu::{self, Card, MenuGeom, Rect};

use crate::config::HudPosition;
use crate::font_atlas::{atlas_at, glyph_in, FontTier};
use crate::upload::HudLayoutInfo;

const BG: [u8; 4] = [14, 17, 24, 242];
const EDGE: [u8; 4] = [56, 182, 255, 255];
const CARD: [u8; 4] = [24, 29, 38, 255];
const CARD_EDGE: [u8; 4] = [44, 52, 66, 255];
const CARD_HOVER: [u8; 4] = [26, 46, 64, 255];
const TEXT: [u8; 4] = [244, 247, 252, 255];
const MUTED: [u8; 4] = [128, 140, 160, 255];
const ON: [u8; 4] = [46, 230, 107, 255];
const REC: [u8; 4] = [255, 72, 72, 255];
const AMBER: [u8; 4] = [245, 166, 35, 255];

pub struct Frame {
    pub rgba: Vec<u8>,
    pub layout: HudLayoutInfo,
}

struct Canvas {
    buf: Vec<u8>,
    w: i32,
    h: i32,
}

impl Canvas {
    fn new(w: i32, h: i32) -> Self {
        Self { buf: vec![0; (w.max(1) * h.max(1) * 4) as usize], w: w.max(1), h: h.max(1) }
    }

    fn fill(&mut self, r: Rect, c: [u8; 4]) {
        let (x0, y0) = (r.x.max(0), r.y.max(0));
        let (x1, y1) = ((r.x + r.w).min(self.w), (r.y + r.h).min(self.h));
        for y in y0..y1 {
            for x in x0..x1 {
                let o = ((y * self.w + x) * 4) as usize;
                self.buf[o..o + 4].copy_from_slice(&c);
            }
        }
    }

    /// Square-cornered outline, `b` pixels wide.
    fn frame(&mut self, r: Rect, b: i32, c: [u8; 4]) {
        self.fill(Rect { x: r.x, y: r.y, w: r.w, h: b }, c);
        self.fill(Rect { x: r.x, y: r.y + r.h - b, w: r.w, h: b }, c);
        self.fill(Rect { x: r.x, y: r.y, w: b, h: r.h }, c);
        self.fill(Rect { x: r.x + r.w - b, y: r.y, w: b, h: r.h }, c);
    }

    fn text_w(tier: FontTier, milli: u32, s: &str) -> i32 {
        let (_, glyphs, _) = atlas_at(tier, milli);
        s.chars().map(|c| glyph_in(glyphs, c).advance as i32).sum()
    }

    /// `y` = line top.
    fn text(&mut self, tier: FontTier, milli: u32, mut x: i32, y: i32, s: &str, c: [u8; 4]) {
        let (_, glyphs, bits) = atlas_at(tier, milli);
        for ch in s.chars() {
            let g = glyph_in(glyphs, ch);
            let (gw, gh) = (g.w as i32, g.h as i32);
            let rb = (gw + 7) / 8;
            for yy in 0..gh {
                for xx in 0..gw {
                    let byte = bits[g.offset as usize + (yy * rb + xx / 8) as usize];
                    if byte & (1 << (xx & 7)) != 0 {
                        let (px, py) = (x + g.x_off as i32 + xx, y + g.y_off as i32 + yy);
                        if px >= 0 && py >= 0 && px < self.w && py < self.h {
                            let o = ((py * self.w + px) * 4) as usize;
                            self.buf[o..o + 4].copy_from_slice(&c);
                        }
                    }
                }
            }
            x += g.advance as i32;
        }
    }

    fn text_centered(&mut self, tier: FontTier, milli: u32, r: Rect, y: i32, s: &str, c: [u8; 4]) {
        let w = Self::text_w(tier, milli, s);
        self.text(tier, milli, r.x + (r.w - w) / 2, y, s, c);
    }
}

const LOGO_BLUE: [u8; 4] = [0x38, 0xbd, 0xf8, 255];
const LOGO_GOLD: [u8; 4] = [0xff, 0xd7, 0x00, 255];

/// The NFUA 3x3 emblem: 8 cyan outer squares and a gold centre, strict 90-degree corners.
fn logo(cv: &mut Canvas, x: i32, y: i32, cell: i32, gap: i32) {
    for row in 0..3 {
        for col in 0..3 {
            let c = if row == 1 && col == 1 { LOGO_GOLD } else { LOGO_BLUE };
            cv.fill(Rect { x: x + col * (cell + gap), y: y + row * (cell + gap), w: cell, h: cell }, c);
        }
    }
}

/// Arrow cursor drawn on an integer pixel grid (`px` = one cursor pixel in swapchain pixels).
const ARROW: [&str; 16] = [
    "X           ",
    "XX          ",
    "X.X         ",
    "X..X        ",
    "X...X       ",
    "X....X      ",
    "X.....X     ",
    "X......X    ",
    "X.......X   ",
    "X........X  ",
    "X.....XXXXX ",
    "X..X..X     ",
    "X.X X..X    ",
    "XX  X..X    ",
    "X    X..X   ",
    "      XX    ",
];

fn cursor(cv: &mut Canvas, x: i32, y: i32, px: i32) {
    for (r, line) in ARROW.iter().enumerate() {
        for (c, ch) in line.chars().enumerate() {
            let col = match ch {
                'X' => [0, 0, 0, 255],
                '.' => [255, 255, 255, 255],
                _ => continue,
            };
            cv.fill(Rect { x: x + c as i32 * px, y: y + r as i32 * px, w: px, h: px }, col);
        }
    }
}

fn mmss(ns: u64) -> String {
    let s = ns / 1_000_000_000;
    format!("{:02}:{:02}", s / 60, s % 60)
}

/// `"cs2 . DXVK . 3840x2160"` (ASCII: the in-game atlas has no Cyrillic).
pub fn title_line(proc_tag: &str, api: &str, sw: u32, sh: u32) -> String {
    let name: String = proc_tag.chars().filter(|c| c.is_ascii_graphic() || *c == ' ').take(40).collect();
    format!("{} - {} - {}x{}", if name.is_empty() { "GAME" } else { &name }, api, sw, sh)
}

/// State line of a card (pure, unit-tested).
pub fn card_state(c: Card, flags: u32, replay_secs: u32, rec_elapsed_ns: Option<u64>) -> (String, [u8; 4]) {
    let off = flags & ctl::UI_CAPTURE_OFF != 0;
    match c {
        Card::Replay if off => ("N/A".into(), MUTED),
        Card::Replay if flags & ctl::UI_REPLAY_ON != 0 => (format!("ON {replay_secs}s"), ON),
        Card::Replay => ("OFF".into(), MUTED),
        Card::SaveReplay if off || flags & ctl::UI_REPLAY_ON == 0 => ("-".into(), MUTED),
        Card::SaveReplay => (format!("LAST {replay_secs}s"), TEXT),
        Card::Record if off => ("N/A".into(), MUTED),
        Card::Record => match rec_elapsed_ns {
            Some(e) => (format!("REC {}", mmss(e)), REC),
            None => ("START".into(), TEXT),
        },
        Card::Hud if flags & ctl::UI_HUD_ON != 0 => ("ON".into(), ON),
        Card::Hud => ("OFF".into(), MUTED),
        Card::Shot => ("LOSSLESS".into(), TEXT),
        Card::Mic if flags & ctl::UI_MIC_MUTED != 0 => ("MUTED".into(), AMBER),
        Card::Mic => ("LIVE".into(), ON),
        Card::Clips | Card::Settings => ("OPEN".into(), TEXT),
        Card::Close => ("ESC".into(), MUTED),
    }
}

fn bar(g: &MenuGeom, page: &CtlPage, title: &str, now: u64) -> Canvas {
    let m = g.scale_milli;
    let s = m as f32 / 1000.0;
    let b = g.border;
    let mut cv = Canvas::new(g.w, g.h);
    cv.fill(Rect { x: 0, y: 0, w: g.w, h: g.h }, BG);
    cv.frame(Rect { x: 0, y: 0, w: g.w, h: g.h }, b, EDGE);
    let flags = page.ui.flags.load(Ordering::Relaxed);
    let hover = page.ui.hover.load(Ordering::Relaxed);
    let replay_secs = page.ui.replay_secs.load(Ordering::Relaxed);
    let rec_start = page.ui.rec_start_ns.load(Ordering::Relaxed);
    let rec = (flags & ctl::UI_RECORD_ON != 0 && rec_start != 0).then(|| now.saturating_sub(rec_start));

    // Title row: mark, game line, live status on the right.
    let pad = (10.0 * s).round() as i32;
    let cell = (4.0 * s).round() as i32;
    let gap = ((1.0 * s).round() as i32).max(1);
    let mark = cell * 3 + gap * 2;
    let line_h = atlas_at(FontTier::Md, m).0;
    let ty = pad + (g.title_h - line_h) / 2;
    logo(&mut cv, pad, pad + (g.title_h - mark) / 2, cell, gap);
    let tx = pad + mark + (8.0 * s).round() as i32;
    cv.text(FontTier::Md, m, tx, ty, "NFUA", EDGE);
    let tx2 = tx + Canvas::text_w(FontTier::Md, m, "NFUA ") + (4.0 * s).round() as i32;
    cv.text(FontTier::Md, m, tx2, ty, title, TEXT);
    let status = match (rec, flags & ctl::UI_REPLAY_ON != 0) {
        (Some(e), _) => (format!("REC {}", mmss(e)), REC),
        (None, true) => (format!("REPLAY {replay_secs}s"), ON),
        _ => (String::new(), MUTED),
    };
    if !status.0.is_empty() {
        let w = Canvas::text_w(FontTier::Md, m, &status.0);
        cv.text(FontTier::Md, m, g.w - pad - w, ty, &status.0, status.1);
    }

    // Cards.
    let sm_h = atlas_at(FontTier::Sm, m).0;
    for (i, &r) in g.cards.iter().enumerate() {
        let c = Card::ALL[i];
        let hovered = hover == i as u32;
        cv.fill(r, if hovered { CARD_HOVER } else { CARD });
        cv.frame(r, if hovered { b * 2 } else { b }, if hovered { EDGE } else { CARD_EDGE });
        let inner = (6.0 * s).round() as i32;
        cv.text_centered(FontTier::Sm, m, r, r.y + inner, c.title(), MUTED);
        let (st, col) = card_state(c, flags, replay_secs, rec);
        let y2 = r.y + inner + sm_h + (6.0 * s).round() as i32;
        cv.text_centered(FontTier::Md, m, r, y2, &st, col);
    }
    // Cursor (always inside the bar: the daemon clamps it there).
    let (cx, cy) = menu::unpack_xy(page.ui.cursor_xy.load(Ordering::Relaxed));
    if cx != 0 || cy != 0 {
        cursor(&mut cv, cx - g.x, cy - g.y, (s.round() as i32).max(1));
    }
    cv
}

/// The Alt+Z bar for a `sw` x `sh` swapchain.
pub fn render_menu(page: &CtlPage, sw: u32, sh: u32, title: &str, now: u64) -> Frame {
    let g = menu::geom(sw.max(1), sh.max(1));
    let cv = bar(&g, page, title, now);
    let margin = (sh as i32 - g.y - g.h).max(0);
    Frame {
        rgba: cv.buf,
        layout: HudLayoutInfo { w: cv.w as u32, h: cv.h as u32, rep: 1, position: HudPosition::BottomCenter, off_x_px: 0, off_y_px: margin },
    }
}

/// A one-line toast in the top-right corner.
pub fn render_toast(text: &str, sw: u32, sh: u32) -> Frame {
    let m = menu::scale_milli(sw.max(1), sh.max(1));
    let s = m as f32 / 1000.0;
    let ascii: String = text.chars().map(|c| if c.is_ascii() && !c.is_ascii_control() { c } else { ' ' }).collect();
    let pad = (10.0 * s).round() as i32;
    let line_h = atlas_at(FontTier::Md, m).0;
    let w = Canvas::text_w(FontTier::Md, m, &ascii) + pad * 2 + (12.0 * s).round() as i32;
    let h = line_h + pad * 2;
    let mut cv = Canvas::new(w, h);
    let b = (s.round() as i32).max(1);
    cv.fill(Rect { x: 0, y: 0, w, h }, BG);
    cv.frame(Rect { x: 0, y: 0, w, h }, b, EDGE);
    cv.fill(Rect { x: b, y: b, w: (4.0 * s).round() as i32, h: h - 2 * b }, EDGE);
    cv.text(FontTier::Md, m, pad + (8.0 * s).round() as i32, pad, &ascii, TEXT);
    let off = (24.0 * s).round() as i32;
    Frame {
        rgba: cv.buf,
        layout: HudLayoutInfo { w: w as u32, h: h as u32, rep: 1, position: HudPosition::TopRight, off_x_px: off, off_y_px: off },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_capture_proto::ctl::CtlMap;

    #[test]
    fn card_states() {
        assert_eq!(card_state(Card::Replay, ctl::UI_REPLAY_ON, 60, None).0, "ON 60s");
        assert_eq!(card_state(Card::Replay, ctl::UI_CAPTURE_OFF, 60, None).0, "N/A");
        assert_eq!(card_state(Card::Record, 0, 60, Some(75_000_000_000)).0, "REC 01:15");
        assert_eq!(card_state(Card::SaveReplay, 0, 60, None).0, "-", "nothing to save while replay is off");
        assert_eq!(card_state(Card::Mic, ctl::UI_MIC_MUTED, 0, None).0, "MUTED");
    }

    /// Renders the bar at 4K 200 % (and other scales) and checks hard pixels: every pixel is one
    /// of the palette colours or transparent, and the hovered card has a thicker cyan edge.
    #[test]
    fn bar_is_hard_pixel_and_sized_by_the_shared_geometry() {
        let (_fd, page) = CtlMap::create().unwrap();
        page.ui.flags.store(ctl::UI_REPLAY_ON | ctl::UI_HUD_ON, Ordering::Relaxed);
        page.ui.hover.store(Card::SaveReplay.index() as u32, Ordering::Relaxed);
        page.ui.replay_secs.store(60, Ordering::Relaxed);
        for (sw, sh) in [(3840u32, 2160u32), (2560, 1440), (1920, 1080), (1280, 720)] {
            let g = menu::geom(sw, sh);
            let (cx, cy) = g.centre(Card::SaveReplay);
            page.ui.cursor_xy.store(menu::pack_xy(cx, cy), Ordering::Relaxed);
            let f = render_menu(&page, sw, sh, &title_line("cs2", "VULKAN", sw, sh), 0);
            assert_eq!((f.layout.w as i32, f.layout.h as i32), (g.w, g.h));
            assert_eq!(f.rgba.len(), (g.w * g.h * 4) as usize);
            let palette = [BG, EDGE, CARD, CARD_EDGE, CARD_HOVER, TEXT, MUTED, ON, REC, AMBER, LOGO_BLUE, LOGO_GOLD, [0, 0, 0, 255], [255, 255, 255, 255]];
            assert!(f.rgba.as_chunks::<4>().0.iter().all(|p| palette.iter().any(|c| c == p)), "{sw}x{sh}: no blended or anti-aliased pixel");
            // The hovered card's edge is cyan two border-widths in.
            let r = g.cards[Card::SaveReplay.index()];
            let o = (((r.y + g.border) * g.w + r.x + r.w / 2) * 4) as usize;
            assert_eq!(&f.rgba[o..o + 4], &EDGE);
            // Corners of the bar are square: the very corner pixel is the edge colour.
            assert_eq!(&f.rgba[..4], &EDGE);
        }
    }

    #[test]
    fn toast_is_ascii_safe() {
        let f = render_toast("Saved 60 s -> CS2/CS2_Replay.mp4", 3840, 2160);
        assert_eq!(f.layout.position, HudPosition::TopRight);
        let g = render_toast("Збережено", 1920, 1080);
        assert!(g.layout.w > 0);
    }

    /// Writes the bar as a PPM for eyeballing (`NFUA_MENU_DUMP=/path.ppm cargo test ...`).
    #[test]
    fn dump_for_review() {
        let Ok(path) = std::env::var("NFUA_MENU_DUMP") else { return };
        let (_fd, page) = CtlMap::create().unwrap();
        page.ui.flags.store(ctl::UI_REPLAY_ON | ctl::UI_RECORD_ON | ctl::UI_HUD_ON, Ordering::Relaxed);
        page.ui.rec_start_ns.store(1, Ordering::Relaxed);
        page.ui.hover.store(Card::Record.index() as u32, Ordering::Relaxed);
        page.ui.replay_secs.store(60, Ordering::Relaxed);
        let g = menu::geom(3840, 2160);
        let (cx, cy) = g.centre(Card::Record);
        page.ui.cursor_xy.store(menu::pack_xy(cx + 20, cy + 10), Ordering::Relaxed);
        let f = render_menu(&page, 3840, 2160, &title_line("cs2", "DXVK", 3840, 2160), 83_000_000_000);
        let mut out = format!("P6\n{} {}\n255\n", f.layout.w, f.layout.h).into_bytes();
        for p in f.rgba.as_chunks::<4>().0 {
            out.extend_from_slice(&p[..3]);
        }
        std::fs::write(path, out).unwrap();
    }
}
