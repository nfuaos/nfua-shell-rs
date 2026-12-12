//! The 1200×630 proof card, drawn the same way on every platform.
//!
//! Layout is in logical pixels; every edge is snapped as `x0 = round(lx·s)`,
//! `x1 = round((lx+lw)·s)`, borders are `round(b·s).max(1)` and text is rasterised at
//! `round(px·s)` physical pixels, so the card is hard-pixel sharp at 100–200 %. The platform
//! supplies a [`Canvas`]: rectangles into its pixel buffer and hard-pixel Arial text
//! (FreeType on Linux, GDI on Windows). Only colours of [`PALETTE`] are ever drawn.
//!
//! ```text
//! ┌ 2 px accent bar in the display stack's colour ─────────────────────────────────────┐
//! │ ▦ NFUA LATENCY PROBE  VALIDATED #id                [KERNEL µs] [X11 · UNCOMPOSITED] │ 64
//! │ ┌ POLLING ┐ ┌ DELIVERY ┐ ┌ INTERVAL ┐ ┌ FRAMES ┐                                   │ 186
//! │ ┌ report intervals laser graph (70 %) ┐ ┌ events per wakeup + system (30 %) ┐      │ 270
//! │ OS · Kernel · CPU · GPU · Monitor · Mouse                     nfuaos.org/probe      │ 54
//! └─────────────────────────────────────────────────────────────────────────────────────┘
//! ```

use crate::stats::WAKEUP_LABELS;
use crate::strings::tr;
use crate::summary::{ProbeSummary, Tone};

pub type Rgb = (u8, u8, u8);

/// Logical size of a card.
pub const CARD_W: f32 = 1200.0;
pub const CARD_H: f32 = 630.0;

pub const BG: Rgb = (0x0b, 0x0e, 0x13);
pub const HEAD: Rgb = (0x11, 0x16, 0x1e);
pub const TILE: Rgb = (0x13, 0x19, 0x22);
pub const EDGE: Rgb = (0x1e, 0x29, 0x3b);
pub const GRAPH: Rgb = (0x0f, 0x14, 0x1c);
pub const TEXT: Rgb = (0xf1, 0xf5, 0xf9);
pub const MUTED: Rgb = (0x94, 0xa3, 0xb8);
pub const DIM: Rgb = (0x64, 0x74, 0x8b);
pub const CYAN: Rgb = (0x38, 0xbd, 0xf8);
pub const EMERALD: Rgb = (0x22, 0xc5, 0x5e);
pub const AMBER: Rgb = (0xf5, 0x9e, 0x0b);
pub const CRIMSON: Rgb = (0xef, 0x44, 0x44);
pub const GOLD: Rgb = (0xff, 0xd7, 0x00);
/// Text on a filled pill.
pub const INK: Rgb = (0x05, 0x07, 0x0a);

/// Every colour a card may contain.
pub const PALETTE: [Rgb; 14] = [BG, HEAD, TILE, EDGE, GRAPH, TEXT, MUTED, DIM, CYAN, EMERALD, AMBER, CRIMSON, GOLD, INK];

pub const HEAD_Y: f32 = 2.0;
pub const HEAD_H: f32 = 64.0;
pub const LOGO_W: f32 = 32.0;
pub const TILES_Y: f32 = 84.0;
pub const TILE_H: f32 = 186.0;
pub const ROW_Y: f32 = 288.0;
pub const ROW_H: f32 = 270.0;
pub const FOOT_H: f32 = 54.0;
pub const MARGIN: f32 = 24.0;
pub const GAP: f32 = 16.0;
/// The graph panel's share of the telemetry row.
pub const GRAPH_W: f32 = 812.0;

pub fn tone_colour(t: Tone) -> Rgb {
    match t {
        Tone::Good => EMERALD,
        Tone::Warn => AMBER,
        Tone::Bad => CRIMSON,
    }
}

/// What a platform draws with. Sizes are physical pixels; text is hard-pixel (no antialiasing)
/// and positioned on its baseline.
pub trait Canvas {
    fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb);
    /// Advance width of `text` at `px` physical pixels.
    fn measure(&mut self, text: &str, px: u32, bold: bool) -> i32;
    /// Draw `text` with its baseline at `baseline`, cut at `clip_x1`; returns the width.
    #[allow(clippy::too_many_arguments)]
    fn draw(&mut self, x: i32, baseline: i32, clip_x1: i32, text: &str, px: u32, bold: bool, c: Rgb) -> i32;
}

/// Physical size of a card at `s`.
pub fn card_size(s: f32) -> (u32, u32) {
    ((CARD_W * s).round() as u32, (CARD_H * s).round() as u32)
}

/// Edge-snapped physical rectangle.
pub fn snap(lx: f32, ly: f32, lw: f32, lh: f32, s: f32) -> (i32, i32, i32, i32) {
    let x0 = (lx * s).round() as i32;
    let y0 = (ly * s).round() as i32;
    let x1 = ((lx + lw) * s).round() as i32;
    let y1 = ((ly + lh) * s).round() as i32;
    (x0, y0, x1 - x0, y1 - y0)
}

pub fn border(b: f32, s: f32) -> i32 {
    ((b * s).round() as i32).max(1)
}

/// A 1-unit divider whose bottom edge is the logical `bottom_ly`: `(y, height)` in physical
/// pixels, as thick as every other border ([`border`]: 2 px at 150 %, never a snapped 1 px).
pub fn divider(bottom_ly: f32, s: f32) -> (i32, i32) {
    let b = border(1.0, s);
    ((bottom_ly * s).round() as i32 - b, b)
}

/// The NFUA 3×3 logo in a `side` physical square: integer cells and gaps, 90° corners.
pub fn logo_cells(x: i32, y: i32, side: i32) -> Vec<(i32, i32, i32, Rgb)> {
    if side < 5 {
        return Vec::new();
    }
    let gap = (side / 14).max(1);
    let sq = ((side - 2 * gap) / 3).max(1);
    let total = sq * 3 + gap * 2;
    let (x0, y0) = (x + (side - total) / 2, y + (side - total) / 2);
    let mut out = Vec::with_capacity(9);
    for r in 0..3 {
        for c in 0..3 {
            let col = if r == 1 && c == 1 { GOLD } else { CYAN };
            out.push((x0 + c * (sq + gap), y0 + r * (sq + gap), sq, col));
        }
    }
    out
}

