//! Rounded Modern (Titanium Neon) widgets drawn on a `ShmSurface`.
//!
//! All sizes are physical pixels; radii given in logical px are scaled with `scale`.
//! These helpers are Modern-only: Classic callers keep their own sharp drawing code.
//!
//! Cards, panels, buttons, pill inputs and hover pills use continuous-curvature squircle
//! corners ([`math_ui::SQUIRCLE_N`]) with analytical SDF coverage; a radius of 0 is still the
//! exact sharp rectangle.

use nfua_common_rs::modern_ui::{fill_rounded_rect, mix_rgb, ModernTokens};
use nfua_common_rs::shm_surface::ShmSurface;

use crate::math_ui::{self, SQUIRCLE_N};
use crate::palette::Rgb;

/// Anti-aliased squircle fill (the Modern widget corner).
#[allow(clippy::too_many_arguments)]
fn fill_squircle(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, r: i32, col: Rgb) {
    math_ui::fill_squircle_rect(surf, x, y, w, h, r, SQUIRCLE_N, col);
}

/// Anti-aliased squircle border (the Modern widget hairline).
#[allow(clippy::too_many_arguments)]
fn stroke_squircle(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, r: i32, t: i32, col: Rgb) {
    math_ui::stroke_squircle_rect(surf, x, y, w, h, r, t, SQUIRCLE_N, col);
}

/// Physical 1-logical-px hairline width.
pub fn hairline(scale: f32) -> i32 {
    (scale.round() as i32).max(1)
}

/// Visual role of a [`draw_button`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    /// Accent-filled call to action ("End task", "OK").
    Primary,
    /// Neutral surface button with a hairline border.
    Secondary,
    /// Borderless; only a hover pill.
    Subtle,
    /// Destructive action (red fill on hover).
    Danger,
}

/// Interaction state of a widget.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WidgetState {
    pub hovered: bool,
    pub pressed: bool,
    pub focused: bool,
    pub disabled: bool,
}

impl WidgetState {
    pub const fn hovered(h: bool) -> Self {
        Self { hovered: h, pressed: false, focused: false, disabled: false }
    }
}

/// Colours a button resolves to: `(fill, border, text)`. `border == fill` means no border.
pub fn button_colors(tok: &ModernTokens, kind: ButtonKind, st: WidgetState) -> (Rgb, Rgb, Rgb) {
    if st.disabled {
        let fill = mix_rgb(tok.card, tok.card2, 0.5);
        let ink = mix_rgb(tok.muted, tok.card, 0.45);
        return (fill, mix_rgb(tok.border, tok.card, 0.45), ink);
    }
    let lift = |c: Rgb, t: f32| {
        if tok.is_light {
            mix_rgb(c, (0, 0, 0), t)
        } else {
            mix_rgb(c, (255, 255, 255), t)
        }
    };
    match kind {
        ButtonKind::Primary => {
            let fill = if st.pressed {
                mix_rgb(tok.accent, (0, 0, 0), 0.14)
            } else if st.hovered {
                lift(tok.accent, 0.12)
            } else {
                tok.accent
            };
            (fill, fill, tok.accent_ink)
        }
        ButtonKind::Secondary => {
            let fill = if st.pressed {
                lift(tok.hover, 0.06)
            } else if st.hovered {
                tok.hover
            } else {
                tok.card2
            };
            let border = if st.focused {
                tok.accent
            } else if st.hovered {
                tok.border_strong
            } else {
                tok.border
            };
            (fill, border, tok.text)
        }
        ButtonKind::Subtle => {
            let fill = if st.pressed {
                lift(tok.hover, 0.06)
            } else if st.hovered {
                tok.hover
            } else {
                tok.card
            };
            (fill, fill, tok.text)
        }
        ButtonKind::Danger => {
            let fill = if st.hovered || st.pressed { tok.danger } else { tok.card2 };
            let ink = if st.hovered || st.pressed {
                nfua_common_rs::theme::contrast_ink(tok.danger)
            } else {
                tok.danger
            };
            (fill, if st.hovered { tok.danger } else { tok.border }, ink)
        }
    }
}

/// Full-pill rounded button background (text is drawn by the caller in the returned ink).
#[allow(clippy::too_many_arguments)]
pub fn draw_button(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    tok: &ModernTokens,
    kind: ButtonKind,
    st: WidgetState,
    scale: f32,
) -> Rgb {
    let (fill, border, ink) = button_colors(tok, kind, st);
    let r = ModernTokens::radius_px(tok.r_pill, w, h, scale);
    fill_squircle(surf, x, y, w, h, r, fill);
    if border != fill {
        stroke_squircle(surf, x, y, w, h, r, hairline(scale), border);
    }
    ink
}

