//! NFUA OS Modern Design Code (`C6 — Titanium Neon`, Code C Plush Shapes)
//! palettes, contrast rings, and crisp HiDPI vector icons for Sticky Notes.

use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
pub struct NotePalette {
    pub tok: ModernTokens,
    pub strip: Rgb,
    pub header: Rgb,
    pub body: Rgb,
    pub bar_bg: Rgb,
    pub sep: Rgb,
    pub edge: Rgb,
    pub text: Rgb,
    pub dim: Rgb,
    pub icon: Rgb,
    pub icon_hover: Rgb,
    pub icon_press: Rgb,
    pub tool_on: Rgb,
    pub tool_on_ink: Rgb,
    pub tool_hover: Rgb,
    pub sel_bg: Rgb,
    pub sel_ink: Rgb,
    pub scroll_thumb: Rgb,
}

#[derive(Debug, Clone, Copy)]
pub struct ListPalette {
    pub tok: ModernTokens,
    pub window: Rgb,
    pub card: Rgb,
    pub card_hover: Rgb,
    pub card_sel: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub field: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub field_border_focus: Rgb,
    pub hover: Rgb,
    pub accent: Rgb,
    pub accent_text_bg: Rgb,
    pub accent_hover: Rgb,
    pub accent_text: Rgb,
    pub warn: Rgb,
    pub scroll_handle: Rgb,
    pub border: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_border: Rgb,
}

/// Build `ModernTokens` (`C6 — Titanium Neon` dark / crisp light) from an RGB accent.
pub fn tokens_for(light: bool, accent: Rgb) -> ModernTokens {
    let hex = format!("#{:02x}{:02x}{:02x}", accent.0, accent.1, accent.2);
    ModernTokens::from_mode_accent(light, &hex)
}

/// Vivid 4 lpx note accent strip + harmonized note canvas body for all 6 note colours.
///
/// Dark mode harmonizes luminous note colours against the `C6 — Titanium Neon`
/// card base (`#12151c`); Light mode pairs crisp vivid accents with airy tinted paper.
pub fn note_strip_body(colour: &str, light: bool) -> (Rgb, Rgb) {
    if light {
        match colour {
            "green" => ((0x10, 0xb9, 0x81), (0xec, 0xfd, 0xf5)),
            "pink" => ((0xec, 0x48, 0x99), (0xfd, 0xf2, 0xf8)),
            "purple" => ((0x8b, 0x5c, 0xf6), (0xf5, 0xf3, 0xff)),
            "blue" => ((0x0e, 0xa5, 0xe9), (0xf0, 0xf9, 0xff)),
            "grey" => ((0x64, 0x74, 0x8b), (0xf8, 0xfa, 0xfc)),
            _ => ((0xf5, 0x9e, 0x0b), (0xff, 0xfb, 0xeb)), // yellow / amber
        }
    } else {
        let base_card: Rgb = (0x12, 0x15, 0x1c); // C6 Titanium Neon card
        let strip = match colour {
            "green" => (0x34, 0xd3, 0x99),  // neon emerald
            "pink" => (0xf4, 0x72, 0xb6),   // neon rose
            "purple" => (0xa7, 0x8b, 0xfa), // neon violet
            "blue" => (0x38, 0xbd, 0xf8),   // neon sky
            "grey" => (0x94, 0xa3, 0xb8),   // titanium graphite
            _ => (0xf5, 0xc5, 0x38),        // luminous amber / yellow
        };
        let body = if colour == "grey" {
            base_card
        } else {
            mix_rgb(base_card, strip, 0.06)
        };
        (strip, body)
    }
}

