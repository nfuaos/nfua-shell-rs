//! Renderer for the `Super+P` Display Projection Switcher flyout (100%–200% HiDPI, Dark + Light).
//!
//! - Right-edge 360 logical px full-height pane with 1px left popup border
//! - Header: sharp 90° 3×3 NFUA emblem (`ShmSurface::draw_nfua_logo_3x3`, never rounded) +
//!   "Project", then one sharp chip per connected display (`HDMI-1: 3840×2160 @ 160 Hz`)
//! - 2×2 grid of bold tiles `[1] PC screen only`, `[2] Duplicate`, `[3] Extend`,
//!   `[4] Second screen only`: digit key badge, crisp two-monitor glyph, centred title,
//!   current = accent fill, hover / pressed fills, 2px keyboard focus ring
//! - Sharp refresh rate pills (`60 Hz`, `120 Hz`, `160 Hz`, ...)
//! - Single-display "Only one display found." + "Detect" button state
//! - Error/status message area, key hint and pinned bottom "Display settings" link

use nfua_common_rs::i18n;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot};

use crate::topology::{choice_title, monitor_badges, TopologySnapshot, CHOICES};

pub const PANEL_W: i32 = 360;
pub const TILE_H: i32 = 112;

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
    /// Idle tile / badge chip surfaces and the held-button tile.
    pub tile: (u8, u8, u8),
    pub tile_pressed: (u8, u8, u8),
    pub chip: (u8, u8, u8),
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
                tile: (232, 232, 232),         // #e8e8e8
                tile_pressed: (190, 190, 190), // #bebebe
                chip: (228, 228, 228),         // #e4e4e4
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
                tile: (42, 42, 42),            // #2a2a2a
                tile_pressed: (64, 64, 64),    // #404040
                chip: (40, 40, 40),            // #282828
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
    /// Target under a held left button; drawn pressed only while the pointer stays on it.
    pub pressed: HoverTarget,
    pub busy: bool,
    pub message: &'a str,
    pub message_is_err: bool,
    pub theme: &'a ThemeSnapshot,
    pub scale: f32,
}

/// Logical layout of the 2×2 tile grid inside a panel `panel_w_log` wide.
/// Returns `(x, y, w, h)` per tile in logical px, reading order `[1][2]` / `[3][4]`.
pub fn grid_tiles_logical(panel_w_log: f32, top: f32) -> [(f32, f32, f32, f32); 4] {
    let tile_w = ((panel_w_log - PAD * 2.0 - TILE_GAP) / 2.0).floor().max(1.0);
    let mut out = [(0.0, 0.0, 0.0, 0.0); 4];
    for (i, r) in out.iter_mut().enumerate() {
        let col = (i % 2) as f32;
        let row = (i / 2) as f32;
        *r = (
            PAD + col * (tile_w + TILE_GAP),
            top + row * (TILE_H as f32 + TILE_GAP),
            tile_w,
            TILE_H as f32,
        );
    }
    out
}

const PAD: f32 = 20.0;
const TILE_GAP: f32 = 8.0;
const LOGO: f32 = 20.0;
const CHIP_H: f32 = 22.0;
const MAX_CHIPS: usize = 4;
pub const KEY_HINT: &str = "1\u{2013}4: Pick \u{b7} Arrows: Move \u{b7} Enter: Apply \u{b7} Esc: Close";