/// Rounded pill text input (search boxes, address fields). Returns the hint/text ink pair
/// `(text, placeholder)` to use on top of it.
#[allow(clippy::too_many_arguments)]
pub fn draw_pill_input(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    tok: &ModernTokens,
    st: WidgetState,
    scale: f32,
) -> (Rgb, Rgb) {
    draw_input(surf, x, y, w, h, tok, st, tok.r_pill, scale)
}

/// Rounded text input with an explicit logical corner radius (address bars that carry
/// icons / buttons at their ends use a smaller radius than a full pill).
#[allow(clippy::too_many_arguments)]
pub fn draw_input(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    tok: &ModernTokens,
    st: WidgetState,
    r_lpx: i32,
    scale: f32,
) -> (Rgb, Rgb) {
    let r = ModernTokens::radius_px(r_lpx, w, h, scale);
    let fill = if st.focused {
        tok.card
    } else if st.hovered {
        tok.hover
    } else if tok.is_light {
        tok.card
    } else {
        tok.sidebar
    };
    fill_squircle(surf, x, y, w, h, r, fill);
    let (border, bw) = if st.focused {
        (tok.accent, (hairline(scale) * 2).min(((2.0 * scale).round() as i32).max(2)))
    } else if st.hovered {
        (tok.border_strong, hairline(scale))
    } else {
        (tok.border, hairline(scale))
    };
    stroke_squircle(surf, x, y, w, h, r, bw, border);
    (tok.text, tok.muted)
}

/// Rounded hover / selection pill behind a row, menu item or nav entry.
#[allow(clippy::too_many_arguments)]
pub fn draw_hover_pill(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    col: Rgb,
    r_lpx: i32,
    scale: f32,
) {
    let r = ModernTokens::radius_px(r_lpx, w, h, scale);
    fill_squircle(surf, x, y, w, h, r, col);
}

/// Active tab: rounded pill in `tok.accent_soft` with a short accent underline bar.
#[allow(clippy::too_many_arguments)]
pub fn draw_tab_pill(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    tok: &ModernTokens,
    active: bool,
    hovered: bool,
    scale: f32,
) -> Rgb {
    let r = ModernTokens::radius_px(tok.r_pill, w, h, scale);
    if active {
        fill_squircle(surf, x, y, w, h, r, tok.accent_soft);
        let bar_h = ((3.0 * scale).round() as i32).max(2);
        let bar_w = (w / 3).max(((12.0 * scale).round()) as i32).min(w);
        let bx = x + (w - bar_w) / 2;
        fill_rounded_rect(surf, bx, y + h - bar_h, bar_w, bar_h, bar_h / 2, tok.accent);
        tok.text
    } else {
        if hovered {
            fill_squircle(surf, x, y, w, h, r, tok.hover);
        }
        if hovered { tok.text } else { tok.muted }
    }
}

/// Rounded scrollbar thumb inside a `track` rect (the track itself stays flat / invisible).
#[allow(clippy::too_many_arguments)]
pub fn draw_scroll_thumb(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    tok: &ModernTokens,
    hovered: bool,
    scale: f32,
) {
    // Thin when idle, full lane width on hover.
    let inset = if hovered { hairline(scale) } else { ((w as f32) * 0.25).round() as i32 };
    let tw = (w - inset * 2).max(2);
    let col = if hovered { tok.muted } else { tok.border_strong };
    fill_rounded_rect(surf, x + inset, y, tw, h, tw / 2, col);
}

/// Elevated Titanium Neon card (squircle, hairline border).
pub fn draw_card(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, scale: f32, tok: &ModernTokens) {
    let r = ModernTokens::radius_px(tok.r_card, w, h, scale);
    let bw = hairline(scale);
    fill_squircle(surf, x, y, w, h, r, tok.card);
    stroke_squircle(surf, x, y, w, h, r, bw, tok.border);
}

/// Card with explicit fill / border colours and logical radius.
#[allow(clippy::too_many_arguments)]
pub fn draw_panel(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    fill: Rgb,
    border: Rgb,
    r_lpx: i32,
    scale: f32,
) {
    let r = ModernTokens::radius_px(r_lpx, w, h, scale);
    fill_squircle(surf, x, y, w, h, r, fill);
    stroke_squircle(surf, x, y, w, h, r, hairline(scale), border);
}

