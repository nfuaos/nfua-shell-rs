//! 1:1 pixel-perfect renderer for the `Super+P` Display Projection Switcher Flyout.
//!
//! Matches `nfua-settings/projectflyout.py` + `nfua-settings/look.py` at 100%–200% HiDPI:
//! - Right-edge 360 logical px full-height pane with 1px left popup border
//! - Regular 20px "Project" heading
//! - 4 exact 72px tiles (`PC screen only`, `Duplicate`, `Extend`, `Second screen only`)
//!   with crisp integer-snapped two-monitor vector glyphs (filled/outlined + bold "1"/"2")
//!   and 2px keyboard focus rectangle
//! - Refresh rate quick-pills row (`60 Hz`, `120 Hz`, `160 Hz`, ...) with 3px rounded corners
//! - Single-display "Only one display found." + "Detect" button state
//! - Error/status message area + pinned bottom "Display settings" link

use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot};

use crate::topology::{choice_title, TopologySnapshot, CHOICES};

pub const PANEL_W: i32 = 360;
pub const TILE_H: i32 = 72;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HitRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl HitRect {
    pub fn contains(self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HoverTarget {
    #[default]
    None,
    Tile(usize),
    Rate(usize),
    Detect,
    DisplaySettings,
}

#[derive(Debug, Clone, Default)]
pub struct HitRegions {
    pub tiles: [HitRect; 4],
    pub rates: Vec<(i32, HitRect)>,
    pub detect: Option<HitRect>,
    pub display_settings: HitRect,
}

impl HitRegions {
    pub fn hit_test(&self, px: i32, py: i32, tiles_enabled: bool, busy: bool) -> HoverTarget {
        if tiles_enabled && !busy {
            for (idx, r) in self.tiles.iter().enumerate() {
                if r.contains(px, py) {
                    return HoverTarget::Tile(idx);
                }
            }
        }
        if !busy {
            for (idx, (_, r)) in self.rates.iter().enumerate() {
                if r.contains(px, py) {
                    return HoverTarget::Rate(idx);
                }
            }
            if let Some(dr) = self.detect {
                if dr.contains(px, py) {
                    return HoverTarget::Detect;
                }
            }
        }
        if self.display_settings.contains(px, py) {
            return HoverTarget::DisplaySettings;
        }
        HoverTarget::None
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub nav: (u8, u8, u8),
    pub popup_border: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub dim: (u8, u8, u8),
    pub disabled: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub sel: (u8, u8, u8),
    pub sel_text: (u8, u8, u8),
    pub control: (u8, u8, u8),
    pub button_hover: (u8, u8, u8),
    pub link: (u8, u8, u8),
    pub link_hover: (u8, u8, u8),
    pub err: (u8, u8, u8),
}

impl Palette {
    pub fn from_theme(th: &ThemeSnapshot) -> Self {
        let light = th.apps_mode == ThemeMode::Light;
        let accent = theme::hex_to_rgb(&th.accent).unwrap_or((0, 120, 215));
        let sel = if light && accent == (0, 120, 215) {
            (0, 103, 192) // #0067c0 (look.py s_sel in light mode)
        } else {
            accent
        };
        if light {
            Self {
                nav: (242, 242, 242),          // #f2f2f2
                popup_border: (198, 198, 198), // #c6c6c6
                hover: (218, 218, 218),        // #dadada
                text: (0, 0, 0),               // #000000
                dim: (92, 92, 92),             // #5c5c5c
                disabled: (122, 122, 122),     // #7a7a7a
                accent,
                sel,
                sel_text: ink_on(accent),
                control: (204, 204, 204),      // #cccccc
                button_hover: (122, 122, 122), // #7a7a7a
                link: (0, 99, 177),            // #0063b1
                link_hover: (92, 92, 92),      // #5c5c5c
                err: (197, 15, 31),            // #c50f1f
            }
        } else {
            Self {
                nav: (31, 31, 31),             // #1f1f1f
                popup_border: (85, 85, 85),    // #555555
                hover: (47, 47, 47),           // #2f2f2f
                text: (255, 255, 255),         // #ffffff
                dim: (160, 160, 160),          // #a0a0a0
                disabled: (119, 119, 119),     // #777777
                accent,
                sel,
                sel_text: ink_on(accent),
                control: (51, 51, 51),         // #333333
                button_hover: (133, 133, 133), // #858585
                link: (76, 166, 232),          // #4ca6e8
                link_hover: (160, 160, 160),   // #a0a0a0
                err: (255, 107, 107),          // #ff6b6b
            }
        }
    }
}

/// Exact luminance contrast rule from `projectflyout.py::ink_on`.
pub fn ink_on(rgb: (u8, u8, u8)) -> (u8, u8, u8) {
    let luma = 0.299 * f64::from(rgb.0) + 0.587 * f64::from(rgb.1) + 0.114 * f64::from(rgb.2);
    if luma >= 128.0 {
        (0, 0, 0)
    } else {
        (255, 255, 255)
    }
}

/// Draw a crisp rounded rectangle (filled + optional 1px outline) directly into BGRA surface.
#[allow(clippy::too_many_arguments)]
fn draw_rounded_pill(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    fill: (u8, u8, u8),
    border: Option<(i32, (u8, u8, u8))>,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius.max(0).min(w / 2).min(h / 2);
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let rf = r as f32;

    let (b_thick, b_col) = border.unwrap_or((0, fill));
    let inner_r = (rf - b_thick as f32).max(0.0);

    for iy in 0..h {
        let py = y + iy;
        if py < 0 || py >= bh {
            continue;
        }
        let dy = if iy < r {
            rf - 0.5 - iy as f32
        } else if iy >= h - r {
            iy as f32 - (h - r) as f32 + 0.5
        } else {
            0.0
        };
        for ix in 0..w {
            let px = x + ix;
            if px < 0 || px >= bw {
                continue;
            }
            let dx = if ix < r {
                rf - 0.5 - ix as f32
            } else if ix >= w - r {
                ix as f32 - (w - r) as f32 + 0.5
            } else {
                0.0
            };
            let dist = (dx * dx + dy * dy).sqrt();
            if r > 0 && dist > rf + 0.25 {
                continue;
            }
            let is_border = if b_thick > 0 {
                if r > 0 && (dx > 0.0 || dy > 0.0) {
                    dist >= inner_r
                } else {
                    ix < b_thick || ix >= w - b_thick || iy < b_thick || iy >= h - b_thick
                }
            } else {
                false
            };
            let col = if is_border { b_col } else { fill };
            let off = ((py as usize) * stride + px as usize) * 4;
            buf[off] = col.2;
            buf[off + 1] = col.1;
            buf[off + 2] = col.0;
            buf[off + 3] = 255;
        }
    }
}

/// Paint exact two-monitor vector glyph matching `projectflyout.py::paint_glyph`.
///
/// Crisp non-antialiased 1 logical px strokes (`scale` physical px), filled vs outline
/// monitor rectangles, stand stem + base, and centered bold `"1"`/`"2"` with exact `ink_on`.
#[allow(clippy::too_many_arguments)]
fn paint_glyph(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    rect_x: f32,
    rect_y: f32,
    rect_w: f32,
    rect_h: f32,
    choice: &str,
    colour: (u8, u8, u8),
    scale: f32,
) {
    let sw = scale.round().max(1.0) as i32;
    let mw = rect_w * 0.42;
    let mh = rect_h * 0.34;
    let top = rect_y + rect_h * 0.30;
    let stem_h = (rect_h * 0.08 * scale).round().max(2.0) as i32;
    let num_px = (mh * 0.55).floor().max(6.0);

    let mut draw_mon = |mx: f32, on: bool, mark: &str| {
        let x0 = (mx * scale).round() as i32;
        let y0 = (top * scale).round() as i32;
        let w = (mw * scale).round() as i32;
        let h = (mh * scale).round() as i32;
        if on {
            surf.fill_rect(x0, y0, w, h, colour);
        } else {
            surf.stroke_rect(x0, y0, w, h, sw, colour);
        }
        // Stand stem
        let cx = x0 + w / 2 - sw / 2;
        surf.fill_rect(cx, y0 + h, sw, stem_h, colour);
        // Stand base
        let bx0 = x0 + ((mw * 0.30) * scale).round() as i32;
        let bx1 = x0 + ((mw * 0.70) * scale).round() as i32;
        surf.fill_rect(bx0, y0 + h + stem_h - sw / 2, (bx1 - bx0).max(sw), sw, colour);

        // Centered bold number "1" or "2"
        if !mark.is_empty() {
            let num_col = if on { ink_on(colour) } else { colour };
            let lay = text.layout_line(mark, num_px, scale, FontRole::UiBold);
            let tx = x0 + (w - lay.width_phys) / 2;
            // Center cap height visually inside the monitor rectangle
            let cap_h = (lay.ascent_phys as f32 * 0.80).round() as i32;
            let ty = y0 + (h + cap_h) / 2 + (0.5 * scale).round() as i32;
            surf.draw_text(
                text,
                tx,
                ty,
                x0 + w,
                mark,
                num_px,
                scale,
                FontRole::UiBold,
                num_col,
            );
        }
    };

    let left = rect_x + rect_w * 0.04;
    let right = rect_x + rect_w * 0.54;
    match choice {
        "pc" => {
            draw_mon(left, true, "1");
            draw_mon(right, false, "2");
        }
        "duplicate" => {
            draw_mon(left, true, "1");
            draw_mon(right, true, "1");
        }
        "extend" => {
            draw_mon(left, true, "1");
            draw_mon(right, true, "2");
        }
        _ => {
            draw_mon(left, false, "1");
            draw_mon(right, true, "2");
        }
    }
}

fn wrap_lines(
    text: &mut TextEngine,
    msg: &str,
    max_w: i32,
    logical_px: f32,
    scale: f32,
    role: FontRole,
) -> Vec<String> {
    let mut lines = Vec::new();
    for para in msg.lines() {
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let cand = if cur.is_empty() {
                word.to_string()
            } else {
                format!("{cur} {word}")
            };
            let w = text.layout_line(&cand, logical_px, scale, role).width_phys;
            if w <= max_w || cur.is_empty() {
                cur = cand;
            } else {
                lines.push(cur);
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    lines
}

pub struct RenderState<'a> {
    pub snap: &'a TopologySnapshot,
    pub selected: usize,
    pub hovered: HoverTarget,
    pub busy: bool,
    pub message: &'a str,
    pub message_is_err: bool,
    pub theme: &'a ThemeSnapshot,
    pub scale: f32,
}

/// Render the entire flyout pane atomically into `surf` and return exact hit-test rects.
pub fn render_flyout(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    st: &RenderState<'_>,
) -> HitRegions {
    let scale = st.scale;
    let s = |v: f32| (v * scale).round() as i32;
    let pw = surf.width() as i32;
    let ph = surf.height() as i32;
    let pal = Palette::from_theme(st.theme);

    let one_display = st.snap.outs.len() < 2;
    let tiles_enabled = !one_display && !st.busy;

    // Panel background + 1 logical px left border
    surf.clear(pal.nav);
    surf.fill_rect(0, 0, s(1.0).max(1), ph, pal.popup_border);

    // Heading: "Project" (20px Regular, top margin 24, left 20, bottom margin 16 -> ends at y=63)
    let (a_title, _, _) = text.line_metrics(20.0, scale, FontRole::UiRegular);
    surf.draw_text(
        text,
        s(20.0),
        s(24.0) + a_title + s(1.0),
        pw - s(20.0),
        "Project",
        20.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    // 4 Tiles (exact logical y = 63, 135, 207, 279; height = 72; spacing = 0)
    let mut tile_rects = [HitRect::default(); 4];
    let tile_h = s(TILE_H as f32);
    let mut cur_y_log = 63.0f32;
    let (a_tile, d_tile, _) = text.line_metrics(15.0, scale, FontRole::UiRegular);

    for (idx, &choice_id) in CHOICES.iter().enumerate() {
        let ty = s(cur_y_log);
        let is_current = !one_display && st.snap.choice.as_deref() == Some(choice_id);
        let is_selected = idx == st.selected;
        let is_hovered = st.hovered == HoverTarget::Tile(idx) && tiles_enabled;

        if is_current {
            surf.fill_rect(0, ty, pw, tile_h, pal.accent);
        } else if is_hovered {
            surf.fill_rect(s(1.0).max(1), ty, pw - s(1.0).max(1), tile_h, pal.hover);
        }

        let ink = if is_current {
            pal.sel_text
        } else if tiles_enabled {
            pal.text
        } else {
            pal.disabled
        };

        // Two-monitor vector diagram at tile-local (20, 8, 56, 56)
        paint_glyph(
            surf,
            text,
            20.0,
            cur_y_log + 8.0,
            56.0,
            (TILE_H - 16) as f32,
            choice_id,
            ink,
            scale,
        );

        // Single vertically centered 15px Regular title at x = 92
        let text_baseline = ty + (tile_h + a_tile - d_tile) / 2;
        surf.draw_text(
            text,
            s(92.0),
            text_baseline,
            pw - s(8.0),
            choice_title(choice_id),
            15.0,
            scale,
            FontRole::UiRegular,
            ink,
        );

        // 2 logical px keyboard focus border (inset 1 logical px) when selected & enabled
        if is_selected && tiles_enabled {
            // On the accent fill use the accent's own ink so a light accent keeps a visible ring.
            let focus_col = if is_current { pal.sel_text } else { pal.text };
            let inset = s(1.0).max(1);
            let thick = s(2.0).max(2);
            surf.stroke_rect(inset, ty + inset, pw - inset * 2, tile_h - inset * 2, thick, focus_col);
        }

        tile_rects[idx] = HitRect {
            x: 0,
            y: ty,
            w: pw,
            h: tile_h,
        };
        cur_y_log += TILE_H as f32;
    }

    // Refresh rate quick-pills section (when >= 2 clean rates available)
    let mut rate_hits: Vec<(i32, HitRect)> = Vec::new();
    if st.snap.rates.len() >= 2 {
        cur_y_log += 12.0;
        let (a_rh, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            s(20.0),
            s(cur_y_log) + a_rh,
            pw - s(20.0),
            "Refresh rate",
            12.0,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        cur_y_log += 20.5;

        let pill_y = s(cur_y_log);
        let pill_h = s(24.0);
        let pill_pad_x = s(10.0);
        let pill_gap = s(6.0);
        let pill_rad = s(3.0);
        let border_w = s(1.0).max(1);
        let (a_r, d_r, _) = text.line_metrics(13.0, scale, FontRole::UiRegular);

        let mut px = s(20.0);
        for (idx, &hz) in st.snap.rates.iter().enumerate() {
            let lbl = format!("{hz} Hz");
            let tw = text.layout_line(&lbl, 13.0, scale, FontRole::UiRegular).width_phys;
            let pill_w = (tw + pill_pad_x * 2).max(s(54.0));
            if px + pill_w > pw - s(16.0) {
                break;
            }
            let is_cur = st.snap.current_rate == Some(hz);
            let is_hov = st.hovered == HoverTarget::Rate(idx) && !st.busy;
            let bg = if is_cur { pal.sel } else { pal.control };
            let fg = if is_cur {
                pal.sel_text
            } else if st.busy {
                pal.disabled
            } else {
                pal.text
            };
            let border = if is_hov {
                Some((border_w, pal.button_hover))
            } else {
                None
            };
            draw_rounded_pill(surf, px, pill_y, pill_w, pill_h, pill_rad, bg, border);
            let tx = px + (pill_w - tw) / 2;
            let ty = pill_y + (pill_h + a_r - d_r) / 2;
            surf.draw_text(
                text,
                tx,
                ty,
                px + pill_w - s(2.0),
                &lbl,
                13.0,
                scale,
                FontRole::UiRegular,
                fg,
            );
            rate_hits.push((
                hz,
                HitRect {
                    x: px,
                    y: pill_y,
                    w: pill_w,
                    h: pill_h,
                },
            ));
            px += pill_w + pill_gap;
        }
        cur_y_log += 28.0;
    }

    // Single-display message + Detect button
    let mut detect_rect = None;
    if one_display {
        cur_y_log += 16.0;
        let (a_one, _, _) = text.line_metrics(14.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            s(20.0),
            s(cur_y_log) + a_one,
            pw - s(20.0),
            "Only one display found.",
            14.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        cur_y_log += 24.5;

        let bx = s(20.0);
        let by = s(cur_y_log);
        let bh = s(28.0);
        let lbl = "Detect";
        let tw = text.layout_line(lbl, 14.0, scale, FontRole::UiRegular).width_phys;
        let bw = (tw + s(36.0)).max(s(80.0));
        let is_hov = st.hovered == HoverTarget::Detect && !st.busy;
        surf.fill_rect(bx, by, bw, bh, pal.control);
        if is_hov {
            surf.stroke_rect(bx, by, bw, bh, s(2.0).max(2), pal.button_hover);
        }
        let (a_b, d_b, _) = text.line_metrics(14.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            bx + (bw - tw) / 2,
            by + (bh + a_b - d_b) / 2,
            bx + bw - s(2.0),
            lbl,
            14.0,
            scale,
            FontRole::UiRegular,
            if st.busy { pal.disabled } else { pal.text },
        );
        detect_rect = Some(HitRect {
            x: bx,
            y: by,
            w: bw,
            h: bh,
        });
        cur_y_log += 32.0;
    }

    // Optional error / status message (word-wrapped)
    if !st.message.is_empty() {
        cur_y_log += 12.0;
        let (a_m, _, lh_m) = text.line_metrics(14.0, scale, FontRole::UiRegular);
        let m_col = if st.message_is_err { pal.err } else { pal.text };
        let lines = wrap_lines(text, st.message, pw - s(40.0), 14.0, scale, FontRole::UiRegular);
        let mut my = s(cur_y_log);
        for ln in lines.iter().take(6) {
            if my + lh_m >= ph - s(56.0) {
                break;
            }
            surf.draw_text(
                text,
                s(20.0),
                my + a_m,
                pw - s(20.0),
                ln,
                14.0,
                scale,
                FontRole::UiRegular,
                m_col,
            );
            my += lh_m + s(2.0);
        }
    }

    // Bottom pinned footer link: "Display settings"
    let link_lbl = "Display settings";
    let (a_lk, d_lk, _) = text.line_metrics(14.0, scale, FontRole::UiRegular);
    let lk_w = text
        .layout_line(link_lbl, 14.0, scale, FontRole::UiRegular)
        .width_phys;
    let lk_x = s(20.0);
    let lk_h = s(28.0);
    let lk_y = ph - s(16.0) - lk_h;
    let lk_col = if st.hovered == HoverTarget::DisplaySettings {
        pal.link_hover
    } else {
        pal.link
    };
    surf.draw_text(
        text,
        lk_x,
        lk_y + (lk_h + a_lk - d_lk) / 2,
        pw - s(20.0),
        link_lbl,
        14.0,
        scale,
        FontRole::UiRegular,
        lk_col,
    );

    let display_settings = HitRect {
        x: s(14.0),
        y: lk_y,
        w: lk_w + s(12.0),
        h: lk_h,
    };

    HitRegions {
        tiles: tile_rects,
        rates: rate_hits,
        detect: detect_rect,
        display_settings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ink_on_contrast_parity() {
        assert_eq!(ink_on((255, 255, 255)), (0, 0, 0));
        assert_eq!(ink_on((0, 0, 0)), (255, 255, 255));
        assert_eq!(ink_on((119, 119, 119)), (255, 255, 255)); // #777777 dark disabled
        assert_eq!(ink_on((122, 122, 122)), (255, 255, 255)); // #7a7a7a light disabled
        assert_eq!(ink_on((0, 120, 215)), (255, 255, 255));   // #0078d7 accent
    }

    #[test]
    fn test_palette_dark_and_light() {
        let dark = ThemeSnapshot {
            apps_mode: ThemeMode::Dark,
            shell_mode: ThemeMode::Dark,
            accent: "#0078d7".into(),
            font_smoothing: theme::FontSmoothing::Off,
        };
        let p_d = Palette::from_theme(&dark);
        assert_eq!(p_d.nav, (31, 31, 31));
        assert_eq!(p_d.popup_border, (85, 85, 85));
        assert_eq!(p_d.sel, (0, 120, 215));

        let light = ThemeSnapshot {
            apps_mode: ThemeMode::Light,
            shell_mode: ThemeMode::Light,
            accent: "#0078d7".into(),
            font_smoothing: theme::FontSmoothing::Off,
        };
        let p_l = Palette::from_theme(&light);
        assert_eq!(p_l.nav, (242, 242, 242));
        assert_eq!(p_l.popup_border, (198, 198, 198));
        assert_eq!(p_l.sel, (0, 103, 192));
    }

    fn snap_two() -> TopologySnapshot {
        let text = "A connected primary 1920x1080+0+0 normal (normal)\n   1920x1080 60.00*+ 120.00\nB connected\n   1280x720 60.00+\n";
        let outs = crate::topology::parse_xrandr_verbose(text);
        crate::topology::build_snapshot(outs, &serde_json::Map::new()).0
    }

    #[test]
    fn flyout_renders_on_tiny_and_huge_surfaces_in_both_themes() {
        let mut eng = TextEngine::new(None).expect("text engine");
        let snap = snap_two();
        let empty = TopologySnapshot::default();
        for (w, h) in [(1u32, 1u32), (3, 2000), (720, 4), (720, 2160)] {
            for mode in [ThemeMode::Dark, ThemeMode::Light] {
                for sn in [&snap, &empty] {
                    let th = ThemeSnapshot {
                        apps_mode: mode,
                        shell_mode: mode,
                        accent: "#zzzzzz".into(),
                        font_smoothing: theme::FontSmoothing::Off,
                    };
                    let mut surf = ShmSurface::new_offscreen(w, h);
                    let rs = RenderState {
                        snap: sn,
                        selected: 3,
                        hovered: HoverTarget::Rate(99),
                        busy: false,
                        message: "A very long error message that has to wrap over several lines of the narrow panel",
                        message_is_err: true,
                        theme: &th,
                        scale: 2.0,
                    };
                    let hits = render_flyout(&mut surf, &mut eng, &rs);
                    let _ = hits.hit_test(-5, i32::MAX, true, false);
                }
            }
        }
    }

    #[test]
    fn focus_ring_on_light_accent_uses_dark_ink() {
        let th = ThemeSnapshot {
            apps_mode: ThemeMode::Dark,
            shell_mode: ThemeMode::Dark,
            accent: "#ffd800".into(),
            font_smoothing: theme::FontSmoothing::Off,
        };
        assert_eq!(Palette::from_theme(&th).sel_text, (0, 0, 0));
    }
}