struct P<'a> {
    c: &'a mut dyn Canvas,
    s: f32,
}

impl P<'_> {
    fn px(&self, size: f32) -> u32 {
        (size * self.s).round().max(1.0) as u32
    }

    fn rect(&mut self, lx: f32, ly: f32, lw: f32, lh: f32, c: Rgb) {
        let r = snap(lx, ly, lw, lh, self.s);
        if r.2 > 0 && r.3 > 0 {
            self.c.fill(r.0, r.1, r.2, r.3, c);
        }
    }

    /// A 1 px frame inside the snapped rectangle.
    fn frame(&mut self, lx: f32, ly: f32, lw: f32, lh: f32, c: Rgb) {
        let r = snap(lx, ly, lw, lh, self.s);
        let b = border(1.0, self.s);
        self.c.fill(r.0, r.1, r.2, b, c);
        self.c.fill(r.0, r.1 + r.3 - b, r.2, b, c);
        self.c.fill(r.0, r.1, b, r.3, c);
        self.c.fill(r.0 + r.2 - b, r.1, b, r.3, c);
    }

    /// Logical width of `t`.
    fn measure(&mut self, t: &str, size: f32, bold: bool) -> f32 {
        let px = self.px(size);
        self.c.measure(t, px, bold) as f32 / self.s
    }

    /// Text on the logical baseline `by`, no wider than `max_w`; returns the logical width.
    #[allow(clippy::too_many_arguments)]
    fn text(&mut self, lx: f32, by: f32, max_w: f32, t: &str, size: f32, bold: bool, c: Rgb) -> f32 {
        let px = self.px(size);
        let x = (lx * self.s).round() as i32;
        let clip = ((lx + max_w) * self.s).floor() as i32;
        self.c.draw(x, (by * self.s).round() as i32, clip, t, px, bold, c) as f32 / self.s
    }

    fn text_right(&mut self, rx: f32, by: f32, t: &str, size: f32, bold: bool, c: Rgb) {
        let w = self.measure(t, size, bold);
        self.text(rx - w, by, w + 1.0, t, size, bold, c);
    }

    fn text_center(&mut self, cx: f32, by: f32, t: &str, size: f32, bold: bool, c: Rgb) {
        let w = self.measure(t, size, bold);
        self.text(cx - w / 2.0, by, w + 1.0, t, size, bold, c);
    }

    /// `t` shortened in the middle with `…` to fit `max_w` at this size.
    fn fit(&mut self, t: &str, max_w: f32, size: f32, bold: bool) -> String {
        let px = self.px(size);
        let s = self.s;
        let c = &mut *self.c;
        fit_middle(t, max_w, &mut |x| c.measure(x, px, bold) as f32 / s)
    }

    fn logo(&mut self, lx: f32, ly: f32, lw: f32) {
        let r = snap(lx, ly, lw, lw, self.s);
        for (x, y, side, col) in logo_cells(r.0, r.1, r.2.min(r.3)) {
            self.c.fill(x, y, side, side, col);
        }
    }
}

/// `t` shortened in the middle (`NVIDIA GeForce…4070 Ti`) until `measure` says it fits `max_w`.
pub fn fit_middle(t: &str, max_w: f32, measure: &mut dyn FnMut(&str) -> f32) -> String {
    if measure(t) <= max_w {
        return t.to_string();
    }
    let chars: Vec<char> = t.chars().collect();
    let build = |keep: usize| {
        let head = keep.div_ceil(2);
        let tail = keep / 2;
        let a: String = chars[..head].iter().collect();
        let b: String = chars[chars.len() - tail..].iter().collect();
        format!("{}…{}", a.trim_end(), b.trim_start())
    };
    let (mut lo, mut hi) = (0usize, chars.len().saturating_sub(1));
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if measure(&build(mid)) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 && measure("…") > max_w {
        return String::new();
    }
    build(lo)
}

/// Thousands separated: `21,319` in English, `21 319` (no-break space) in Ukrainian.
pub fn fmt_count(n: u64, lang: &str) -> String {
    let sep = if crate::strings::is_uk(lang) { '\u{a0}' } else { ',' };
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(sep);
        }
        out.push(ch);
    }
    out
}

/// Jitter σ in µs: one decimal below 10 µs (`1.7`), whole microseconds above (`109`).
pub fn fmt_jitter(v: f64, lang: &str) -> String {
    if v < 9.95 {
        dec(format!("{v:.1}"), lang)
    } else {
        format!("{v:.0}")
    }
}

/// A hardware name without its marketing boilerplate, so the model fits a narrow footer column
/// before anything is ellipsized: `AMD Ryzen 9 5950X 16-Core Processor` → `AMD Ryzen 9 5950X`,
/// `NVIDIA GeForce RTX 4070 Ti` → `RTX 4070 Ti`, `Endgame Gear OP1w 4k v2 Wireless Gaming Mouse`
/// → `Endgame Gear OP1w 4k v2`.
pub fn compact_hw(name: &str) -> String {
    let mut s = name.replace("(R)", "").replace("(r)", "").replace("(TM)", "").replace("(tm)", "").replace(['®', '™'], "");
    for prefix in ["NVIDIA GeForce ", "NVIDIA ", "GeForce "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            if !rest.trim().is_empty() {
                s = rest.to_string();
            }
            break;
        }
    }
    let mut words: Vec<&str> = s.split_whitespace().collect();
    // `… 16-Core Processor`, `… 8-Core Processor`, `… Processor`, `… CPU @ 3.60GHz`.
    if let Some(at) = words.iter().position(|w| *w == "@") {
        words.truncate(at);
        if words.last() == Some(&"CPU") {
            words.pop();
        }
    }
    if words.len() > 2 && words.last() == Some(&"Processor") {
        words.pop();
        if words.last().is_some_and(|w| w.ends_with("-Core") || w.ends_with("-core")) {
            words.pop();
        }
    }
    // `… Wireless Gaming Mouse`, `… Gaming Mouse`, `… Wireless Mouse`, `… Mouse`.
    if words.len() > 2 && words.last().is_some_and(|w| w.eq_ignore_ascii_case("mouse")) {
        words.pop();
        while words.len() > 2 && words.last().is_some_and(|w| w.eq_ignore_ascii_case("gaming") || w.eq_ignore_ascii_case("wireless")) {
            words.pop();
        }
    }
    let out = words.join(" ");
    if out.is_empty() {
        name.trim().to_string()
    } else {
        out
    }
}

