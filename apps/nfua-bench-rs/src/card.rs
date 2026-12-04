//! 1200x675 Privacy-Safe PNG Flex Card renderer (`Copy Flex Card` & `Save PNG`)
//! for NFUA-IDX v3.0 — 100% 1:1 visual parity with `nfua_bench/card.py` and zero tEXt/iTXt chunks.

use crate::assets::{self, AssetCache};
use crate::settings::{INDEX_VERSION, SEASON};
use crate::{history, privacy, scoring};
use nfua_common_rs::text::{FontRole, TextEngine, TextMode};
use nfua_common_rs::theme;
use serde_json::{Map, Value};
use std::fs;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, PathBuilder, Pixmap, Point,
    RadialGradient, Rect, SpreadMode, Stroke, Transform,
};

pub const CARD_W: u32 = 1200;
pub const CARD_H: u32 = 675;

fn rgb(hex: &str) -> (u8, u8, u8) {
    theme::hex_to_rgb(hex).unwrap_or((255, 255, 255))
}

fn color_rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color::from_rgba8(r, g, b, a)
}

fn rrect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

fn fill_rrect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, c: Color) {
    if let Some(p) = rrect(x, y, w, h, r) {
        let mut paint = Paint::default();
        paint.set_color(c);
        paint.anti_alias = true;
        pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn stroke_rrect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, c: Color, width: f32) {
    if let Some(p) = rrect(x, y, w, h, r) {
        let mut paint = Paint::default();
        paint.set_color(c);
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            ..Stroke::default()
        };
        pm.stroke_path(&p, &paint, &stroke, Transform::identity(), None);
    }
}