/// Rate pills `(hz, width)` that fit in `avail` physical px with `gap` between them. Drops the
/// slowest pill that is not the current, the fastest or 60 Hz (then 60 Hz, then the fastest)
/// until the row fits; never drops below two pills. Order is kept.
pub fn fit_rate_pills(pills: &[(i32, i32)], cur: Option<i32>, avail: i32, gap: i32) -> Vec<(i32, i32)> {
    let row = |v: &[(i32, i32)]| v.iter().map(|p| p.1).sum::<i32>() + gap * (v.len() as i32 - 1).max(0);
    let top = pills.iter().map(|p| p.0).max();
    let mut shown = pills.to_vec();
    while shown.len() > 2 && row(&shown) > avail {
        let spare = |keep_60: bool, keep_top: bool| {
            shown.iter().position(|&(r, _)| {
                Some(r) != cur && !(keep_60 && r == 60) && !(keep_top && Some(r) == top)
            })
        };
        let Some(i) = spare(true, true).or_else(|| spare(false, true)).or_else(|| spare(false, false)) else {
            break;
        };
        shown.remove(i);
    }
    shown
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
    let pw_log = pw as f32 / scale.max(0.01);

    let one_display = st.snap.outs.len() < 2;
    let tiles_enabled = !one_display && !st.busy;

    // Panel background + 1 logical px left border
    surf.clear(pal.nav);
    surf.fill_rect(0, 0, s(1.0).max(1), ph, pal.popup_border);

    // Header: sharp 90° 3×3 NFUA emblem + "Project"
    let logo_px = s(LOGO).max(3);
    surf.draw_nfua_logo_3x3(s(PAD), s(22.0), logo_px);
    surf.draw_text(
        text,
        s(PAD + LOGO + 10.0),
        s(22.0 + 17.0),
        pw - s(PAD),
        i18n::tr("Project"),
        20.0,
        scale,
        FontRole::UiRegular,
        pal.text,
    );

    // Live monitor badges: one sharp chip per connected output
    let mut y_log = 56.0f32;
    let badges = monitor_badges(&st.snap.outs);
    let (a_c, d_c, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    if badges.is_empty() {
        surf.draw_text(
            text,
            s(PAD),
            s(y_log) + (s(CHIP_H) + a_c - d_c) / 2,
            pw - s(PAD),
            i18n::tr("No display information yet"),
            12.0,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        y_log += CHIP_H + 4.0;
    }
    for b in badges.iter().take(MAX_CHIPS) {
        let lbl = b.localized_label();
        let tw = text.layout_line(&lbl, 12.0, scale, FontRole::UiRegular).width_phys;
        let cx = s(PAD);
        let cy = s(y_log);
        let cw = (tw + s(16.0)).min(pw - s(PAD) * 2).max(1);
        let ch = s(CHIP_H);
        surf.fill_rect(cx, cy, cw, ch, pal.chip);
        if b.primary {
            surf.fill_rect(cx, cy, s(3.0).max(2), ch, pal.accent);
        }
        surf.draw_text(
            text,
            cx + s(9.0),
            cy + (ch + a_c - d_c) / 2,
            cx + cw - s(4.0),
            &lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            if b.mode.is_some() { pal.text } else { pal.dim },
        );
        y_log += CHIP_H + 4.0;
    }
    if badges.len() > MAX_CHIPS {
        let more_lbl = if i18n::current_locale() == "en" {
            format!("+{} more", badges.len() - MAX_CHIPS)
        } else {
            format!("+{} {}", badges.len() - MAX_CHIPS, i18n::tr("More"))
        };
        surf.draw_text(
            text,
            s(PAD),
            s(y_log) + a_c,
            pw - s(PAD),
            &more_lbl,
            12.0,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        y_log += 18.0;
    }
    y_log += 8.0;

    // 2×2 tile grid: [1 PC screen only][2 Duplicate] / [3 Extend][4 Second screen only]
    let mut tile_rects = [HitRect::default(); 4];
    let grid = grid_tiles_logical(pw_log, y_log);
    let (a_t, _, _) = text.line_metrics(13.0, scale, FontRole::UiRegular);
    for (idx, &choice_id) in CHOICES.iter().enumerate() {
        let (lx, ly, lw, lh) = grid[idx];
        let (tx, ty) = (s(lx), s(ly));
        let (tw, th) = ((s(lx + lw) - tx).max(1), (s(ly + lh) - ty).max(1));
        let is_current = !one_display && st.snap.choice.as_deref() == Some(choice_id);
        let is_selected = idx == st.selected;
        let is_hovered = st.hovered == HoverTarget::Tile(idx) && tiles_enabled;
        let is_pressed = is_hovered && st.pressed == HoverTarget::Tile(idx);

        let bg = if is_current {
            pal.accent
        } else if is_pressed {
            pal.tile_pressed
        } else if is_hovered {
            pal.hover
        } else {
            pal.tile
        };
        surf.fill_rect(tx, ty, tw, th, bg);
        let ink = if is_current {
            pal.sel_text
        } else if tiles_enabled {
            pal.text
        } else {
            pal.disabled
        };

        // Key badge: sharp outlined square with the digit that picks this tile
        let kb = s(18.0).max(8);
        let kx = tx + s(8.0);
        let ky = ty + s(8.0);
        surf.stroke_rect(kx, ky, kb, kb, s(1.0).max(1), ink);
        let digit = ["1", "2", "3", "4"][idx];
        let dl = text.layout_line(digit, 11.0, scale, FontRole::UiBold);
        let cap = (dl.ascent_phys as f32 * 0.80).round() as i32;
        surf.draw_text(
            text,
            kx + (kb - dl.width_phys) / 2,
            ky + (kb + cap) / 2,
            kx + kb,
            digit,
            11.0,
            scale,
            FontRole::UiBold,
            ink,
        );

        // Two-monitor glyph centred in the upper part of the tile
        let gw = 84.0f32.min(lw - 16.0).max(8.0);
        paint_glyph(
            surf,
            text,
            lx + (lw - gw) / 2.0,
            ly + 14.0,
            gw,
            64.0,
            choice_id,
            ink,
            scale,
        );

        // Centred title along the bottom (auto-fits width so translated labels never clip)
        let title = choice_title(choice_id);
        let max_title_w = (tw - s(10.0)).max(8);
        let mut title_px = 13.0f32;
        if text
            .layout_line(title, title_px, scale, FontRole::UiRegular)
            .width_phys
            > max_title_w
        {
            for candidate in [12.0f32, 11.0, 10.0] {
                title_px = candidate;
                if text
                    .layout_line(title, candidate, scale, FontRole::UiRegular)
                    .width_phys
                    <= max_title_w
                {
                    break;
                }
            }
        }
        let title_shown = text.elide_right(title, max_title_w, title_px, scale, FontRole::UiRegular);
        let ttw_shown = text
            .layout_line(&title_shown, title_px, scale, FontRole::UiRegular)
            .width_phys;
        let (a_fit, _, _) = text.line_metrics(title_px, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            tx + ((tw - ttw_shown) / 2).max(s(5.0)),
            ty + th - s(14.0) - (a_fit / 6).max(a_t / 6).min(a_fit),
            tx + tw - s(4.0),
            &title_shown,
            title_px,
            scale,
            FontRole::UiRegular,
            ink,
        );

        // 2 logical px keyboard focus ring (inset 1 logical px) when selected & enabled
        if is_selected && tiles_enabled {
            let focus_col = if is_current { pal.sel_text } else { pal.text };
            let inset = s(1.0).max(1);
            let thick = s(2.0).max(2);
            surf.stroke_rect(tx + inset, ty + inset, tw - inset * 2, th - inset * 2, thick, focus_col);
        }

        tile_rects[idx] = HitRect { x: tx, y: ty, w: tw, h: th };
    }
    y_log = grid[3].1 + grid[3].3;

    // Refresh rate quick-pills section (when >= 2 clean rates available)
    let mut rate_hits: Vec<(i32, HitRect)> = Vec::new();
    if st.snap.rates.len() >= 2 {
        y_log += 14.0;
        let (a_rh, _, _) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            s(PAD),
            s(y_log) + a_rh,
            pw - s(PAD),
            i18n::tr("Refresh rate"),
            12.0,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
        y_log += 20.5;

        let pill_y = s(y_log);
        let pill_h = s(24.0);
        let pill_pad_x = s(10.0);
        let pill_gap = s(6.0);
        let border_w = s(1.0).max(1);
        let (a_r, d_r, _) = text.line_metrics(13.0, scale, FontRole::UiRegular);

        // Measure every label first and drop the slowest extra rates until the row fits, so the
        // current and the fastest rate always show and "1024 Hz" never clips.
        let pill_min_w = s(54.0);
        let mut w_of = |hz: i32| {
            (text.layout_line(&format!("{hz} Hz"), 13.0, scale, FontRole::UiRegular).width_phys + pill_pad_x * 2)
                .max(pill_min_w)
        };
        let widths: Vec<(i32, i32)> = st.snap.rates.iter().map(|&hz| (hz, w_of(hz))).collect();
        let shown = fit_rate_pills(&widths, st.snap.current_rate, pw - s(16.0) - s(PAD), pill_gap);

        let mut px = s(PAD);
        for (idx, &(hz, pill_w)) in shown.iter().enumerate() {
            let lbl = format!("{hz} Hz");
            let tw = text.layout_line(&lbl, 13.0, scale, FontRole::UiRegular).width_phys;
            if px + pill_w > pw - s(16.0) {
                break;
            }
            let is_cur = st.snap.current_rate == Some(hz);
            let is_hov = st.hovered == HoverTarget::Rate(idx) && !st.busy;
            let is_prs = is_hov && st.pressed == HoverTarget::Rate(idx);
            let bg = if is_cur {
                pal.sel
            } else if is_prs {
                pal.tile_pressed
            } else {
                pal.control
            };
            let fg = if is_cur {
                pal.sel_text
            } else if st.busy {
                pal.disabled
            } else {
                pal.text
            };
            surf.fill_rect(px, pill_y, pill_w, pill_h, bg);
            if is_hov {
                surf.stroke_rect(px, pill_y, pill_w, pill_h, border_w, pal.button_hover);
            }
            surf.draw_text(
                text,
                px + (pill_w - tw) / 2,
                pill_y + (pill_h + a_r - d_r) / 2,
                px + pill_w - s(2.0),
                &lbl,
                13.0,
                scale,
                FontRole::UiRegular,
                fg,
            );
            rate_hits.push((hz, HitRect { x: px, y: pill_y, w: pill_w, h: pill_h }));
            px += pill_w + pill_gap;
        }
        y_log += 28.0;
    }

    // Single-display message + Detect button
    let mut detect_rect = None;
    if one_display {
        y_log += 16.0;
        let (a_one, _, _) = text.line_metrics(14.0, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            s(PAD),
            s(y_log) + a_one,
            pw - s(PAD),
            i18n::tr("Only one display found."),
            14.0,
            scale,
            FontRole::UiRegular,
            pal.text,
        );
        y_log += 24.5;

        let bx = s(PAD);
        let by = s(y_log);
        let bh = s(28.0);
        let lbl = i18n::tr("Detect");
        let tw = text.layout_line(lbl, 14.0, scale, FontRole::UiRegular).width_phys;
        let bw = (tw + s(36.0)).max(s(80.0));
        let is_hov = st.hovered == HoverTarget::Detect && !st.busy;
        let is_prs = is_hov && st.pressed == HoverTarget::Detect;
        surf.fill_rect(bx, by, bw, bh, if is_prs { pal.tile_pressed } else { pal.control });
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
        detect_rect = Some(HitRect { x: bx, y: by, w: bw, h: bh });
        y_log += 32.0;
    }

    // Bottom pinned footer: key hint + "Display settings" link
    let lk_h = s(28.0);
    let lk_y = ph - s(16.0) - lk_h;
    let hint_y = lk_y - s(6.0);

    // Optional error / status message (word-wrapped)
    if !st.message.is_empty() {
        y_log += 12.0;
        let (a_m, _, lh_m) = text.line_metrics(14.0, scale, FontRole::UiRegular);
        let m_col = if st.message_is_err { pal.err } else { pal.text };
        let lines = wrap_lines(text, st.message, pw - s(PAD * 2.0), 14.0, scale, FontRole::UiRegular);
        let mut my = s(y_log);
        for ln in lines.iter().take(6) {
            if my + lh_m >= hint_y - s(20.0) {
                break;
            }
            surf.draw_text(
                text,
                s(PAD),
                my + a_m,
                pw - s(PAD),
                ln,
                14.0,
                scale,
                FontRole::UiRegular,
                m_col,
            );
            my += lh_m + s(2.0);
        }
    }

    if tiles_enabled {
        let hint_lbl = i18n::tr(KEY_HINT);
        let max_hint_w = (pw - s(PAD * 2.0)).max(8);
        let mut hint_px = 11.0f32;
        if text
            .layout_line(hint_lbl, hint_px, scale, FontRole::UiRegular)
            .width_phys
            > max_hint_w
        {
            for candidate in [10.0f32, 9.5] {
                hint_px = candidate;
                if text
                    .layout_line(hint_lbl, candidate, scale, FontRole::UiRegular)
                    .width_phys
                    <= max_hint_w
                {
                    break;
                }
            }
        }
        let hint_shown =
            text.elide_right(hint_lbl, max_hint_w, hint_px, scale, FontRole::UiRegular);
        surf.draw_text(
            text,
            s(PAD),
            hint_y,
            pw - s(PAD),
            &hint_shown,
            hint_px,
            scale,
            FontRole::UiRegular,
            pal.dim,
        );
    }

    let link_lbl = i18n::tr("Display settings");
    let (a_lk, d_lk, _) = text.line_metrics(14.0, scale, FontRole::UiRegular);
    let lk_w = text
        .layout_line(link_lbl, 14.0, scale, FontRole::UiRegular)
        .width_phys;
    let lk_col = if st.hovered == HoverTarget::DisplaySettings {
        pal.link_hover
    } else {
        pal.link
    };
    surf.draw_text(
        text,
        s(PAD),
        lk_y + (lk_h + a_lk - d_lk) / 2,
        pw - s(PAD),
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
                        pressed: HoverTarget::Tile(3),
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

    fn dark() -> ThemeSnapshot {
        ThemeSnapshot {
            apps_mode: ThemeMode::Dark,
            shell_mode: ThemeMode::Dark,
            accent: "#0078d7".into(),
            font_smoothing: theme::FontSmoothing::Off,
        }
    }

    fn px_at(surf: &ShmSurface, x: i32, y: i32) -> (u8, u8, u8) {
        let i = ((y as usize) * surf.width() as usize + x as usize) * 4;
        let b = surf.pixels();
        (b[i + 2], b[i + 1], b[i])
    }

    #[test]
    fn grid_is_two_by_two_inside_the_panel_without_overlap() {
        let g = grid_tiles_logical(360.0, 120.0);
        assert_eq!(g[0].0, g[2].0);
        assert_eq!(g[1].0, g[3].0);
        assert_eq!(g[0].1, g[1].1);
        assert_eq!(g[2].1, g[3].1);
        assert!(g[0].0 + g[0].2 < g[1].0, "{g:?}");
        assert!(g[0].1 + g[0].3 < g[2].1, "{g:?}");
        assert!(g[1].0 + g[1].2 <= 360.0 - PAD);
        // A panel narrower than the padding never yields zero / negative tiles.
        assert!(grid_tiles_logical(10.0, 0.0).iter().all(|t| t.2 >= 1.0));
    }

    #[test]
    fn header_logo_is_sharp_and_tiles_hit_test_in_reading_order() {
        let mut eng = TextEngine::new(None).expect("text engine");
        let th = dark();
        let snap = snap_two();
        for scale in [1.0f32, 1.5, 2.0] {
            let w = (360.0 * scale) as u32;
            let mut surf = ShmSurface::new_offscreen(w, (1000.0 * scale) as u32);
            let rs = RenderState {
                snap: &snap,
                selected: 0,
                hovered: HoverTarget::None,
                pressed: HoverTarget::None,
                busy: false,
                message: "",
                message_is_err: false,
                theme: &th,
                scale,
            };
            let hits = render_flyout(&mut surf, &mut eng, &rs);
            // The emblem's bounding box has filled blue pixels in all 4 corners: strict 90°
            // corners, no rounding (rx = 0).
            let blue = nfua_common_rs::shm_surface::NFUA_LOGO_BLUE;
            let box_end = ((PAD + LOGO + 2.0) * scale) as i32;
            let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, -1, -1);
            for y in 0..box_end + (22.0 * scale) as i32 {
                for x in 0..box_end {
                    if px_at(&surf, x, y) == blue {
                        x0 = x0.min(x);
                        y0 = y0.min(y);
                        x1 = x1.max(x);
                        y1 = y1.max(y);
                    }
                }
            }
            assert!(x1 > x0 && y1 > y0, "no logo at scale {scale}");
            for (cx, cy) in [(x0, y0), (x1, y0), (x0, y1), (x1, y1)] {
                assert_eq!(px_at(&surf, cx, cy), blue, "rounded logo corner at scale {scale}");
            }
            assert!(x1 - x0 < (LOGO * scale).round() as i32);
            for (i, r) in hits.tiles.iter().enumerate() {
                assert!(r.w > 0 && r.h > 0);
                assert_eq!(
                    hits.hit_test(r.x + r.w / 2, r.y + r.h / 2, true, false),
                    HoverTarget::Tile(i)
                );
            }
            assert!(hits.tiles[0].y == hits.tiles[1].y && hits.tiles[0].x < hits.tiles[1].x);
            assert!(hits.tiles[2].y > hits.tiles[0].y);
        }
    }

    #[test]
    fn fit_rate_pills_drops_the_slowest_extras_first() {
        let p = |v: &[i32]| v.iter().map(|&r| (r, 60)).collect::<Vec<_>>();
        let hz = |v: Vec<(i32, i32)>| v.into_iter().map(|p| p.0).collect::<Vec<_>>();
        let all = p(&[60, 240, 480, 1024, 2000, 4000]);
        // 6 × 60 + 5 × 6 = 390 fits in 390, not in 389.
        assert_eq!(fit_rate_pills(&all, Some(60), 390, 6).len(), 6);
        assert_eq!(hz(fit_rate_pills(&all, Some(60), 389, 6)), vec![60, 480, 1024, 2000, 4000]);
        assert_eq!(hz(fit_rate_pills(&all, Some(480), 260, 6)), vec![60, 480, 2000, 4000]);
        // 60 Hz goes only when nothing else is left to drop; current, fastest and two pills stay.
        assert_eq!(hz(fit_rate_pills(&all, Some(240), 120, 6)), vec![240, 4000]);
        assert_eq!(hz(fit_rate_pills(&all, None, 0, 6)), vec![60, 4000]);
        assert_eq!(hz(fit_rate_pills(&p(&[60, 120, 144]), Some(60), 0, 6)), vec![60, 144]);
        assert!(fit_rate_pills(&[], None, 0, 6).is_empty());
    }

    #[test]
    fn four_digit_rate_pills_fit_unclipped_at_every_scale() {
        let mut eng = TextEngine::new(None).expect("text engine");
        let th = dark();
        let mut snap = snap_two();
        for (rates, cur) in [
            (vec![60, 240, 480, 1024, 2000, 4000], 1024),
            (vec![60, 240, 360, 480, 540, 1000], 60),
            (vec![120, 1000, 2000, 4000, 8000, 10000], 10000),
        ] {
            snap.rates = rates.clone();
            snap.current_rate = Some(cur);
            for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
                let s = |v: f32| (v * scale).round() as i32;
                let w = (360.0 * scale).round() as u32;
                let mut surf = ShmSurface::new_offscreen(w, (1000.0 * scale).round() as u32);
                let rs = RenderState {
                    snap: &snap,
                    selected: 0,
                    hovered: HoverTarget::None,
                    pressed: HoverTarget::None,
                    busy: false,
                    message: "",
                    message_is_err: false,
                    theme: &th,
                    scale,
                };
                let hits = render_flyout(&mut surf, &mut eng, &rs);
                let shown: Vec<i32> = hits.rates.iter().map(|r| r.0).collect();
                assert!(shown.len() >= 2, "{shown:?} at {scale}");
                assert!(shown.contains(&cur), "current rate dropped: {shown:?} at {scale}");
                assert!(shown.contains(rates.last().unwrap()), "top rate dropped: {shown:?} at {scale}");
                assert!(shown.windows(2).all(|p| p[0] < p[1]), "{shown:?}");
                let mut prev_end = s(PAD);
                for (i, &(hz, r)) in hits.rates.iter().enumerate() {
                    let lbl = eng.layout_line(&format!("{hz} Hz"), 13.0, scale, FontRole::UiRegular).width_phys;
                    assert!(r.w >= lbl + s(10.0) * 2, "{hz} Hz clips at {scale}: {} < {lbl}", r.w);
                    assert!(r.x >= prev_end, "pills overlap at {scale}");
                    assert!(r.x + r.w <= w as i32 - s(16.0), "{hz} Hz pill leaves the panel at {scale}");
                    prev_end = r.x + r.w;
                    assert_eq!(hits.hit_test(r.x + r.w / 2, r.y + r.h / 2, true, false), HoverTarget::Rate(i));
                }
            }
        }
    }

    #[test]
    fn pressed_tile_shows_only_while_the_pointer_stays_on_it() {
        let mut eng = TextEngine::new(None).expect("text engine");
        let th = dark();
        let snap = snap_two();
        let paint = |eng: &mut TextEngine, hovered, pressed| {
            let mut surf = ShmSurface::new_offscreen(360, 900);
            let rs = RenderState {
                snap: &snap,
                selected: 0,
                hovered,
                pressed,
                busy: false,
                message: "",
                message_is_err: false,
                theme: &th,
                scale: 1.0,
            };
            let hits = render_flyout(&mut surf, eng, &rs);
            let r = hits.tiles[2];
            px_at(&surf, r.x + r.w - 3, r.y + r.h / 2)
        };
        let pal = Palette::from_theme(&th);
        let idle = paint(&mut eng, HoverTarget::None, HoverTarget::None);
        let held = paint(&mut eng, HoverTarget::Tile(2), HoverTarget::Tile(2));
        let dragged_off = paint(&mut eng, HoverTarget::Tile(1), HoverTarget::Tile(2));
        assert_eq!(idle, pal.tile);
        assert_eq!(held, pal.tile_pressed);
        assert_eq!(dragged_off, pal.tile);
    }
}