/// Percent with two decimals, a dot in English and a comma in Ukrainian.
fn fmt_pct(v: f64, lang: &str) -> String {
    dec(format!("{:.2}%", v * 100.0), lang)
}

fn dec(s: String, lang: &str) -> String {
    if crate::strings::is_uk(lang) {
        s.replace('.', ",")
    } else {
        s
    }
}

/// Fixed-width share of `widths` in `avail`: everything fits as is, or the widest are capped to
/// one width so the total is `avail` (water filling).
pub fn share_widths(widths: &[f32], avail: f32) -> Vec<f32> {
    let total: f32 = widths.iter().sum();
    if total <= avail || widths.is_empty() {
        return widths.to_vec();
    }
    let mut sorted = widths.to_vec();
    sorted.sort_by(f32::total_cmp);
    let mut rest = avail;
    let mut cap = avail / widths.len() as f32;
    for (i, &w) in sorted.iter().enumerate() {
        let left = (sorted.len() - i) as f32;
        if w * left <= rest {
            rest -= w;
        } else {
            cap = rest / left;
            break;
        }
    }
    widths.iter().map(|&w| w.min(cap)).collect()
}

/// One hero tile's texts.
struct Tile {
    label: String,
    value: String,
    unit: String,
    tone: Rgb,
    /// `(text, colour, size)` pieces of the middle line.
    mid: Vec<(String, Rgb, f32)>,
    sub: String,
}

fn tiles(sum: &ProbeSummary, lang: &str) -> [Tile; 4] {
    let t = |en: &'static str| tr(lang, en);
    let i = &sum.input;
    let us = t("µs");
    let num = |v: Option<u64>| v.map_or("—".to_string(), |v| v.to_string());
    // 1: polling and stability.
    let st_tone = match i.stability {
        Some(v) if v >= 0.99 => EMERALD,
        Some(v) if v >= 0.95 => AMBER,
        Some(_) => CRIMSON,
        None => DIM,
    };
    let tier = i.polling_tier_hz.map_or("—".to_string(), |v| v.to_string());
    let polling = Tile {
        label: t("POLLING · STABILITY").into(),
        value: if i.polling_hz > 0.0 { format!("{:.0}", i.polling_hz) } else { "—".into() },
        unit: t("Hz").into(),
        tone: st_tone,
        mid: vec![
            (i.stability.map_or("—".into(), |v| fmt_pct(v, lang)), st_tone, 22.0),
            (format!(" {}", t("stable")), MUTED, 14.0),
        ],
        sub: format!("{} · {} {}", t("{0} Hz tier").replace("{0}", &tier), dec(format!("{:.2}%", i.miss_rate * 100.0), lang), t("miss")),
    };
    // 2: delivery latency, or the interval tail without a second clock.
    let epw = i.events_per_wakeup.map_or("—".into(), |v| dec(format!("{v:.2}"), lang));
    let delivery = match i.delivery_p50_us {
        Some(p50) => Tile {
            label: t("DELIVERY LATENCY").into(),
            value: p50.to_string(),
            unit: us.into(),
            tone: CYAN,
            mid: vec![(t("Kernel → app · p50").into(), CYAN, 15.0)],
            sub: format!("p99 {} {us} · {epw} {}", num(i.delivery_p99_us), t("ev/wake")),
        },
        None => Tile {
            label: t("INTERVAL TAIL p99.9").into(),
            value: num(i.p999_us),
            unit: us.into(),
            tone: CYAN,
            mid: vec![(format!("{epw} {}", t("ev/wake")), CYAN, 15.0)],
            sub: t("no kernel stamps on this clock").into(),
        },
    };
    // 3: interval p50 / p99.
    let p99_tone = match (i.p99_us, i.polling_tier_hz) {
        (Some(p), Some(_)) if p <= i.target_us + i.target_us / 8 => EMERALD,
        (Some(_), Some(_)) => AMBER,
        _ => DIM,
    };
    let interval = Tile {
        label: t("INTERVAL p50 / p99").into(),
        value: format!("{} / {}", num(i.p50_us), num(i.p99_us)),
        unit: us.into(),
        tone: p99_tone,
        mid: vec![(format!("p99.9 {} {us}", num(i.p999_us)), p99_tone, 15.0)],
        sub: format!(
            "{} {} {us} · {} {}",
            t("Jitter σ"),
            i.jitter_sigma_us.map_or("—".into(), |v| fmt_jitter(v, lang)),
            fmt_count(i.packets, lang),
            t("pkts")
        ),
    };
    // 4: frame pacing, or wakeups without a frame proof.
    let pacing = match &sum.frames {
        Some(f) => {
            let tone = if f.dropped_frames == 0 { EMERALD } else { CRIMSON };
            let verdict = if f.dropped_frames == 0 { t("{0} DROP") } else { t("{0} SKIPS") }.replace("{0}", &fmt_count(f.dropped_frames, lang));
            let mut sub = f.sync_mode.clone();
            if let Some(p) = f.p99_frametime_ms {
                sub = format!("{sub} · {} {} {}", t("p99 frame"), dec(format!("{p:.2}"), lang), t("ms"));
            }
            Tile {
                label: t("FRAME PACING").into(),
                value: dec(format!("{:.2}", f.measured_hz), lang),
                unit: t("Hz").into(),
                tone,
                mid: vec![(verdict, tone, 22.0)],
                sub,
            }
        }
        None => {
            let tone = if i.overflow == 0 { EMERALD } else { AMBER };
            Tile {
                label: t("EVENTS PER WAKEUP").into(),
                value: i.events_per_wakeup.map_or("—".into(), |v| dec(format!("{v:.2}×"), lang)),
                unit: t("EV/WAKE").into(),
                tone,
                mid: vec![(t("{0} OVERFLOW").replace("{0}", &fmt_count(i.overflow, lang)), tone, 22.0)],
                sub: t("Sustained {0} s").replace("{0}", &dec(format!("{:.1}", i.sustained_s), lang)),
            }
        }
    };
    [polling, delivery, interval, pacing]
}