pub fn note_palette(colour: &str, light: bool, accent: Rgb) -> NotePalette {
    let tok = tokens_for(light, accent);
    let (strip, body) = note_strip_body(colour, light);
    if light {
        let header = mix_rgb(body, strip, 0.10);
        let bar_bg = mix_rgb(body, strip, 0.06);
        NotePalette {
            tok,
            strip,
            header,
            body,
            bar_bg,
            sep: mix_rgb(tok.border, strip, 0.22),
            edge: mix_rgb(tok.border_strong, strip, 0.34),
            text: tok.text,
            dim: tok.muted,
            icon: mix_rgb(tok.text, tok.muted, 0.16),
            icon_hover: mix_rgb(header, strip, 0.18),
            icon_press: mix_rgb(header, strip, 0.30),
            tool_on: mix_rgb(bar_bg, strip, 0.24),
            tool_on_ink: tok.text,
            tool_hover: mix_rgb(bar_bg, strip, 0.13),
            sel_bg: tok.accent,
            sel_ink: tok.accent_ink,
            scroll_thumb: mix_rgb(tok.border_strong, strip, 0.38),
        }
    } else {
        let header = mix_rgb(tok.sidebar, strip, 0.07);
        let bar_bg = mix_rgb(tok.sidebar, strip, 0.05);
        NotePalette {
            tok,
            strip,
            header,
            body,
            bar_bg,
            sep: mix_rgb(tok.border, strip, 0.14),
            edge: mix_rgb(tok.border_strong, strip, 0.24),
            text: tok.text,
            dim: tok.muted,
            icon: mix_rgb(tok.text, tok.muted, 0.22),
            icon_hover: mix_rgb(tok.hover, strip, 0.12),
            icon_press: mix_rgb(tok.border_strong, strip, 0.18),
            tool_on: mix_rgb(bar_bg, strip, 0.26),
            tool_on_ink: tok.text,
            tool_hover: mix_rgb(bar_bg, tok.hover, 0.85),
            sel_bg: tok.accent,
            sel_ink: tok.accent_ink,
            scroll_thumb: mix_rgb(tok.border_strong, strip, 0.35),
        }
    }
}

pub fn list_palette(light: bool, accent: Rgb) -> ListPalette {
    list_palette_with_tokens(tokens_for(light, accent))
}

pub fn list_palette_with_tokens(tok: ModernTokens) -> ListPalette {
    let light = tok.is_light;
    let accent_hover = if light {
        mix_rgb(tok.accent, (0, 0, 0), 0.12)
    } else {
        mix_rgb(tok.accent, (255, 255, 255), 0.15)
    };
    ListPalette {
        tok,
        window: tok.canvas,
        card: tok.card,
        card_hover: tok.card2,
        card_sel: if light {
            tok.accent_soft
        } else {
            mix_rgb(tok.card2, tok.accent, 0.20)
        },
        text: tok.text,
        text_dim: tok.muted,
        field: if light { tok.card } else { tok.sidebar },
        field_text: tok.text,
        field_border: tok.border,
        field_border_focus: tok.accent,
        hover: tok.hover,
        accent: tok.accent,
        accent_text_bg: tok.accent,
        accent_hover,
        accent_text: tok.accent_ink,
        warn: tok.danger,
        scroll_handle: tok.border_strong,
        border: tok.border,
        button: tok.card2,
        button_hover: tok.hover,
        button_border: tok.border_strong,
    }
}

pub fn current_accent_rgb() -> Rgb {
    let snap = theme::current_theme();
    let bg = if snap.apps_mode == theme::ThemeMode::Light {
        (0xf5, 0xf6, 0xf8)
    } else {
        (0x12, 0x15, 0x1c)
    };
    let raw = theme::hex_to_rgb(&snap.accent).unwrap_or((56, 152, 255));
    theme::ensure_visible_on_bg(raw, bg, 3.5)
}

/// High-contrast swatch ring colour (`darker` in light mode, `lighter` in dark mode).
pub fn swatch_edge(colour: &str, light: bool) -> Rgb {
    let (strip, _) = note_strip_body(colour, light);
    if light {
        qt_darker(strip, 260)
    } else {
        qt_lighter(strip, 150)
    }
}

fn qt_darker(rgb: Rgb, factor: i32) -> Rgb {
    if factor <= 0 {
        return rgb;
    }
    let scale = 100.0 / (factor as f64);
    (
        ((rgb.0 as f64) * scale).round().clamp(0.0, 255.0) as u8,
        ((rgb.1 as f64) * scale).round().clamp(0.0, 255.0) as u8,
        ((rgb.2 as f64) * scale).round().clamp(0.0, 255.0) as u8,
    )
}

fn qt_lighter(rgb: Rgb, factor: i32) -> Rgb {
    let (r, g, b) = (
        rgb.0 as f64 / 255.0,
        rgb.1 as f64 / 255.0,
        rgb.2 as f64 / 255.0,
    );
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    let delta = max_c - min_c;
    let h = if delta == 0.0 {
        0.0
    } else if max_c == r {
        60.0 * (((g - b) / delta) % 6.0)
    } else if max_c == g {
        60.0 * (((b - r) / delta) + 2.0)
    } else {
        60.0 * (((r - g) / delta) + 4.0)
    };
    let h = if h < 0.0 { h + 360.0 } else { h };
    let mut s = if max_c == 0.0 { 0.0 } else { delta / max_c };
    let mut v = max_c * (factor as f64 / 100.0);
    if v > 1.0 {
        s = (s - (v - 1.0)).clamp(0.0, 1.0);
        v = 1.0;
    }
    hsv_to_rgb(h, s, v)
}