/// Draw UTF-8 line onto a `tiny-skia` RGBA `Pixmap` using `TextEngine` (swapping R/B for BGRA helper).
#[allow(clippy::too_many_arguments)]
fn draw_text_rgba(
    pm: &mut Pixmap,
    te: &mut TextEngine,
    x: i32,
    y_top: i32,
    box_w: i32,
    box_h: i32,
    text: &str,
    px: f32,
    role: FontRole,
    col: (u8, u8, u8),
    align_h: i8, // -1 left, 0 center, 1 right
) {
    let (asc, desc, _lh) = te.line_metrics(px, 1.0, role);
    let text_w = te.measure_width(text, px, 1.0, role);
    let ox = match align_h {
        0 => x + (box_w - text_w) / 2,
        1 => x + box_w - text_w,
        _ => x,
    };
    let baseline = y_top + (box_h + asc - desc) / 2;
    let w = pm.width();
    let h = pm.height();
    te.draw_line_bgra(
        pm.data_mut(),
        w,
        h,
        ox,
        baseline,
        x + box_w,
        text,
        px,
        1.0,
        role,
        (col.2, col.1, col.0),
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped_centered(
    pm: &mut Pixmap,
    te: &mut TextEngine,
    x: i32,
    y_top: i32,
    box_w: i32,
    max_lines: usize,
    text: &str,
    px: f32,
    role: FontRole,
    col: (u8, u8, u8),
) {
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let cand = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if te.measure_width(&cand, px, 1.0, role) <= box_w || cur.is_empty() {
            cur = cand;
        } else {
            lines.push(cur);
            cur = word.to_string();
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    let (_asc, _desc, lh) = te.line_metrics(px, 1.0, role);
    let step = (lh + 2).max(px as i32 + 2);
    for (i, line) in lines.into_iter().take(max_lines).enumerate() {
        draw_text_rgba(
            pm,
            te,
            x,
            y_top + (i as i32) * step,
            box_w,
            step,
            &line,
            px,
            role,
            col,
            0,
        );
    }
}

/// The compare delta exactly as the window and `--compare` show it: the compare result's own
/// `delta_text` (its % comes from the measured metrics), with the Elo-curve estimate only as a
/// fallback for delta objects without one. None for a zero delta.
fn delta_summary(delta: &Value) -> Option<String> {
    let d_elo = delta.get("delta_elo").and_then(Value::as_i64)?;
    if d_elo == 0 {
        return None;
    }
    Some(
        delta
            .get("delta_text")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(String::from)
            .unwrap_or_else(|| scoring::format_elo_delta(d_elo as f64, None, None)),
    )
}

pub fn render_pixmap(
    result: &Value,
    delta: Option<&Value>,
    extra_redact: &[&str],
) -> Result<Pixmap, String> {
    let mut pm = Pixmap::new(CARD_W, CARD_H).ok_or("could not allocate the card image")?;
    let mut te = TextEngine::new(None).ok_or("no usable font for the card")?;
    te.set_mode(TextMode::Smooth);
    let mut cache = AssetCache::default();

    let total_elo = history::run_elo(result);
    let tier = result
        .get("tier")
        .and_then(Value::as_str)
        .unwrap_or_else(|| scoring::tier_for(total_elo));
    let t_info = scoring::tier_info(tier);
    let accent = rgb(t_info.color);
    let glow = rgb(t_info.highlight);
    let w_pct = result
        .get("world_percentile")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| scoring::world_percentile(total_elo));

    let empty = Map::new();
    let specs = privacy::sanitize_specs(
        result
            .get("specs")
            .and_then(Value::as_object)
            .unwrap_or(&empty),
        extra_redact,
    );
    let cats = result
        .get("categories")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let weakest = result
        .get("weakest")
        .and_then(Value::as_object)
        .unwrap_or(&empty);

    // 1. Backdrop linear gradient
    if let Some(shader) = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(CARD_W as f32, CARD_H as f32),
        vec![
            GradientStop::new(0.0, color_rgba(0x0b, 0x10, 0x1b, 255)),
            GradientStop::new(0.55, color_rgba(0x11, 0x18, 0x27, 255)),
            GradientStop::new(1.0, color_rgba(0x09, 0x0d, 0x16, 255)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        let mut paint = Paint::default();
        paint.shader = shader;
        if let Some(rect) = Rect::from_xywh(0.0, 0.0, CARD_W as f32, CARD_H as f32) {
            pm.fill_rect(rect, &paint, Transform::identity(), None);
        }
    }

    // Tier radial glow behind right hero emblem
    if let Some(shader) = RadialGradient::new(
        Point::from_xy(969.0, 250.0),
        Point::from_xy(969.0, 250.0),
        300.0,
        vec![
            GradientStop::new(0.0, color_rgba(glow.0, glow.1, glow.2, 62)),
            GradientStop::new(0.55, color_rgba(accent.0, accent.1, accent.2, 18)),
            GradientStop::new(1.0, color_rgba(0, 0, 0, 0)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        let mut paint = Paint::default();
        paint.shader = shader;
        if let Some(rect) = Rect::from_xywh(0.0, 0.0, CARD_W as f32, CARD_H as f32) {
            pm.fill_rect(rect, &paint, Transform::identity(), None);
        }
    }

    // Subtle geometric grid
    let mut grid_paint = Paint::default();
    grid_paint.set_color(color_rgba(255, 255, 255, 10));
    for gx in (40..CARD_W).step_by(48) {
        if let Some(rect) = Rect::from_xywh(gx as f32, 0.0, 1.0, CARD_H as f32) {
            pm.fill_rect(rect, &grid_paint, Transform::identity(), None);
        }
    }
    for gy in (40..CARD_H).step_by(48) {
        if let Some(rect) = Rect::from_xywh(0.0, gy as f32, CARD_W as f32, 1.0) {
            pm.fill_rect(rect, &grid_paint, Transform::identity(), None);
        }
    }

    // Outer frame border
    stroke_rrect(
        &mut pm,
        14.0,
        14.0,
        (CARD_W - 28) as f32,
        (CARD_H - 28) as f32,
        20.0,
        color_rgba(255, 255, 255, 26),
        2.0,
    );

    // 2. Header strip + Version pill
    let title_w = te.measure_width("NFUA PERFORMANCE INDEX", 26.0, 1.0, FontRole::UiBold);
    let pill_w = 148;
    let pill_x = (46 + title_w + 18).clamp(420, 762 - pill_w);
    draw_text_rgba(
        &mut pm,
        &mut te,
        46,
        36,
        (pill_x - 56).max(200),
        36,
        "NFUA PERFORMANCE INDEX",
        26.0,
        FontRole::UiBold,
        (0xf3, 0xf6, 0xfc),
        -1,
    );

    fill_rrect(
        &mut pm,
        pill_x as f32,
        40.0,
        pill_w as f32,
        28.0,
        14.0,
        color_rgba(accent.0, accent.1, accent.2, 36),
    );
    stroke_rrect(
        &mut pm,
        pill_x as f32,
        40.0,
        pill_w as f32,
        28.0,
        14.0,
        color_rgba(accent.0, accent.1, accent.2, 255),
        1.5,
    );
    draw_text_rgba(
        &mut pm,
        &mut te,
        pill_x,
        40,
        pill_w,
        28,
        INDEX_VERSION,
        14.0,
        FontRole::UiBold,
        glow,
        0,
    );

    // Privacy-safe sanitized hardware spec strip
    let spec_raw = format!(
        "{}  ·  {}  ·  {}  ·  {}",
        specs.get("cpu").and_then(Value::as_str).unwrap_or("Unknown"),
        specs.get("gpu").and_then(Value::as_str).unwrap_or("Unknown"),
        specs.get("ram").and_then(Value::as_str).unwrap_or("Unknown"),
        specs
            .get("storage")
            .and_then(Value::as_str)
            .unwrap_or("Unknown"),
    );
    let spec_clean = privacy::sanitize_text(&spec_raw, extra_redact);
    let spec_elided = te.elide_right(&spec_clean, 720, 15.0, 1.0, FontRole::UiRegular);
    draw_text_rgba(
        &mut pm,
        &mut te,
        46,
        80,
        720,
        26,
        &spec_elided,
        15.0,
        FontRole::UiRegular,
        (0x9f, 0xb0, 0xc9),
        -1,
    );

    // 3. Left column: 6 Hardware Channels
    fill_rrect(
        &mut pm,
        44.0,
        122.0,
        718.0,
        472.0,
        16.0,
        color_rgba(15, 22, 35, 210),
    );
    stroke_rrect(
        &mut pm,
        44.0,
        122.0,
        718.0,
        472.0,
        16.0,
        color_rgba(255, 255, 255, 22),
        1.5,
    );

    let weak_balanced = weakest
        .get("balanced")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| weakest.get("key").map(Value::is_null).unwrap_or(true));
    let weak_key = weakest.get("key").and_then(Value::as_str);

    let mut y = 140i32;
    let row_h = 74i32;
    for key in scoring::CATEGORY_ORDER {
        let row = cats.get(key).and_then(Value::as_object).unwrap_or(&empty);
        let st = scoring::part_style(key);
        let elo = row
            .get("elo")
            .or_else(|| row.get("points"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let summary = privacy::sanitize_text(
            row.get("summary").and_then(Value::as_str).unwrap_or(""),
            extra_redact,
        );
        let is_weak = !weak_balanced && weak_key == Some(key);

        let gs = rgb(st.grad_start);
        let ge = rgb(st.grad_end);
        let tc = if is_weak {
            (0xff, 0xc8, 0x57)
        } else {
            rgb(st.text_hex)
        };

        // Left accent bar
        fill_rrect(
            &mut pm,
            56.0,
            (y + 6) as f32,
            3.5,
            50.0,
            1.5,
            color_rgba(gs.0, gs.1, gs.2, 255),
        );

        // Floating transparent part icon
        if let Some(icon_pm) = cache.part(st.icon, 64) {
            assets::draw_image_scaled(&mut pm, icon_pm, 68.0, (y + 10) as f32, 42.0, 42.0);
        }

        // Title
        draw_text_rgba(
            &mut pm,
            &mut te,
            122,
            y + 2,
            260,
            24,
            st.title,
            16.0,
            FontRole::UiBold,
            (0xe8, 0xee, 0xf9),
            -1,
        );

        // Optional delta
        if let Some(dp) = delta
            .and_then(|d| d.get("categories"))
            .and_then(|c| c.get(key))
            .and_then(|r| r.get("delta_pct"))
            .and_then(Value::as_f64)
        {
            if dp.abs() > 1e-6 {
                let sign = if dp > 0.0 { "+" } else { "" };
                let arrow = if dp >= 0.0 { "▲" } else { "▼" };
                let d_str = format!("{arrow} {sign}{dp:.1}%");
                let dc = if dp >= 0.0 {
                    (0x38, 0xf2, 0xaf)
                } else {
                    (0xff, 0x6b, 0x6b)
                };
                draw_text_rgba(
                    &mut pm,
                    &mut te,
                    420,
                    y + 2,
                    165,
                    24,
                    &d_str,
                    13.0,
                    FontRole::UiBold,
                    dc,
                    1,
                );
            }
        }

        // Elo readout
        let elo_text = format!("{} ELO", scoring::format_commas(elo));
        draw_text_rgba(
            &mut pm,
            &mut te,
            590,
            y + 2,
            150,
            24,
            &elo_text,
            16.0,
            FontRole::UiBold,
            tc,
            1,
        );

        // Raw summary
        let s_elided = te.elide_right(&summary, 616, 12.0, 1.0, FontRole::UiRegular);
        draw_text_rgba(
            &mut pm,
            &mut te,
            122,
            y + 26,
            616,
            18,
            &s_elided,
            12.0,
            FontRole::UiRegular,
            (0x8f, 0xa2, 0xbe),
            -1,
        );

        // Gradient progress bar
        fill_rrect(
            &mut pm,
            122.0,
            (y + 48) as f32,
            618.0,
            10.0,
            5.0,
            color_rgba(0x1e, 0x29, 0x3d, 255),
        );
        let frac = ((elo as f64) / (scoring::ELO_BAR_MAX as f64)).clamp(0.03, 1.0) as f32;
        let fill_w = 618.0 * frac;
        if let (Some(path), Some(shader)) = (
            rrect(122.0, (y + 48) as f32, fill_w, 10.0, 5.0),
            LinearGradient::new(
                Point::from_xy(122.0, 0.0),
                Point::from_xy(122.0 + fill_w, 0.0),
                vec![
                    GradientStop::new(0.0, color_rgba(gs.0, gs.1, gs.2, 255)),
                    GradientStop::new(1.0, color_rgba(ge.0, ge.1, ge.2, 255)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ),
        ) {
            let mut paint = Paint::default();
            paint.shader = shader;
            paint.anti_alias = true;
            pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
        y += row_h;
    }

    // 4. Right column: Hero Tier Emblem + Elo + World Percentile + Flex Badges + Limiting Factor
    fill_rrect(
        &mut pm,
        784.0,
        122.0,
        370.0,
        472.0,
        18.0,
        color_rgba(15, 22, 35, 225),
    );
    stroke_rrect(
        &mut pm,
        784.0,
        122.0,
        370.0,
        472.0,
        18.0,
        color_rgba(accent.0, accent.1, accent.2, 110),
        2.0,
    );

    if let Some(tier_pm) = cache.tier(t_info.icon) {
        assets::draw_image_scaled(&mut pm, tier_pm, 969.0 - 66.0, 138.0, 132.0, 132.0);
    }

    let hero_elo = format!("{} ELO", scoring::format_commas(total_elo));
    draw_text_rgba(
        &mut pm,
        &mut te,
        804,
        272,
        330,
        44,
        &hero_elo,
        36.0,
        FontRole::UiBold,
        (255, 255, 255),
        0,
    );

    // Tier Pill
    fill_rrect(
        &mut pm,
        869.0,
        322.0,
        200.0,
        32.0,
        16.0,
        color_rgba(accent.0, accent.1, accent.2, 55),
    );
    stroke_rrect(
        &mut pm,
        869.0,
        322.0,
        200.0,
        32.0,
        16.0,
        color_rgba(glow.0, glow.1, glow.2, 255),
        1.8,
    );
    draw_text_rgba(
        &mut pm,
        &mut te,
        869,
        322,
        200,
        32,
        &tier.to_ascii_uppercase(),
        14.0,
        FontRole::UiBold,
        (255, 255, 255),
        0,
    );

    // World Percentile + Compare delta
    let mut pct_line = format!("Top {w_pct}% in the world");
    if let Some(d_txt) = delta.and_then(delta_summary) {
        pct_line = format!("{pct_line}  ·  {d_txt}");
    }
    draw_text_rgba(
        &mut pm,
        &mut te,
        800,
        362,
        338,
        22,
        &pct_line,
        13.0,
        FontRole::UiBold,
        glow,
        0,
    );

    // Flex / Roast badges (up to 4 compact pills, up to 2 rows)
    let mut shown_tags: Vec<String> = Vec::new();
    if let Some(arr) = result.get("flex_tags").and_then(Value::as_array) {
        for t in arr {
            if let Some(lbl) = t.get("label").and_then(Value::as_str) {
                let s = privacy::sanitize_text(lbl, extra_redact);
                if !s.is_empty() {
                    shown_tags.push(s);
                    if shown_tags.len() >= 4 {
                        break;
                    }
                }
            }
        }
    }
    if !shown_tags.is_empty() {
        let mut rows: Vec<Vec<(String, i32)>> = Vec::new();
        let mut cur_row: Vec<(String, i32)> = Vec::new();
        let mut cur_w = 0i32;
        for lbl in shown_tags {
            let pw = te.measure_width(&lbl, 11.0, 1.0, FontRole::UiBold) + 20;
            if !cur_row.is_empty() && cur_w + 8 + pw > 330 {
                rows.push(cur_row);
                cur_row = vec![(lbl, pw)];
                cur_w = pw;
            } else {
                if !cur_row.is_empty() {
                    cur_w += 8;
                }
                cur_row.push((lbl, pw));
                cur_w += pw;
            }
        }
        if !cur_row.is_empty() {
            rows.push(cur_row);
        }
        let mut bx_row_y = 394i32;
        for r_items in rows.into_iter().take(2) {
            let tot_w: i32 = r_items.iter().map(|(_, w)| *w).sum::<i32>()
                + (r_items.len().saturating_sub(1) as i32) * 8;
            let mut rx = 969 - tot_w / 2;
            for (lbl, pw) in r_items {
                fill_rrect(
                    &mut pm,
                    rx as f32,
                    bx_row_y as f32,
                    pw as f32,
                    22.0,
                    11.0,
                    color_rgba(255, 255, 255, 16),
                );
                stroke_rrect(
                    &mut pm,
                    rx as f32,
                    bx_row_y as f32,
                    pw as f32,
                    22.0,
                    11.0,
                    color_rgba(accent.0, accent.1, accent.2, 120),
                    1.0,
                );
                draw_text_rgba(
                    &mut pm,
                    &mut te,
                    rx,
                    bx_row_y,
                    pw,
                    22,
                    &lbl,
                    11.0,
                    FontRole::UiBold,
                    (0xe2, 0xe8, 0xf0),
                    0,
                );
                rx += pw + 8;
            }
            bx_row_y += 28;
        }
    }

    // Limiting Factor / System Balance
    let w_title = privacy::sanitize_text(
        weakest
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("Balanced System"),
        extra_redact,
    );
    let w_tip = privacy::sanitize_text(
        weakest.get("tip").and_then(Value::as_str).unwrap_or(""),
        extra_redact,
    );
    let (w_hdr_col, w_hdr_text) = if weak_balanced {
        ((0x38, 0xf2, 0xaf), "System Balance: Well Balanced".to_string())
    } else {
        let w_elo = weakest
            .get("elo")
            .or_else(|| weakest.get("points"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        (
            (0xff, 0xc8, 0x57),
            format!(
                "Limiting Factor: {} ({} ELO)",
                w_title,
                scoring::format_commas(w_elo)
            ),
        )
    };
    draw_wrapped_centered(
        &mut pm,
        &mut te,
        804,
        462,
        330,
        2,
        &w_hdr_text,
        13.0,
        FontRole::UiBold,
        w_hdr_col,
    );
    draw_wrapped_centered(
        &mut pm,
        &mut te,
        808,
        502,
        322,
        4,
        &w_tip,
        12.0,
        FontRole::UiRegular,
        (0xb8, 0xc5, 0xda),
    );

    // 5. Bottom Footer + NFUA OS corner stamp
    let mut mode_tag = if result.get("quick").and_then(Value::as_bool).unwrap_or(false) {
        "Quick Mode".to_string()
    } else {
        "Full Calibration".to_string()
    };
    if cats
        .get("graphics_3d")
        .and_then(|g| g.get("software_renderer"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        mode_tag.push_str("  ·  Software GL Fallback");
    }
    let footer_txt = format!(
        "{}  ·  {}  ·  Privacy-Safe Card  ·  {}",
        specs
            .get("display")
            .and_then(Value::as_str)
            .unwrap_or("Unknown"),
        SEASON,
        mode_tag
    );
    draw_text_rgba(
        &mut pm,
        &mut te,
        46,
        614,
        720,
        28,
        &footer_txt,
        13.0,
        FontRole::UiRegular,
        (0x6e, 0x80, 0x9d),
        -1,
    );

    fill_rrect(
        &mut pm,
        1018.0,
        610.0,
        136.0,
        34.0,
        8.0,
        color_rgba(accent.0, accent.1, accent.2, 42),
    );
    stroke_rrect(
        &mut pm,
        1018.0,
        610.0,
        136.0,
        34.0,
        8.0,
        color_rgba(accent.0, accent.1, accent.2, 255),
        1.5,
    );
    draw_text_rgba(
        &mut pm,
        &mut te,
        1018,
        610,
        136,
        34,
        "NFUA OS",
        15.0,
        FontRole::UiBold,
        (255, 255, 255),
        0,
    );

    Ok(pm)
}

/// Encode premultiplied RGBA `Pixmap` to unpremultiplied RGBA PNG bytes with ZERO tEXt/iTXt chunks.
pub fn encode_pixmap_png(pm: &Pixmap) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(128 * 1024);
    {
        let mut enc = png::Encoder::new(&mut out, pm.width(), pm.height());
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| e.to_string())?;
        let mut straight = vec![0u8; pm.data().len()];
        for (src, dst) in pm.data().chunks_exact(4).zip(straight.chunks_exact_mut(4)) {
            let a = src[3];
            if a == 255 {
                dst.copy_from_slice(src);
            } else if a == 0 {
                dst.fill(0);
            } else {
                let af = a as f32 / 255.0;
                dst[0] = ((src[0] as f32 / af).round().clamp(0.0, 255.0)) as u8;
                dst[1] = ((src[1] as f32 / af).round().clamp(0.0, 255.0)) as u8;
                dst[2] = ((src[2] as f32 / af).round().clamp(0.0, 255.0)) as u8;
                dst[3] = a;
            }
        }
        writer.write_image_data(&straight).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

pub fn png_bytes(
    result: &Value,
    delta: Option<&Value>,
    extra_redact: &[&str],
) -> Result<Vec<u8>, String> {
    let pm = render_pixmap(result, delta, extra_redact)?;
    encode_pixmap_png(&pm)
}

pub fn save_png(
    result: &Value,
    out_path: &Path,
    delta: Option<&Value>,
    extra_redact: &[&str],
) -> Result<PathBuf, String> {
    let bytes = png_bytes(result, delta, extra_redact)?;
    let abs = if out_path.is_absolute() {
        out_path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(out_path)
    };
    if let Some(parent) = abs.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    write_bytes_atomic(&abs, &bytes).map_err(|e| e.to_string())?;
    Ok(abs)
}

/// Write `bytes` to `path` via a fresh `O_EXCL` temp sibling (never follows a planted
/// symlink, never clobbers another writer's temp) + `rename`; the temp is removed on failure.
fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp.{}", std::process::id()));
    let tmp = path.with_file_name(name);
    let _ = fs::remove_file(&tmp);
    let res = (|| {
        let f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp)?;
        let mut bw = BufWriter::new(f);
        bw.write_all(bytes)?;
        bw.flush()?;
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn card_delta_matches_compare_text() {
        // Same compare object the window shows as "-11 ELO (-3.7%)": the card must not
        // recompute a different % from the composite Elo curve.
        let d = json!({"delta_elo": -11, "delta_pct": -3.7, "delta_text": "-11 ELO (-3.7%)"});
        assert_eq!(delta_summary(&d).as_deref(), Some("-11 ELO (-3.7%)"));
        assert_ne!(
            delta_summary(&d),
            Some(scoring::format_elo_delta(-11.0, None, None))
        );
        // Fallback without delta_text, and nothing for a zero delta.
        assert_eq!(
            delta_summary(&json!({"delta_elo": 65})),
            Some(scoring::format_elo_delta(65.0, None, None))
        );
        assert_eq!(delta_summary(&json!({"delta_elo": 0, "delta_text": "0 ELO"})), None);
    }
}