/// Draw the card of `sum` at scale `s` in `lang` (`en` / `uk`). The canvas must be
/// [`card_size`]`(s)` physical pixels.
pub fn render(canvas: &mut dyn Canvas, s: f32, sum: &ProbeSummary, lang: &str) {
    let mut p = P { c: canvas, s };
    p.rect(0.0, 0.0, CARD_W, CARD_H, BG);
    header(&mut p, sum, lang);
    for (k, tile) in tiles(sum, lang).iter().enumerate() {
        let w = (CARD_W - 2.0 * MARGIN - 3.0 * GAP) / 4.0;
        hero(&mut p, MARGIN + k as f32 * (w + GAP), TILES_Y, w, tile);
    }
    graph(&mut p, sum, lang);
    side(&mut p, sum, lang);
    footer(&mut p, sum, lang);
}

fn header(p: &mut P<'_>, sum: &ProbeSummary, lang: &str) {
    let t = |en: &'static str| tr(lang, en);
    let accent = sum.display_stack.map_or(CYAN, |d| tone_colour(d.tone()));
    // The accent bar keeps 2 px at 100 % and stays a whole pixel count at every scale.
    let bar = border(HEAD_Y, p.s);
    p.c.fill(0, 0, card_size(p.s).0 as i32, bar, accent);
    p.rect(0.0, HEAD_Y, CARD_W, HEAD_H, HEAD);
    p.rect(0.0, HEAD_Y + HEAD_H - 1.0, CARD_W, 1.0, EDGE);
    let cy = HEAD_Y + HEAD_H / 2.0;
    p.logo(MARGIN, cy - LOGO_W / 2.0, LOGO_W);
    // Right: the display stack pill (filled) and the clock pill (outlined).
    let mut right = CARD_W - MARGIN;
    let (ph, psize) = (28.0, 13.0);
    let base = cy + 0.36 * psize;
    let brand_x = MARGIN + LOGO_W + 14.0;
    let title = t("NFUA LATENCY PROBE");
    let title_w = p.measure(title, 20.0, true);
    // Room the pills may use: everything right of the title and a minimal badge.
    let room = (right - (brand_x + title_w + 24.0)).max(120.0);
    if let Some(d) = sum.display_stack {
        let label = p.fit(t(d.pill()), room * 0.62 - 28.0, psize, true);
        let w = p.measure(&label, psize, true) + 28.0;
        let colour = tone_colour(d.tone());
        p.rect(right - w, cy - ph / 2.0, w, ph, colour);
        p.text(right - w + 14.0, base, w - 14.0, &label, psize, true, INK);
        right -= w + 10.0;
    }
    let src = sum.clock_source;
    let src_c = tone_colour(src.tone());
    let label = p.fit(t(src.pill()), room * 0.38 - 28.0, psize, true);
    let w = p.measure(&label, psize, true) + 28.0;
    p.rect(right - w, cy - ph / 2.0, w, ph, HEAD);
    p.frame(right - w, cy - ph / 2.0, w, ph, src_c);
    p.text(right - w + 14.0, base, w - 14.0, &label, psize, true, src_c);
    right -= w + 16.0;
    // Left: brand and the validation badge of a real run (or the subtitle).
    let tw = p.text(brand_x, cy + 0.36 * 20.0, right - brand_x, title, 20.0, true, TEXT);
    let bx = brand_x + tw + 16.0;
    if bx + 40.0 > right {
        return;
    }
    match sum.badge_id() {
        Some(id) => {
            let label = p.fit(&format!("{} #{id}", t("VALIDATED")), right - bx - 20.0, 12.0, true);
            let w = p.measure(&label, 12.0, true) + 20.0;
            p.rect(bx, cy - 12.0, w, 24.0, HEAD);
            p.frame(bx, cy - 12.0, w, 24.0, EMERALD);
            p.text(bx + 10.0, cy + 0.36 * 12.0, w - 10.0, &label, 12.0, true, EMERALD);
        }
        None => {
            p.rect(bx, cy - 10.0, 1.0, 20.0, EDGE);
            let mut sub = t("INPUT & FRAME PROOF").to_string();
            if sum.replay {
                sub = format!("{sub} · {}", t("REPLAY"));
            }
            let sub = p.fit(&sub, right - bx - 16.0, 12.0, true);
            p.text(bx + 16.0, cy + 0.36 * 12.0, right - bx - 16.0, &sub, 12.0, true, DIM);
        }
    }
}

fn hero(p: &mut P<'_>, x: f32, y: f32, w: f32, tile: &Tile) {
    p.rect(x, y, w, TILE_H, TILE);
    p.frame(x, y, w, TILE_H, EDGE);
    p.rect(x, y, w, 3.0, tile.tone);
    let (ix, iw) = (x + 20.0, w - 40.0);
    let label = p.fit(&tile.label, iw, 12.0, true);
    p.text(ix, y + 32.0, iw, &label, 12.0, true, MUTED);
    // The biggest value size that fits with its unit.
    let unit_size = 20.0;
    let unit_w = p.measure(&tile.unit, unit_size, true);
    let mut size = 62.0;
    while size > 26.0 && p.measure(&tile.value, size, true) + 8.0 + unit_w > iw {
        size -= 2.0;
    }
    let value = p.fit(&tile.value, iw - unit_w - 8.0, size, true);
    let by = y + 106.0;
    let vw = p.text(ix, by, iw, &value, size, true, TEXT);
    p.text(ix + vw + 8.0, by, (iw - vw - 8.0).max(0.0), &tile.unit, unit_size, true, MUTED);
    // Middle line: pieces on one baseline, the last ones dropped when they do not fit.
    let mut mx = ix;
    for (k, (text, colour, sz)) in tile.mid.iter().enumerate() {
        let room = ix + iw - mx;
        let mw = p.measure(text, *sz, true);
        if mw > room {
            if k == 0 {
                let f = p.fit(text, room, *sz, true);
                p.text(mx, y + 142.0, room, &f, *sz, true, *colour);
            }
            break;
        }
        mx += p.text(mx, y + 142.0, room, text, *sz, true, *colour);
    }
    let sub = p.fit(&tile.sub, iw, 13.0, false);
    p.text(ix, y + 168.0, iw, &sub, 13.0, false, MUTED);
}