/// Read one pixel (RGB) from the surface; `None` when out of bounds.
pub fn sample_px(surf: &ShmSurface, x: i32, y: i32) -> Option<Rgb> {
    if x < 0 || y < 0 || x >= surf.width() as i32 || y >= surf.height() as i32 {
        return None;
    }
    let i = ((y as usize) * (surf.width() as usize) + x as usize) * 4;
    let p = surf.pixels();
    Some((p[i + 2], p[i + 1], p[i]))
}

/// Colour just outside a box (left edge, vertical middle; right edge as fallback):
/// the background a rounded box sits on.
pub fn outer_color(surf: &ShmSurface, x: i32, y: i32, w: i32, h: i32) -> Option<Rgb> {
    let my = y + h / 2;
    sample_px(surf, x - 1, my).or_else(|| sample_px(surf, x + w, my))
}

/// Round off an already painted rectangular box: every pixel outside the rounded rect
/// of radius `r` in the four corner squares is blended back to `outer` (anti-aliased,
/// same distance field as `fill_rounded_rect`).
#[allow(clippy::too_many_arguments)]
pub fn cut_corners(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, radius: i32, outer: Rgb) {
    if w <= 0 || h <= 0 {
        return;
    }
    let r = radius.clamp(0, (w.min(h) / 2).max(0));
    if r == 0 {
        return;
    }
    let rf = r as f32;
    let corners = [
        (x, y, x as f32 + rf, y as f32 + rf),
        (x + w - r, y, (x + w) as f32 - rf, y as f32 + rf),
        (x, y + h - r, x as f32 + rf, (y + h) as f32 - rf),
        (x + w - r, y + h - r, (x + w) as f32 - rf, (y + h) as f32 - rf),
    ];
    for (qx, qy, cx, cy) in corners {
        for py in qy..qy + r {
            for px in qx..qx + r {
                let dx = (px as f32 + 0.5 - cx).abs();
                let dy = (py as f32 + 0.5 - cy).abs();
                let d = (dx * dx + dy * dy).sqrt() - rf;
                let outside = (d + 0.5).clamp(0.0, 1.0);
                if outside > 0.001 {
                    surf.blend_rect(px, py, 1, 1, outer, (outside * 255.0).round() as u8);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette;
    use nfua_common_rs::modern_ui::ModernPaletteId;

    fn px(s: &ShmSurface, x: i32, y: i32) -> Rgb {
        let i = ((y as usize) * (s.width() as usize) + x as usize) * 4;
        let p = s.pixels();
        (p[i + 2], p[i + 1], p[i])
    }

    fn dark() -> ModernTokens {
        palette::tokens_for(ModernPaletteId::TitaniumNeon, false, "#0078d7")
    }

    #[test]
    fn pill_input_has_round_corners_and_neon_fill() {
        let tok = dark();
        let mut s = ShmSurface::new_offscreen(200, 40);
        s.clear(tok.canvas);
        draw_pill_input(&mut s, 0, 0, 200, 40, &tok, WidgetState::default(), 1.0);
        assert_eq!(px(&s, 0, 0), tok.canvas, "corner stays canvas");
        assert_eq!(px(&s, 100, 20), tok.sidebar, "interior is the input fill");
        assert_eq!(px(&s, 100, 0), tok.border, "top edge is the hairline");
    }

    #[test]
    fn focused_input_uses_accent_border() {
        let tok = dark();
        let mut s = ShmSurface::new_offscreen(200, 40);
        s.clear(tok.canvas);
        let st = WidgetState { focused: true, ..Default::default() };
        draw_pill_input(&mut s, 0, 0, 200, 40, &tok, st, 1.0);
        assert_eq!(px(&s, 100, 0), tok.accent);
    }

    #[test]
    fn primary_button_is_accent_pill() {
        let tok = dark();
        let mut s = ShmSurface::new_offscreen(120, 32);
        s.clear(tok.canvas);
        let ink = draw_button(&mut s, 0, 0, 120, 32, &tok, ButtonKind::Primary, WidgetState::default(), 1.0);
        assert_eq!(ink, tok.accent_ink);
        assert_eq!(px(&s, 60, 16), tok.accent);
        assert_eq!(px(&s, 0, 0), tok.canvas);
    }

    #[test]
    fn button_states_differ() {
        let tok = dark();
        let idle = button_colors(&tok, ButtonKind::Secondary, WidgetState::default());
        let hov = button_colors(&tok, ButtonKind::Secondary, WidgetState::hovered(true));
        let dis = button_colors(&tok, ButtonKind::Secondary, WidgetState { disabled: true, ..Default::default() });
        assert_ne!(idle.0, hov.0);
        assert_ne!(idle.2, dis.2);
        let danger = button_colors(&tok, ButtonKind::Danger, WidgetState::hovered(true));
        assert_eq!(danger.0, tok.danger);
    }

    #[test]
    fn tab_pill_active_has_accent_underline() {
        let tok = dark();
        let mut s = ShmSurface::new_offscreen(100, 30);
        s.clear(tok.canvas);
        draw_tab_pill(&mut s, 0, 0, 100, 30, &tok, true, false, 1.0);
        assert_eq!(px(&s, 50, 28), tok.accent);
        assert_eq!(px(&s, 50, 10), tok.accent_soft);
        assert_eq!(px(&s, 0, 0), tok.canvas);
    }

    #[test]
    fn cut_corners_restores_outer() {
        let mut s = ShmSurface::new_offscreen(60, 40);
        s.clear((1, 2, 3));
        s.fill_rect(10, 10, 40, 20, (200, 100, 50));
        let outer = outer_color(&s, 10, 10, 40, 20).unwrap();
        assert_eq!(outer, (1, 2, 3));
        cut_corners(&mut s, 10, 10, 40, 20, 8, outer);
        assert_eq!(px(&s, 10, 10), (1, 2, 3));
        assert_eq!(px(&s, 49, 29), (1, 2, 3));
        assert_eq!(px(&s, 30, 10), (200, 100, 50), "straight edge untouched");
        assert_eq!(px(&s, 30, 20), (200, 100, 50));
    }

    #[test]
    fn scroll_thumb_is_rounded() {
        let tok = dark();
        let mut s = ShmSurface::new_offscreen(12, 80);
        s.clear(tok.canvas);
        draw_scroll_thumb(&mut s, 0, 0, 12, 80, &tok, true, 1.0);
        assert_eq!(px(&s, 6, 40), tok.muted);
        assert_eq!(px(&s, 1, 0), tok.canvas, "top-left corner is cut");
    }

    #[test]
    fn modern_card_and_pills_use_squircle_corners() {
        let tok = dark();
        let mut s = ShmSurface::new_offscreen(200, 120);
        s.clear(tok.canvas);
        draw_card(&mut s, 0, 0, 200, 120, 1.0, &tok);
        assert_eq!(px(&s, 0, 0), tok.canvas, "card corner cut");
        assert_eq!(px(&s, 100, 60), tok.card, "card body");
        assert_eq!(px(&s, 100, 0), tok.border, "card hairline");
        // 45 degrees into the corner: a circle of r = 12 cuts (3, 3), the squircle keeps it.
        let r = ModernTokens::radius_px(tok.r_card, 200, 120, 1.0);
        assert_eq!(r, 12);
        assert_ne!(px(&s, 3, 3), tok.canvas, "squircle corner is fuller than a circle");
        assert_eq!(px(&s, 100, hairline(1.0)), tok.card, "no top specular line");
        // At 200% scale, no thick top grey specular bar inside dark card
        let mut s2 = ShmSurface::new_offscreen(240, 140);
        s2.clear(tok.canvas);
        draw_card(&mut s2, 10, 10, 220, 120, 2.0, &tok);
        assert_eq!(px(&s2, 120, 10), tok.border);
        assert_eq!(px(&s2, 120, 10 + hairline(2.0)), tok.card);
        // Mirror symmetric.
        for y in 0..120 {
            for x in 0..200 {
                assert_eq!(px(&s, x, y), px(&s, 199 - x, y));
            }
        }
        let mut h = ShmSurface::new_offscreen(120, 32);
        h.clear(tok.canvas);
        draw_hover_pill(&mut h, 0, 0, 120, 32, tok.hover, 8, 1.0);
        assert_eq!(px(&h, 0, 0), tok.canvas);
        assert_eq!(px(&h, 60, 16), tok.hover);
        // Radius 0 keeps the sharp 90 degree box.
        draw_hover_pill(&mut h, 0, 0, 120, 32, tok.accent, 0, 1.0);
        assert_eq!(px(&h, 0, 0), tok.accent);
    }
}