fn hsv_to_rgb(h: f64, s: f64, v: f64) -> Rgb {
    let c = v * s;
    let x = c * (1.0 - (((h / 60.0) % 2.0) - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    (
        ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

// ---------------------------------------------------------------------------
// Pixel drawing primitives on ShmSurface (BGRA32)
// ---------------------------------------------------------------------------

#[inline]
pub fn blend_pixel(surf: &mut ShmSurface, x: i32, y: i32, rgb: Rgb, alpha: u8) {
    if alpha == 0 {
        return;
    }
    let w = surf.width() as i32;
    let h = surf.height() as i32;
    if x < 0 || y < 0 || x >= w || y >= h {
        return;
    }
    let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
    let px = surf.pixels_mut();
    if alpha == 255 {
        px[idx] = rgb.2;
        px[idx + 1] = rgb.1;
        px[idx + 2] = rgb.0;
        px[idx + 3] = 255;
    } else {
        let a = alpha as u32;
        let inv = 255 - a;
        px[idx] = ((px[idx] as u32 * inv + rgb.2 as u32 * a + 127) / 255) as u8;
        px[idx + 1] = ((px[idx + 1] as u32 * inv + rgb.1 as u32 * a + 127) / 255) as u8;
        px[idx + 2] = ((px[idx + 2] as u32 * inv + rgb.0 as u32 * a + 127) / 255) as u8;
        px[idx + 3] = 255;
    }
}

/// Draw an antialiased filled circle with optional outline ring.
pub fn draw_colour_dot(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    size: i32,
    fill: Rgb,
    ring: Rgb,
) {
    let cx = x as f32 + (size as f32) * 0.5;
    let cy = y as f32 + (size as f32) * 0.5;
    let margin = (size / 8).max(1) as f32;
    let outer_r = ((size as f32) * 0.5 - margin).max(2.0);
    let ring_w = (size / 14).max(1) as f32;
    let inner_r = (outer_r - ring_w).max(1.0);

    for py in (y - 1)..=(y + size + 1) {
        for px in (x - 1)..=(x + size + 1) {
            let dx = (px as f32 + 0.5) - cx;
            let dy = (py as f32 + 0.5) - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= inner_r - 0.5 {
                blend_pixel(surf, px, py, fill, 255);
            } else if dist <= outer_r + 0.5 {
                let outer_cov = (outer_r + 0.5 - dist).clamp(0.0, 1.0);
                let inner_cov = (inner_r + 0.5 - dist).clamp(0.0, 1.0);
                if inner_cov > 0.0 {
                    blend_pixel(surf, px, py, fill, (inner_cov * 255.0) as u8);
                }
                let ring_cov = (outer_cov - inner_cov).clamp(0.0, 1.0);
                if ring_cov > 0.0 {
                    blend_pixel(surf, px, py, ring, (ring_cov * 255.0) as u8);
                }
            }
        }
    }
}

/// Draw an antialiased hollow circular ring (e.g. active swatch white ring).
pub fn draw_ring(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    radius: f32,
    thickness: f32,
    rgb: Rgb,
) {
    let half = (thickness * 0.5).max(0.5);
    let x0 = (cx - radius - half - 1.5).floor() as i32;
    let x1 = (cx + radius + half + 1.5).ceil() as i32;
    let y0 = (cy - radius - half - 1.5).floor() as i32;
    let y1 = (cy + radius + half + 1.5).ceil() as i32;
    for py in y0..=y1 {
        for px in x0..=x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dy = (py as f32 + 0.5) - cy;
            let d = ((dx * dx + dy * dy).sqrt() - radius).abs();
            let cov = (half + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(surf, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

pub fn draw_disc(surf: &mut ShmSurface, cx: f32, cy: f32, radius: f32, rgb: Rgb) {
    let x0 = (cx - radius - 1.5).floor() as i32;
    let x1 = (cx + radius + 1.5).ceil() as i32;
    let y0 = (cy - radius - 1.5).floor() as i32;
    let y1 = (cy + radius + 1.5).ceil() as i32;
    for py in y0..=y1 {
        for px in x0..=x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dy = (py as f32 + 0.5) - cy;
            let d = (dx * dx + dy * dy).sqrt();
            let cov = (radius + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(surf, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

pub fn draw_segment_aa(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    thickness: f32,
    rgb: Rgb,
) {
    let half = (thickness * 0.5).max(0.5);
    let min_x = (x0.min(x1) - half - 1.5).floor() as i32;
    let max_x = (x0.max(x1) + half + 1.5).ceil() as i32;
    let min_y = (y0.min(y1) - half - 1.5).floor() as i32;
    let max_y = (y0.max(y1) + half + 1.5).ceil() as i32;
    let vx = x1 - x0;
    let vy = y1 - y0;
    let len2 = vx * vx + vy * vy;
    for py in min_y..=max_y {
        for px in min_x..=max_x {
            let cx = px as f32 + 0.5;
            let cy = py as f32 + 0.5;
            let t = if len2 > 0.0001 {
                (((cx - x0) * vx + (cy - y0) * vy) / len2).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let proj_x = x0 + t * vx;
            let proj_y = y0 + t * vy;
            let dist = ((cx - proj_x).powi(2) + (cy - proj_y).powi(2)).sqrt();
            let cov = (half + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(surf, px, py, rgb, (cov * 255.0).round() as u8);
            }
        }
    }
}

/// `+` New note icon in top strip / pill button.
pub fn draw_plus_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: Rgb) {
    let t = ((size as f32) / 11.5).max(1.3);
    let m = (size as f32) * 0.18;
    let cx = x as f32 + (size as f32) * 0.5;
    let cy = y as f32 + (size as f32) * 0.5;
    draw_segment_aa(surf, x as f32 + m, cy, x as f32 + size as f32 - m, cy, t, rgb);
    draw_segment_aa(surf, cx, y as f32 + m, cx, y as f32 + size as f32 - m, t, rgb);
}

/// Pushpin icon for Keep on Top (`pinned = true`: upright bold pin; `false`: angled outline pin).
pub fn draw_pin_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, pinned: bool, rgb: Rgb) {
    let sz = size as f32;
    let t = (sz / 11.5).max(1.2);
    let ox = x as f32;
    let oy = y as f32;
    if pinned {
        // Crisp upright tack
        let cx = ox + sz * 0.50;
        draw_segment_aa(surf, ox + sz * 0.30, oy + sz * 0.18, ox + sz * 0.70, oy + sz * 0.18, t * 1.15, rgb);
        draw_segment_aa(surf, ox + sz * 0.36, oy + sz * 0.22, ox + sz * 0.36, oy + sz * 0.50, t, rgb);
        draw_segment_aa(surf, ox + sz * 0.64, oy + sz * 0.22, ox + sz * 0.64, oy + sz * 0.50, t, rgb);
        draw_segment_aa(surf, ox + sz * 0.22, oy + sz * 0.54, ox + sz * 0.78, oy + sz * 0.54, t * 1.15, rgb);
        draw_segment_aa(surf, cx, oy + sz * 0.56, cx, oy + sz * 0.86, t, rgb);
    } else {
        // Sleek 45-degree angled pushpin
        draw_segment_aa(surf, ox + sz * 0.54, oy + sz * 0.16, ox + sz * 0.84, oy + sz * 0.46, t, rgb);
        draw_segment_aa(surf, ox + sz * 0.58, oy + sz * 0.24, ox + sz * 0.38, oy + sz * 0.44, t, rgb);
        draw_segment_aa(surf, ox + sz * 0.76, oy + sz * 0.42, ox + sz * 0.56, oy + sz * 0.62, t, rgb);
        draw_segment_aa(surf, ox + sz * 0.28, oy + sz * 0.38, ox + sz * 0.62, oy + sz * 0.72, t, rgb);
        draw_segment_aa(surf, ox + sz * 0.44, oy + sz * 0.56, ox + sz * 0.18, oy + sz * 0.82, t, rgb);
    }
}

/// Stacked-notes / list icon for opening the Notes List hub window.
pub fn draw_list_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: Rgb) {
    let sz = size as f32;
    let t = (sz / 11.5).max(1.2);
    let ox = x as f32;
    let oy = y as f32;
    let dot_x = ox + sz * 0.20;
    let dot_r = (sz * 0.068).max(1.1);
    let lx0 = ox + sz * 0.36;
    let lx1 = ox + sz * 0.84;
    for frac in [0.26f32, 0.50, 0.74] {
        let cy = oy + sz * frac;
        draw_disc(surf, dot_x, cy, dot_r, rgb);
        draw_segment_aa(surf, lx0, cy, lx1, cy, t, rgb);
    }
}

/// Open-note pop-out arrow icon for Notes List hover quick-action pill.
pub fn draw_open_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: Rgb) {
    let sz = size as f32;
    let t = (sz / 11.5).max(1.2);
    let ox = x as f32;
    let oy = y as f32;
    // Open box (left + bottom + partial top/right)
    draw_segment_aa(surf, ox + sz * 0.20, oy + sz * 0.24, ox + sz * 0.20, oy + sz * 0.80, t, rgb);
    draw_segment_aa(surf, ox + sz * 0.20, oy + sz * 0.80, ox + sz * 0.76, oy + sz * 0.80, t, rgb);
    draw_segment_aa(surf, ox + sz * 0.20, oy + sz * 0.24, ox + sz * 0.46, oy + sz * 0.24, t, rgb);
    draw_segment_aa(surf, ox + sz * 0.76, oy + sz * 0.54, ox + sz * 0.76, oy + sz * 0.80, t, rgb);
    // Outward arrow top-right
    draw_segment_aa(surf, ox + sz * 0.44, oy + sz * 0.56, ox + sz * 0.82, oy + sz * 0.18, t, rgb);
    draw_segment_aa(surf, ox + sz * 0.56, oy + sz * 0.18, ox + sz * 0.82, oy + sz * 0.18, t, rgb);
    draw_segment_aa(surf, ox + sz * 0.82, oy + sz * 0.18, ox + sz * 0.82, oy + sz * 0.44, t, rgb);
}

/// Restore arrow icon for Recently Deleted hover quick-action pill.
pub fn draw_restore_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: Rgb) {
    let sz = size as f32;
    let t = (sz / 11.5).max(1.2);
    let ox = x as f32;
    let oy = y as f32;
    // Arrowhead pointing left at top-left
    draw_segment_aa(surf, ox + sz * 0.20, oy + sz * 0.36, ox + sz * 0.38, oy + sz * 0.20, t, rgb);
    draw_segment_aa(surf, ox + sz * 0.20, oy + sz * 0.36, ox + sz * 0.38, oy + sz * 0.52, t, rgb);
    // Horizontal bar + loop back
    draw_segment_aa(surf, ox + sz * 0.22, oy + sz * 0.36, ox + sz * 0.68, oy + sz * 0.36, t, rgb);
    draw_segment_aa(surf, ox + sz * 0.68, oy + sz * 0.36, ox + sz * 0.80, oy + sz * 0.48, t, rgb);
    draw_segment_aa(surf, ox + sz * 0.80, oy + sz * 0.48, ox + sz * 0.80, oy + sz * 0.66, t, rgb);
    draw_segment_aa(surf, ox + sz * 0.80, oy + sz * 0.66, ox + sz * 0.68, oy + sz * 0.78, t, rgb);
    draw_segment_aa(surf, ox + sz * 0.68, oy + sz * 0.78, ox + sz * 0.34, oy + sz * 0.78, t, rgb);
}

/// Minimalist trash can icon for Notes List hover quick-delete pill.
pub fn draw_trash_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: Rgb) {
    let sz = size as f32;
    let t = (sz / 12.0).max(1.2);
    let ox = x as f32;
    let oy = y as f32;
    // Lid + handle
    draw_segment_aa(surf, ox + sz * 0.18, oy + sz * 0.26, ox + sz * 0.82, oy + sz * 0.26, t, rgb);
    draw_segment_aa(surf, ox + sz * 0.38, oy + sz * 0.16, ox + sz * 0.62, oy + sz * 0.16, t, rgb);
    // Bin body
    draw_segment_aa(surf, ox + sz * 0.26, oy + sz * 0.28, ox + sz * 0.30, oy + sz * 0.82, t, rgb);
    draw_segment_aa(surf, ox + sz * 0.74, oy + sz * 0.28, ox + sz * 0.70, oy + sz * 0.82, t, rgb);
    draw_segment_aa(surf, ox + sz * 0.30, oy + sz * 0.82, ox + sz * 0.70, oy + sz * 0.82, t, rgb);
    // Inner ribs
    draw_segment_aa(surf, ox + sz * 0.42, oy + sz * 0.40, ox + sz * 0.43, oy + sz * 0.68, t * 0.9, rgb);
    draw_segment_aa(surf, ox + sz * 0.58, oy + sz * 0.40, ox + sz * 0.57, oy + sz * 0.68, t * 0.9, rgb);
}

/// `⋯` More menu icon (3 crisp horizontal dots).
pub fn draw_more_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: Rgb) {
    let cy = y as f32 + (size as f32) * 0.5;
    let r = ((size as f32) * 0.088).max(1.4);
    let spread = (size as f32) * 0.28;
    let cx = x as f32 + (size as f32) * 0.5;
    draw_disc(surf, cx - spread, cy, r, rgb);
    draw_disc(surf, cx, cy, r, rgb);
    draw_disc(surf, cx + spread, cy, r, rgb);
}

/// `×` Close icon in top strip / search clear.
pub fn draw_close_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: Rgb) {
    let m = (size as f32) * 0.20;
    let t = ((size as f32) / 13.0).max(1.2);
    let x0 = x as f32 + m;
    let y0 = y as f32 + m;
    let x1 = x as f32 + size as f32 - m;
    let y1 = y as f32 + size as f32 - m;
    draw_segment_aa(surf, x0, y0, x1, y1, t, rgb);
    draw_segment_aa(surf, x1, y0, x0, y1, t, rgb);
}

/// Magnifying glass icon in the Notes List search bar (`sticky.search`).
pub fn draw_search_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: Rgb) {
    let cx = x as f32 + (size as f32) * 0.43;
    let cy = y as f32 + (size as f32) * 0.43;
    let r = (size as f32) * 0.26;
    let stroke = ((size as f32) / 12.0).max(1.2);
    draw_ring(surf, cx, cy, r, stroke, rgb);
    let h0 = r * 0.72;
    draw_segment_aa(
        surf,
        cx + h0,
        cy + h0,
        x as f32 + (size as f32) * 0.84,
        y as f32 + (size as f32) * 0.84,
        stroke,
        rgb,
    );
}

/// Format bar icons (`B`, `I`, `U`, `S`, `Bullets`) for the bottom formatting bar.
pub fn draw_format_icon(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    key: &str,
    pos: (i32, i32),
    size: i32,
    scale: f32,
    rgb: Rgb,
) {
    let (x, y) = pos;
    let stroke = ((size as f32) / 14.0).max(1.3);
    match key {
        "bold" => {
            let (asc, desc, _) = text.line_metrics(14.0, scale, FontRole::UiBold);
            let w = text.measure_width("B", 14.0, scale, FontRole::UiBold);
            let tx = x + (size - w) / 2;
            let ty = y + (size + asc - desc) / 2;
            surf.draw_text(
                text,
                tx,
                ty,
                x + size + 8,
                "B",
                14.0,
                scale,
                FontRole::UiBold,
                rgb,
            );
        }
        "italic" => {
            // Crisp slanted serif-style italic I
            let top_y = y as f32 + (size as f32) * 0.16;
            let bot_y = y as f32 + (size as f32) * 0.84;
            let cx = x as f32 + (size as f32) * 0.50;
            let tilt = (size as f32) * 0.14;
            let serif = (size as f32) * 0.18;
            draw_segment_aa(
                surf,
                cx + tilt - serif,
                top_y,
                cx + tilt + serif,
                top_y,
                stroke,
                rgb,
            );
            draw_segment_aa(
                surf,
                cx - tilt - serif,
                bot_y,
                cx - tilt + serif,
                bot_y,
                stroke,
                rgb,
            );
            draw_segment_aa(surf, cx + tilt, top_y, cx - tilt, bot_y, stroke, rgb);
        }
        "underline" => {
            let (asc, desc, _) = text.line_metrics(13.0, scale, FontRole::UiRegular);
            let w = text.measure_width("U", 13.0, scale, FontRole::UiRegular);
            let tx = x + (size - w) / 2;
            let ty = y + (size + asc - desc) / 2 - (1.5 * scale).round() as i32;
            surf.draw_text(
                text,
                tx,
                ty,
                x + size + 8,
                "U",
                13.0,
                scale,
                FontRole::UiRegular,
                rgb,
            );
            let uy = y + (size as f32 * 0.86).round() as i32;
            let ul_w = (w + (2.0 * scale).round() as i32).min(size - 4);
            let ux = x + (size - ul_w) / 2;
            surf.fill_rect(ux, uy, ul_w, stroke.round() as i32, rgb);
        }
        "strike" => {
            let (asc, desc, _) = text.line_metrics(13.5, scale, FontRole::UiRegular);
            let w = text.measure_width("S", 13.5, scale, FontRole::UiRegular);
            let tx = x + (size - w) / 2;
            let ty = y + (size + asc - desc) / 2;
            surf.draw_text(
                text,
                tx,
                ty,
                x + size + 8,
                "S",
                13.5,
                scale,
                FontRole::UiRegular,
                rgb,
            );
            let sy = y + size / 2;
            let m = (size as f32 * 0.10).round() as i32;
            surf.fill_rect(x + m, sy, size - 2 * m, stroke.round() as i32, rgb);
        }
        "bullets" => {
            let dot_x = x as f32 + (size as f32) * 0.16;
            let dot_r = ((size as f32) * 0.068).max(1.2);
            let line_x = x + (size as f32 * 0.32).round() as i32;
            let line_w = (size as f32 * 0.60).round() as i32;
            let lh = stroke.round().max(1.0) as i32;
            for frac in [0.24f32, 0.50, 0.76] {
                let cy = y as f32 + (size as f32) * frac;
                draw_disc(surf, dot_x, cy, dot_r, rgb);
                surf.fill_rect(line_x, cy.round() as i32 - lh / 2, line_w, lh, rgb);
            }
        }
        _ => {}
    }
}

/// Draw a single styled text run (supporting bold, geometric italic slant, underline, strikethrough).
#[allow(clippy::too_many_arguments)]
pub fn draw_styled_run(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    baseline_y: i32,
    max_x: i32,
    s: &str,
    logical_px: f32,
    scale: f32,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    rgb: Rgb,
) -> i32 {
    if s.is_empty() {
        return 0;
    }
    let role = if bold {
        FontRole::UiBold
    } else {
        FontRole::UiRegular
    };
    let (asc, desc, _) = text.line_metrics(logical_px, scale, role);
    let w = if italic {
        let layout = text.layout_line(s, logical_px, scale, role);
        let pad_x = (asc as f32 * 0.35).ceil() as i32 + 4;
        let scratch_w = (layout.width_phys + pad_x * 2).max(1) as u32;
        let scratch_h = (asc + desc + 6).max(1) as u32;
        let base_in_scratch = asc + 2;
        let mut scratch = vec![0u8; (scratch_w as usize) * (scratch_h as usize) * 4];
        text.draw_line_bgra(
            &mut scratch,
            scratch_w,
            scratch_h,
            pad_x,
            base_in_scratch,
            scratch_w as i32,
            s,
            logical_px,
            scale,
            role,
            (255, 255, 255),
        );
        let sw = surf.width() as i32;
        let sh = surf.height() as i32;
        for row in 0..scratch_h as i32 {
            let py = baseline_y - base_in_scratch + row;
            if py < 0 || py >= sh {
                continue;
            }
            let dy_from_base = base_in_scratch - row;
            let shear = ((dy_from_base as f32) * 0.22).round() as i32;
            for col in 0..scratch_w as i32 {
                let off = ((row as usize) * (scratch_w as usize) + (col as usize)) * 4;
                let a = scratch[off + 3];
                if a == 0 {
                    continue;
                }
                let px = x + (col - pad_x) + shear;
                if px >= 0 && px < sw && px < max_x {
                    blend_pixel(surf, px, py, rgb, a);
                }
            }
        }
        layout.width_phys
    } else {
        let layout = text.layout_line(s, logical_px, scale, role);
        surf.draw_text(text, x, baseline_y, max_x, s, logical_px, scale, role, rgb);
        layout.width_phys
    };

    let draw_w = w.min((max_x - x).max(0));
    let thick = (1.0 * scale).round().max(1.0) as i32;
    if underline && draw_w > 0 {
        let uy = baseline_y + (desc / 3).max(thick);
        surf.fill_rect(x, uy, draw_w, thick, rgb);
    }
    if strike && draw_w > 0 {
        let sy = baseline_y - (asc * 38 / 100);
        surf.fill_rect(x, sy, draw_w, thick, rgb);
    }
    w
}