/// The interval histogram as laser spikes over `0..4·T` on a calibrated grid (log height so
/// rare outliers still show).
fn graph(p: &mut P<'_>, sum: &ProbeSummary, lang: &str) {
    let t = |en: &'static str| tr(lang, en);
    let (x, y, w, h) = (MARGIN, ROW_Y, GRAPH_W, ROW_H);
    p.rect(x, y, w, h, TILE);
    p.frame(x, y, w, h, EDGE);
    p.text(x + 20.0, y + 28.0, w * 0.5, t("REPORT INTERVALS"), 12.0, true, MUTED);
    // Legend, right-aligned.
    let mut lx = x + w - 20.0;
    for (label, c) in [(t("late"), CRIMSON), (t("jitter"), AMBER), (t("on time"), EMERALD)] {
        let lw = p.measure(label, 11.0, false);
        lx -= lw;
        p.text(lx, y + 28.0, lw + 1.0, label, 11.0, false, MUTED);
        lx -= 14.0;
        p.rect(lx, y + 20.0, 8.0, 8.0, c);
        lx -= 16.0;
    }
    let (gx, gy, gw, gh) = (x + 20.0, y + 44.0, w - 40.0, h - 44.0 - 40.0);
    p.rect(gx, gy, gw, gh, GRAPH);
    let target = sum.input.target_us.max(1);
    // Grid: every T/2 across, quarters down.
    for k in 1..8 {
        p.rect(gx + gw * k as f32 / 8.0, gy, 1.0, gh, EDGE);
    }
    for k in 1..4 {
        p.rect(gx, gy + gh * k as f32 / 4.0, gw, 1.0, EDGE);
    }
    // The laser at T.
    p.rect(gx + gw / 4.0, gy, 1.0, gh, EMERALD);
    let bins = &sum.input.histogram;
    let n = bins.len().max(1);
    let max = bins.iter().copied().max().unwrap_or(0);
    if max > 0 {
        let lmax = f64::from(max).ln_1p();
        let range = target as f64 * 4.0;
        for (k, &v) in bins.iter().enumerate() {
            if v == 0 {
                continue;
            }
            let bw = gw / n as f32;
            // Bins are centred on their value: bin k sits on the grid at k·range/n.
            let centre = k as f64 * range / n as f64;
            let off = (centre - target as f64).abs();
            let colour = if off <= target as f64 / 8.0 {
                EMERALD
            } else if centre > target as f64 * 1.5 || k == n - 1 {
                CRIMSON
            } else {
                AMBER
            };
            let frac = (f64::from(v).ln_1p() / lmax) as f32;
            let bh = ((gh - 6.0) * frac).max(3.0);
            let sw = (bw * 0.42).clamp(2.0, 6.0);
            let cx = (gx + k as f32 * bw - sw / 2.0).clamp(gx, gx + gw - sw);
            p.rect(cx, gy + gh - bh, sw, bh, colour);
        }
    }
    // Ticks.
    let ty = gy + gh + 22.0;
    for frac in [0.0f32, 0.25, 0.5, 0.75, 1.0] {
        p.rect(gx + gw * frac - if frac == 1.0 { 1.0 } else { 0.0 }, gy + gh, 1.0, 5.0, DIM);
    }
    let us = t("µs");
    p.text(gx, ty, 40.0, "0", 11.0, false, DIM);
    p.text_center(gx + gw / 4.0, ty, &format!("T = {target} {us}"), 12.0, true, EMERALD);
    p.text_center(gx + gw / 2.0, ty, &format!("{} {us}", target * 2), 11.0, false, DIM);
    p.text_center(gx + gw * 0.75, ty, &format!("{} {us}", target * 3), 11.0, false, DIM);
    p.text_right(gx + gw, ty, &format!("{} {us}", target * 4), 11.0, false, DIM);
}

/// Events per wakeup and the System box.
fn side(p: &mut P<'_>, sum: &ProbeSummary, lang: &str) {
    let t = |en: &'static str| tr(lang, en);
    let x = MARGIN + GRAPH_W + GAP;
    let w = CARD_W - MARGIN - x;
    let (y, h) = (ROW_Y, ROW_H);
    p.rect(x, y, w, h, TILE);
    p.frame(x, y, w, h, EDGE);
    let (ix, iw) = (x + 18.0, w - 36.0);
    let label = p.fit(t("EVENTS PER WAKEUP"), iw, 12.0, true);
    p.text(ix, y + 28.0, iw, &label, 12.0, true, MUTED);
    let bins = &sum.input.wakeup_bins;
    let max = bins.iter().copied().max().unwrap_or(0);
    let (by, bh) = (y + 40.0, 74.0);
    p.rect(ix, by + bh, iw, 1.0, EDGE);
    let cw = iw / bins.len() as f32;
    for (k, &v) in bins.iter().enumerate() {
        let cx = ix + k as f32 * cw;
        if v > 0 && max > 0 {
            let frac = (v as f64 / max as f64).sqrt() as f32;
            let hh = ((bh - 2.0) * frac).max(3.0);
            p.rect(cx + 5.0, by + bh - hh, cw - 10.0, hh, if k == 0 { EMERALD } else { CYAN });
        }
        p.text_center(cx + cw / 2.0, by + bh + 16.0, WAKEUP_LABELS[k], 10.0, false, DIM);
    }
    // System box.
    let sy = by + bh + 32.0;
    p.rect(ix, sy, iw, 1.0, EDGE);
    p.text(ix, sy + 24.0, iw, t("SYSTEM"), 12.0, true, MUTED);
    // Three rows of the platform's own facts and the mouse acceleration, in its tone colour.
    let mut rows: Vec<(&'static str, String, Rgb)> = sum
        .system_rows
        .iter()
        .take(3)
        .map(|r| (r.key, if r.value.is_empty() { "—".to_string() } else { r.value.clone() }, TEXT))
        .collect();
    if let Some(a) = &sum.mouse_accel {
        rows.push(("Mouse accel", a.text(lang), a.tone().map_or(MUTED, tone_colour)));
    }
    let mut ry = sy + SYS_ROW0;
    for (key, v, c) in rows {
        let key = p.fit(tr(lang, key), iw * 0.55, 12.0, false);
        let kw = p.text(ix, ry, iw * 0.55, &key, 12.0, false, MUTED);
        let v = p.fit(&v, iw - kw - 12.0, 12.0, true);
        p.text_right(ix + iw, ry, &v, 12.0, true, c);
        ry += SYS_ROW_H;
    }
}

/// Baseline of the System box's first row below its rule, and the row pitch: four rows end
/// 14 px above the panel's bottom edge.
pub const SYS_ROW0: f32 = 46.0;
pub const SYS_ROW_H: f32 = 20.0;

fn footer(p: &mut P<'_>, sum: &ProbeSummary, lang: &str) {
    let t = |en: &'static str| tr(lang, en);
    let y = CARD_H - FOOT_H;
    p.rect(0.0, y, CARD_W, FOOT_H, HEAD);
    p.rect(0.0, y, CARD_W, 1.0, EDGE);
    let url = match sum.badge_id() {
        Some(id) => format!("nfuaos.org/probe/v/{id}"),
        None => "nfuaos.org/probe".to_string(),
    };
    let uw = p.measure(&url, 16.0, true);
    p.text_right(CARD_W - MARGIN, y + FOOT_H / 2.0 + 0.36 * 16.0, &url, 16.0, true, CYAN);
    let dash = |v: &str| if v.trim().is_empty() { "—".to_string() } else { v.trim().to_string() };
    let items = [
        (t("OS"), dash(&sum.os_name)),
        (t("Kernel"), dash(&sum.kernel)),
        (t("CPU"), dash(&compact_hw(&sum.cpu))),
        (t("GPU"), dash(&compact_hw(&sum.gpu))),
        (t("Monitor"), dash(&sum.monitor)),
        (t("Mouse"), dash(&compact_hw(&sum.mouse))),
    ];
    let sep = 22.0;
    let avail = CARD_W - MARGIN - uw - 28.0 - MARGIN - sep * (items.len() - 1) as f32;
    let natural: Vec<f32> = items.iter().map(|(k, v)| p.measure(k, 10.0, true).max(p.measure(v, 13.0, true)) + 1.0).collect();
    let widths = share_widths(&natural, avail);
    let mut x = MARGIN;
    for (n, ((k, v), w)) in items.iter().zip(widths).enumerate() {
        if n > 0 {
            p.rect(x - sep / 2.0 - 0.5, y + 12.0, 1.0, FOOT_H - 24.0, EDGE);
        }
        let k = p.fit(k, w, 10.0, true);
        p.text(x, y + 22.0, w, &k, 10.0, true, DIM);
        let v = p.fit(v, w, 13.0, true);
        p.text(x, y + 41.0, w, &v, 13.0, true, TEXT);
        x += w + sep;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tab_divider_is_as_thick_as_a_border_at_every_scale() {
        for (scale, h) in [(1.0f32, 1), (1.25, 1), (1.5, 2), (1.75, 2), (2.0, 2), (3.0, 3)] {
            let (y, dh) = divider(36.0, scale);
            assert_eq!(dh, h, "@{scale}");
            assert_eq!(dh, border(1.0, scale));
            assert_eq!(y + dh, (36.0 * scale).round() as i32, "@{scale}: it ends on the strip's edge");
        }
    }
    use crate::summary::{DisplayStackKind, Platform};

    /// A canvas with a fixed-advance "font" that marks every pixel it touches.
    pub(crate) struct Grid {
        pub w: i32,
        pub h: i32,
        pub px: Vec<Rgb>,
        pub texts: Vec<(i32, i32, i32, String)>,
    }

    impl Grid {
        pub fn new(s: f32) -> Self {
            let (w, h) = card_size(s);
            Self { w: w as i32, h: h as i32, px: vec![(1, 2, 3); (w * h) as usize], texts: Vec::new() }
        }
        fn at(&self, x: i32, y: i32) -> Rgb {
            self.px[(y * self.w + x) as usize]
        }
    }

    impl Canvas for Grid {
        fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
            for yy in y.max(0)..(y + h).min(self.h) {
                for xx in x.max(0)..(x + w).min(self.w) {
                    self.px[(yy * self.w + xx) as usize] = c;
                }
            }
        }
        fn measure(&mut self, text: &str, px: u32, bold: bool) -> i32 {
            // Arial-like: 0.56 em per character, bold a little wider.
            let em = if bold { 0.6 } else { 0.55 };
            (text.chars().count() as f32 * px as f32 * em).ceil() as i32
        }
        fn draw(&mut self, x: i32, baseline: i32, clip_x1: i32, text: &str, px: u32, bold: bool, c: Rgb) -> i32 {
            let w = self.measure(text, px, bold).min(clip_x1 - x).max(0);
            let top = baseline - (px as f32 * 0.72) as i32;
            self.fill(x, top, w, (px as f32 * 0.72) as i32, c);
            self.texts.push((x, x + w, baseline, text.to_string()));
            w
        }
    }

    #[test]
    fn the_card_is_exactly_1200x630_and_in_palette_at_every_scale() {
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            assert_eq!(card_size(s), ((1200.0 * s).round() as u32, (630.0 * s).round() as u32));
            for lang in ["en", "uk"] {
                for platform in [Platform::Linux, Platform::Windows] {
                    let mut sum = crate::demo::summary(platform);
                    sum.validated_id = Some("7k9m2x4p".into());
                    let mut g = Grid::new(s);
                    render(&mut g, s, &sum, lang);
                    for (i, c) in g.px.iter().enumerate() {
                        assert!(PALETTE.contains(c), "{s} {lang}: {c:?} at {}", i);
                    }
                    // No text runs past the card or into the next tile.
                    for (x0, x1, by, t) in &g.texts {
                        assert!(*x0 >= 0 && *x1 <= g.w && *by <= g.h, "{s} {lang}: {t} at {x0}..{x1}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_accent_bar_follows_the_display_stack() {
        let s = 1.5;
        for (d, want) in [
            (DisplayStackKind::X11Uncomposited, EMERALD),
            (DisplayStackKind::WindowsFlipDirect, EMERALD),
            (DisplayStackKind::X11Composited, AMBER),
            (DisplayStackKind::WaylandComposited, CRIMSON),
            (DisplayStackKind::WindowsDwm, CRIMSON),
        ] {
            let mut sum = crate::demo::summary(Platform::Linux);
            sum.display_stack = Some(d);
            let mut g = Grid::new(s);
            render(&mut g, s, &sum, "en");
            let bar = border(2.0, s);
            assert_eq!(bar, 3);
            for x in [0, g.w / 2, g.w - 1] {
                for y in 0..bar {
                    assert_eq!(g.at(x, y), want, "{d:?}");
                }
                assert_ne!(g.at(x, bar), want, "{d:?}: the bar is {bar} px");
            }
            // The filled pill in the header's right half.
            let head = snap(0.0, HEAD_Y, CARD_W, HEAD_H, s);
            assert!((g.w * 3 / 4..g.w).any(|x| (head.1 + 4..head.1 + head.3 - 4).any(|y| g.at(x, y) == want)), "{d:?}");
        }
    }

    #[test]
    fn the_logo_is_a_strict_integer_3x3_grid() {
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let side = snap(MARGIN, 18.0, LOGO_W, LOGO_W, s);
            let cells = logo_cells(side.0, side.1, side.2.min(side.3));
            assert_eq!(cells.len(), 9);
            let sq = cells[0].2;
            assert!(cells.iter().all(|c| c.2 == sq), "{s}: equal square cells");
            let gap = cells[1].0 - (cells[0].0 + sq);
            assert!(gap >= 1 && cells[2].0 - (cells[1].0 + sq) == gap, "{s}: equal gaps");
            assert_eq!(cells[4].3, GOLD);
            assert_eq!(cells.iter().filter(|c| c.3 == CYAN).count(), 8);
        }
    }

    #[test]
    fn widths_are_shared_by_capping_the_widest() {
        assert_eq!(share_widths(&[10.0, 20.0], 100.0), vec![10.0, 20.0]);
        let w = share_widths(&[10.0, 200.0, 300.0], 210.0);
        assert_eq!(w, vec![10.0, 100.0, 100.0]);
        let mut m = |t: &str| t.chars().count() as f32;
        assert_eq!(fit_middle("abcdefghij", 5.0, &mut m), "ab…ij");
        assert_eq!(fit_middle("abc", 5.0, &mut m), "abc");
        assert_eq!(fmt_count(21_319, "en"), "21,319");
        assert_eq!(fmt_count(1_234_567, "uk"), "1\u{a0}234\u{a0}567");
        assert_eq!(fmt_count(7, "en"), "7");
    }

    #[test]
    fn small_jitter_keeps_its_decimal_and_hardware_names_lose_their_boilerplate() {
        assert_eq!(fmt_jitter(1.7, "en"), "1.7");
        assert_eq!(fmt_jitter(1.7, "uk"), "1,7");
        assert_eq!(fmt_jitter(0.04, "en"), "0.0");
        assert_eq!(fmt_jitter(9.94, "en"), "9.9");
        assert_eq!(fmt_jitter(9.96, "en"), "10");
        assert_eq!(fmt_jitter(109.4, "en"), "109");
        let mut sum = crate::demo::summary(Platform::Linux);
        sum.input.jitter_sigma_us = Some(1.74);
        let mut g = Grid::new(1.0);
        render(&mut g, 1.0, &sum, "en");
        assert!(g.texts.iter().any(|t| t.3.starts_with("Jitter σ 1.7 µs")), "{:?}", g.texts.iter().map(|t| &t.3).collect::<Vec<_>>());
        for (raw, short) in [
            ("AMD Ryzen 9 5950X 16-Core Processor", "AMD Ryzen 9 5950X"),
            ("AMD Ryzen 7 7800X3D 8-Core Processor", "AMD Ryzen 7 7800X3D"),
            ("12th Gen Intel(R) Core(TM) i7-1260P", "12th Gen Intel Core i7-1260P"),
            ("Intel(R) Core(TM) i7-8700K CPU @ 3.70GHz", "Intel Core i7-8700K"),
            ("NVIDIA GeForce RTX 4070 Ti", "RTX 4070 Ti"),
            ("AMD Radeon RX 7900 XTX", "AMD Radeon RX 7900 XTX"),
            ("Endgame Gear OP1w 4k v2 Wireless Gaming Mouse", "Endgame Gear OP1w 4k v2"),
            ("Logitech G Pro X Superlight", "Logitech G Pro X Superlight"),
            ("Gaming Mouse", "Gaming Mouse"),
            ("NVIDIA", "NVIDIA"),
            ("", ""),
        ] {
            assert_eq!(compact_hw(raw), short, "{raw}");
        }
        // The full names of a typical rig fit the footer whole at every scale.
        sum.cpu = "AMD Ryzen 9 5950X 16-Core Processor".into();
        sum.gpu = "NVIDIA GeForce RTX 4070 Ti".into();
        sum.mouse = "Endgame Gear OP1w 4k v2 Wireless Gaming Mouse".into();
        sum.demo = false;
        sum.validated_id = Some("7k9m2x4p".into());
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let mut g = Grid::new(s);
            render(&mut g, s, &sum, "en");
            for want in ["AMD Ryzen 9 5950X", "RTX 4070 Ti", "Endgame Gear OP1w 4k v2"] {
                assert!(g.texts.iter().any(|t| t.3 == want), "{want} at {s}: {:?}", g.texts.iter().filter(|t| t.2 > (580.0 * s) as i32).map(|t| &t.3).collect::<Vec<_>>());
            }
        }
    }

    #[test]
    fn the_validated_link_and_badge_are_stamped() {
        let mut sum = crate::demo::summary(Platform::Linux);
        // Sample numbers never carry a badge, whatever id they are given…
        sum.validated_id = Some("7k9m2x4p".into());
        let mut g = Grid::new(1.0);
        render(&mut g, 1.0, &sum, "en");
        assert!(!g.texts.iter().any(|t| t.3.contains("7k9m2x4p")), "no badge or permalink on a demo");
        // …a real run does (or a test render that asks for it).
        sum.validated_id = None;
        sum.demo = false;
        let mut g = Grid::new(1.0);
        render(&mut g, 1.0, &sum, "en");
        assert!(g.texts.iter().any(|t| t.3 == "nfuaos.org/probe"));
        assert!(g.texts.iter().any(|t| t.3 == "INPUT & FRAME PROOF"));
        sum.validated_id = Some("7k9m2x4p".into());
        let mut g = Grid::new(1.0);
        render(&mut g, 1.0, &sum, "en");
        assert!(g.texts.iter().any(|t| t.3 == "nfuaos.org/probe/v/7k9m2x4p"));
        assert!(g.texts.iter().any(|t| t.3 == "VALIDATED #7k9m2x4p"));
        // Ukrainian everywhere a word is drawn.
        let mut g = Grid::new(1.0);
        render(&mut g, 1.0, &sum, "uk");
        for en in ["POLLING · STABILITY", "REPORT INTERVALS", "EVENTS PER WAKEUP", "VALIDATED #7k9m2x4p", "Hz"] {
            assert!(!g.texts.iter().any(|t| t.3 == en), "{en} drawn in Ukrainian card");
        }
        assert!(g.texts.iter().any(|t| t.3 == "ПІДТВЕРДЖЕНО #7k9m2x4p"));
    }

    #[test]
    fn the_system_box_has_a_mouse_accel_row_in_its_tone() {
        use crate::accel::MouseAccelState;
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            for lang in ["en", "uk"] {
                for (state, want) in [
                    (MouseAccelState::from_libinput(Some(&[0, 1][..]), Some(0.0)), EMERALD),
                    (MouseAccelState::from_windows(false, 10), EMERALD),
                    (MouseAccelState::from_libinput(Some(&[1, 0][..]), Some(0.0)), CRIMSON),
                    (MouseAccelState::from_windows(true, 10), CRIMSON),
                    (MouseAccelState::from_windows(false, 14), AMBER),
                    (MouseAccelState::wayland(), MUTED),
                ] {
                    let mut sum = crate::demo::summary(Platform::Linux);
                    sum.mouse_accel = Some(state.clone());
                    let mut g = Grid::new(s);
                    render(&mut g, s, &sum, lang);
                    let key = tr(lang, "Mouse accel");
                    let k = g.texts.iter().find(|t| t.3 == key).unwrap_or_else(|| panic!("{s} {lang}: no {key}"));
                    let v = g.texts.iter().find(|t| t.3 == state.text(lang)).unwrap_or_else(|| panic!("{s} {lang}: no {}", state.text(lang)));
                    assert_eq!(k.2, v.2, "same baseline");
                    // Right-aligned to the box, clear of its key, inside the panel's bottom edge.
                    let x = MARGIN + GRAPH_W + GAP;
                    let panel = snap(x, ROW_Y, CARD_W - MARGIN - x, ROW_H, s);
                    assert!(v.0 > k.1, "{s} {lang}: value overlaps key");
                    assert!(v.1 <= panel.0 + panel.2 - border(1.0, s), "{s} {lang}: value past the box");
                    let descent = (12.0 * s * 0.25).ceil() as i32;
                    assert!(v.2 + descent < panel.1 + panel.3 - border(1.0, s), "{s} {lang}: row clipped by the box edge");
                    // The value is drawn in the state's colour.
                    let mid = v.2 - 2;
                    assert!((v.0..v.1).any(|xx| g.at(xx, mid) == want), "{s} {lang}: {state:?} not in {want:?}");
                    // And it is the 4th row: three platform rows above it.
                    let above = g.texts.iter().filter(|t| t.0 == k.0 && t.2 < k.2 && t.2 > k.2 - 4 * (SYS_ROW_H * s) as i32).count();
                    assert_eq!(above, 3, "{s} {lang}");
                }
            }
        }
        // No state, no row.
        let mut sum = crate::demo::summary(Platform::Windows);
        sum.mouse_accel = None;
        let mut g = Grid::new(1.0);
        render(&mut g, 1.0, &sum, "en");
        assert!(!g.texts.iter().any(|t| t.3 == "Mouse accel"));
    }

    #[test]
    fn without_a_frame_proof_the_fourth_tile_shows_wakeups() {
        let mut sum = crate::demo::summary(Platform::Linux);
        sum.frames = None;
        let mut g = Grid::new(1.0);
        render(&mut g, 1.0, &sum, "en");
        assert!(g.texts.iter().any(|t| t.3 == "0 OVERFLOW"));
        assert!(g.texts.iter().any(|t| t.3 == "Sustained 19.6 s"));
        sum.frames = crate::demo::summary(Platform::Windows).frames;
        let mut g = Grid::new(1.0);
        render(&mut g, 1.0, &sum, "en");
        assert!(g.texts.iter().any(|t| t.3 == "2 SKIPS"));
        assert!(g.texts.iter().any(|t| t.3 == "143.99"));
    }
}
