//! C6 — Titanium Neon palette, smooth anti-aliased progress rings with rounded end-caps,
//! elevated Code C cards, custom vector tab & control icons, spinbox arrows, and PNG tab
//! icon loading for `nfua-clock-rs`.

use nfua_common_rs::icon_loader::{self, IconLoader, IconPixmap};
use nfua_common_rs::modern_ui::{
    draw_card, fill_rounded_rect, mix_rgb, stroke_rounded_rect, ModernTokens,
};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::ShmSurface;
use std::env;
use std::path::PathBuf;

pub type Rgb = (u8, u8, u8);

const TAB_TIMER_PNG: &[u8] = include_bytes!("../assets/tabs/tab-timer.png");
const TAB_STOPWATCH_PNG: &[u8] = include_bytes!("../assets/tabs/tab-stopwatch.png");
const TAB_FOCUS_PNG: &[u8] = include_bytes!("../assets/tabs/tab-focus.png");
const TAB_ALARM_PNG: &[u8] = include_bytes!("../assets/tabs/tab-alarm.png");

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub tok: ModernTokens,
    pub window: Rgb,
    pub header_bg: Rgb,
    pub card: Rgb,
    pub card2: Rgb,
    pub card_border: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_faint: Rgb,
    pub text_disabled: Rgb,
    pub note_text: Rgb,
    pub big_text: Rgb,
    pub hover: Rgb,
    pub pressed: Rgb,
    pub border: Rgb,
    pub border_strong: Rgb,
    pub line: Rgb,
    pub accent: Rgb,
    pub accent_hover: Rgb,
    pub accent_pressed: Rgb,
    pub accent_soft: Rgb,
    pub accent_text_bg: Rgb,
    pub accent_text: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_border: Rgb,
    pub button_border_hover: Rgb,
    pub button_border_disabled: Rgb,
    pub button_disabled_bg: Rgb,
    pub preset: Rgb,
    pub preset_hover: Rgb,
    pub field: Rgb,
    pub field_border: Rgb,
    pub field_border_focus: Rgb,
    pub field_text: Rgb,
    pub menu_bg: Rgb,
    pub menu_border: Rgb,
    pub ring_track: Rgb,
    pub ring_paused: Rgb,
    pub ring_done: Rgb,
    pub best: Rgb,
    pub worst: Rgb,
    pub warn: Rgb,
    pub break_col: Rgb,
    pub danger: Rgb,
    pub danger_soft: Rgb,
    pub warning_soft: Rgb,
    pub success_soft: Rgb,
}

impl Palette {
    pub fn from_tokens(light: bool, tok: ModernTokens) -> Self {
        let accent = tok.accent;
        let accent_hover = if light {
            mix_rgb(accent, (0, 0, 0), 0.12)
        } else {
            mix_rgb(accent, (255, 255, 255), 0.14)
        };
        let accent_pressed = if light {
            mix_rgb(accent, (0, 0, 0), 0.22)
        } else {
            mix_rgb(accent, (0, 0, 0), 0.14)
        };
        let pressed = if light {
            mix_rgb(tok.hover, (0, 0, 0), 0.08)
        } else {
            mix_rgb(tok.hover, (255, 255, 255), 0.08)
        };
        let best = if light {
            mix_rgb(tok.success, (0, 0, 0), 0.24)
        } else {
            tok.success
        };
        let worst = if light {
            mix_rgb(tok.danger, (0, 0, 0), 0.12)
        } else {
            tok.danger
        };
        let ring_track = if light { tok.border } else { tok.card2 };

        Self {
            tok,
            window: tok.canvas,
            header_bg: tok.sidebar,
            card: tok.card,
            card2: tok.card2,
            card_border: tok.border,
            text: tok.text,
            text_dim: tok.muted,
            text_faint: mix_rgb(tok.muted, tok.card, if light { 0.30 } else { 0.35 }),
            text_disabled: mix_rgb(tok.muted, tok.card, if light { 0.45 } else { 0.48 }),
            note_text: tok.muted,
            big_text: tok.text,
            hover: tok.hover,
            pressed,
            border: tok.border,
            border_strong: tok.border_strong,
            line: tok.border,
            accent,
            accent_hover,
            accent_pressed,
            accent_soft: tok.accent_soft,
            accent_text_bg: accent,
            accent_text: tok.accent_ink,
            button: tok.card2,
            button_hover: tok.hover,
            button_border: tok.border,
            button_border_hover: tok.border_strong,
            button_border_disabled: mix_rgb(tok.border, tok.card, 0.45),
            button_disabled_bg: mix_rgb(tok.card, tok.card2, 0.50),
            preset: tok.card2,
            preset_hover: tok.accent_soft,
            field: if light { tok.card } else { tok.sidebar },
            field_border: tok.border_strong,
            field_border_focus: accent,
            field_text: tok.text,
            menu_bg: if light { tok.card } else { tok.card2 },
            menu_border: tok.border_strong,
            ring_track,
            ring_paused: tok.muted,
            ring_done: tok.warning,
            best,
            worst,
            warn: worst,
            break_col: tok.success,
            danger: tok.danger,
            danger_soft: mix_rgb(tok.card, tok.danger, if light { 0.12 } else { 0.22 }),
            warning_soft: mix_rgb(tok.card, tok.warning, if light { 0.14 } else { 0.20 }),
            success_soft: mix_rgb(tok.card, tok.success, if light { 0.14 } else { 0.18 }),
        }
    }

    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        let tok = nfua_ui::palette::tokens(light, accent_hex);
        Self::from_tokens(light, tok)
    }
}

/// Draw a Code C (`12 lpx`) elevated card using `modern_ui::draw_card`, with an optional
/// semantic border override (e.g. ringing warning or active edit accent) while keeping the
/// crisp 12% dark-mode top specular rim.
#[allow(clippy::too_many_arguments)]
pub fn draw_modern_card(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
    tok: &ModernTokens,
    border_override: Option<Rgb>,
    thick_border: bool,
) {
    match border_override {
        None => draw_card(surf, x, y, w, h, scale, tok),
        Some(bdr) => {
            let r = ModernTokens::radius_px(tok.r_card, w, h, scale);
            let b1 = (1.0 * scale).round().max(1.0) as i32;
            let bw = if thick_border { (b1 * 2).max(2) } else { b1 };
            fill_rounded_rect(surf, x, y, w, h, r, tok.card);
            stroke_rounded_rect(surf, x, y, w, h, r, bw, bdr);
            if !tok.is_light && w > r * 2 + 4 {
                let spec = mix_rgb(tok.card, (255, 255, 255), 0.12);
                surf.fill_rect(x + r, y + bw, w - r * 2, b1, spec);
            }
        }
    }
}

/// Load the 4 official transparent PNG tab icons via `IconLoader`:
/// 1. User icon slot override (`clock.tab.<name>`) in `icons.json`
/// 2. `$NFUA_CLOCK_ASSETS_DIR/tabs/tab-<name>.png`, `~/.local/share/nfua/nfua-clock/assets/tabs/...`
///    or `/usr/lib/nfua/nfua-clock/assets/tabs/...`
/// 3. Built-in embedded official NFUA PNGs decoded directly in memory via `icon_loader::decode_png_bytes`.
pub fn load_tab_icons(loader: &mut IconLoader, size_px: u32) -> [Option<IconPixmap>; 4] {
    let specs: [(&str, &str, &[u8]); 4] = [
        ("clock.tab.timer", "tab-timer.png", TAB_TIMER_PNG),
        ("clock.tab.stopwatch", "tab-stopwatch.png", TAB_STOPWATCH_PNG),
        ("clock.tab.focus", "tab-focus.png", TAB_FOCUS_PNG),
        ("clock.tab.alarm", "tab-alarm.png", TAB_ALARM_PNG),
    ];

    let mut out: [Option<IconPixmap>; 4] = [None, None, None, None];
    for (idx, (slot, fname, bytes)) in specs.iter().enumerate() {
        // 1. User slot override
        if let Some(ic) = loader.load(slot, size_px) {
            out[idx] = Some(ic.clone());
            continue;
        }
        // 2. Installed asset search paths
        let mut cands: Vec<PathBuf> = Vec::new();
        if let Ok(dir) = env::var("NFUA_CLOCK_ASSETS_DIR") {
            if !dir.is_empty() {
                cands.push(PathBuf::from(dir).join("tabs").join(fname));
            }
        }
        if let Ok(exe) = env::current_exe() {
            if let Some(ed) = exe.parent() {
                cands.push(ed.join("assets").join("tabs").join(fname));
                cands.push(ed.join("../../apps/nfua-clock-rs/assets/tabs").join(fname));
            }
        }
        let user = paths::xdg_base(XdgKind::Data).join(paths::ROOT);
        cands.push(user.join("nfua-clock/assets/tabs").join(fname));
        cands.push(user.join("clock/assets/tabs").join(fname));
        cands.push(PathBuf::from("/usr/lib/nfua/nfua-clock/assets/tabs").join(fname));
        cands.push(PathBuf::from("/usr/share/nfua/nfua-clock/assets/tabs").join(fname));

        let mut loaded = None;
        for c in cands {
            if c.is_file() {
                if let Some(ic) = loader.load(&c.to_string_lossy(), size_px) {
                    loaded = Some(ic.clone());
                    break;
                }
            }
        }
        if loaded.is_some() {
            out[idx] = loaded;
            continue;
        }
        // 3. Embedded official PNG decoded directly in memory
        out[idx] = icon_loader::decode_png_bytes(bytes, size_px);
    }
    out
}

#[inline]
fn blend_pixel(buf: &mut [u8], stride: usize, bounds: (i32, i32), pos: (i32, i32), rgb: Rgb, a: f32) {
    let (bw, bh) = bounds;
    let (x, y) = pos;
    if x < 0 || y < 0 || x >= bw || y >= bh || a <= 0.002 {
        return;
    }
    let off = ((y as usize) * stride + x as usize) * 4;
    if a >= 0.998 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
        buf[off + 3] = 255;
        return;
    }
    let au = (a * 255.0).round().clamp(0.0, 255.0) as u32;
    let inv = 255 - au;
    buf[off] = ((rgb.2 as u32 * au + buf[off] as u32 * inv + 127) / 255) as u8;
    buf[off + 1] = ((rgb.1 as u32 * au + buf[off + 1] as u32 * inv + 127) / 255) as u8;
    buf[off + 2] = ((rgb.0 as u32 * au + buf[off + 2] as u32 * inv + 127) / 255) as u8;
    buf[off + 3] = 255;
}

#[inline]
fn seg_dist(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let vx = b.0 - a.0;
    let vy = b.1 - a.1;
    let wx = px - a.0;
    let wy = py - a.1;
    let l2 = vx * vx + vy * vy;
    let t = if l2 > 0.0 {
        ((wx * vx + wy * vy) / l2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (px - (a.0 + t * vx)).hypot(py - (a.1 + t * vy))
}

/// Smooth analytic-AA progress ring with rounded active end-caps.
/// Arc starts at 12 o'clock and sweeps clockwise by `frac` (`0.0..=1.0`).
#[allow(clippy::too_many_arguments)]
pub fn draw_ring(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    diameter: i32,
    stroke: i32,
    frac: f32,
    track_rgb: Rgb,
    arc_rgb: Rgb,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();

    let d = diameter as f32;
    let w = (stroke.max(2)) as f32;
    let cx = x as f32 + d * 0.5;
    let cy = y as f32 + d * 0.5;
    let r_mid = (d - w - 2.0).max(2.0) * 0.5;
    let half_w = w * 0.5;
    let r_outer = r_mid + half_w;
    let r_inner = (r_mid - half_w).max(0.0);

    let frac = frac.clamp(0.0, 1.0);
    let sweep_rad = frac * std::f32::consts::TAU;
    let end_dx = r_mid * sweep_rad.sin();
    let end_dy = -r_mid * sweep_rad.cos();

    let min_x = (x - 1).max(0);
    let max_x = (x + diameter + 1).min(bw - 1);
    let min_y = (y - 1).max(0);
    let max_y = (y + diameter + 1).min(bh - 1);

    for py in min_y..=max_y {
        let dy = (py as f32 + 0.5) - cy;
        for px in min_x..=max_x {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist < r_inner - 1.5 || dist > r_outer + 1.5 {
                continue;
            }
            // Radial coverage
            let cov_out = (r_outer + 0.5 - dist).clamp(0.0, 1.0);
            let cov_in = (dist - (r_inner - 0.5)).clamp(0.0, 1.0);
            let ring_cov = cov_out.min(cov_in);
            if ring_cov <= 0.002 {
                continue;
            }
            // Draw track first
            blend_pixel(buf, stride, (bw, bh), (px, py), track_rgb, ring_cov);

            if frac > 0.0005 {
                if frac >= 0.9995 {
                    blend_pixel(buf, stride, (bw, bh), (px, py), arc_rgb, ring_cov);
                } else {
                    // Angle clockwise from 12 o'clock (0..TAU)
                    let mut ang = dx.atan2(-dy);
                    if ang < 0.0 {
                        ang += std::f32::consts::TAU;
                    }
                    let sector_cov = if ang <= sweep_rad { ring_cov } else { 0.0 };
                    // Exact rounded end-caps at ang = 0 and ang = sweep_rad
                    let d_start = dx.hypot(dy + r_mid);
                    let d_end = (dx - end_dx).hypot(dy - end_dy);
                    let cap_start = (half_w + 0.5 - d_start).clamp(0.0, 1.0);
                    let cap_end = (half_w + 0.5 - d_end).clamp(0.0, 1.0);
                    let final_cov = sector_cov.max(cap_start).max(cap_end);
                    if final_cov > 0.002 {
                        blend_pixel(buf, stride, (bw, bh), (px, py), arc_rgb, final_cov);
                    }
                }
            }
        }
    }
}

/// Crisp custom vector navigation tab icons (0=Timer, 1=Stopwatch, 2=Focus, 3=Alarm).
pub fn draw_tab_icon(surf: &mut ShmSurface, tab_idx: usize, x: i32, y: i32, sz: i32, rgb: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let s = sz.max(12) as f32;
    let stroke = (s * 0.115).max(1.5);
    let hs = stroke * 0.5;
    let cx = x as f32 + s * 0.5;
    let cy = y as f32 + s * 0.5;

    for py in (y - 1).max(0)..(y + sz + 1).min(bh) {
        let fy = py as f32 + 0.5;
        for px in (x - 1).max(0)..(x + sz + 1).min(bw) {
            let fx = px as f32 + 0.5;
            let d = match tab_idx {
                0 => {
                    // Timer: crisp circular dial + 12 o'clock to 2:30 hands
                    let r = s * 0.37;
                    let d_ring = ((fx - cx).hypot(fy - cy) - r).abs();
                    let d_h1 = seg_dist(fx, fy, (cx, cy), (cx, cy - r * 0.60));
                    let d_h2 = seg_dist(fx, fy, (cx, cy), (cx + r * 0.48, cy + r * 0.20));
                    let d_hub = (fx - cx).hypot(fy - cy) - hs * 0.65;
                    d_ring.min(d_h1).min(d_h2).min(d_hub)
                }
                1 => {
                    // Stopwatch: body slightly lowered + top crown bar & stem + diagonal hand
                    let scy = y as f32 + s * 0.57;
                    let r = s * 0.33;
                    let d_ring = ((fx - cx).hypot(fy - scy) - r).abs();
                    let top_y = y as f32 + s * 0.13;
                    let d_crown = seg_dist(fx, fy, (cx - s * 0.12, top_y), (cx + s * 0.12, top_y));
                    let d_stem = seg_dist(fx, fy, (cx, top_y), (cx, scy - r));
                    let d_hand = seg_dist(fx, fy, (cx, scy), (cx + r * 0.48, scy - r * 0.44));
                    d_ring.min(d_crown).min(d_stem).min(d_hand)
                }
                2 => {
                    // Focus: concentric target rings + crisp center dot
                    let r_out = s * 0.38;
                    let r_mid = s * 0.22;
                    let r_dot = s * 0.085;
                    let dist = (fx - cx).hypot(fy - cy);
                    let d_out = (dist - r_out).abs();
                    let d_mid = (dist - r_mid).abs();
                    let d_dot = dist - r_dot;
                    d_out.min(d_mid).min(d_dot)
                }
                _ => {
                    // Alarm: bell dome + flared rim + clapper + twin top ears
                    let dome_cy = y as f32 + s * 0.44;
                    let dome_r = s * 0.25;
                    let rim_y = y as f32 + s * 0.72;
                    let d_dome = if fy <= dome_cy {
                        ((fx - cx).hypot(fy - dome_cy) - dome_r).abs()
                    } else if fy <= rim_y {
                        ((fx - cx).abs() - dome_r).abs()
                    } else {
                        99.0
                    };
                    let d_rim = seg_dist(fx, fy, (cx - s * 0.34, rim_y), (cx + s * 0.34, rim_y));
                    let d_top = (fx - cx).hypot(fy - (dome_cy - dome_r - s * 0.05)) - s * 0.055;
                    let d_clap = (fx - cx).hypot(fy - (y as f32 + s * 0.84)) - s * 0.075;
                    d_dome.min(d_rim).min(d_top).min(d_clap)
                }
            };
            let cov = (hs + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.01 {
                blend_pixel(buf, stride, (bw, bh), (px, py), rgb, cov);
            }
        }
    }
}

/// Pixel-exact solid triangle arrow (zero blur).
pub fn draw_spin_triangle(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    half_h: i32,
    up: bool,
    rgb: Rgb,
) {
    let h = half_h.max(2);
    let top = cy - h / 2;
    for row in 0..h {
        let k = if up { row } else { h - 1 - row };
        let w = 2 + 2 * k;
        surf.fill_rect(cx - 1 - k, top + row, w, 1, rgb);
    }
}

/// Crisp vector microphone icon (`clock.voice`).
pub fn draw_mic_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: Rgb) {
    let s = size.max(12) as f32;
    let stroke = (s / 13.0).round().max(1.5);
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let cx = x as f32 + s * 0.5;

    let cap_r = s * 0.16;
    let cap_top_y = y as f32 + s * 0.12 + cap_r;
    let cap_bot_y = y as f32 + s * 0.56 - cap_r;
    let cradle_r = s * 0.29;
    let cradle_cy = y as f32 + s * 0.45;
    let stem_top = cradle_cy + cradle_r;
    let stem_bot = y as f32 + s * 0.88;
    let base_hw = s * 0.22;

    let hs = stroke * 0.5;
    for py in (y - 1).max(0)..(y + size + 1).min(bh) {
        let fy = py as f32 + 0.5;
        for px in (x - 1).max(0)..(x + size + 1).min(bw) {
            let fx = px as f32 + 0.5;
            let clamped_y = fy.clamp(cap_top_y, cap_bot_y);
            let d_cap = ((fx - cx).hypot(fy - clamped_y) - cap_r).abs();
            let mut d = d_cap;

            if fy >= cradle_cy - s * 0.04 {
                let d_cradle = if fy >= cradle_cy {
                    ((fx - cx).hypot(fy - cradle_cy) - cradle_r).abs()
                } else {
                    ((fx - cx).abs() - cradle_r)
                        .abs()
                        .hypot(cradle_cy - fy)
                        .min(((fx - cx).abs() - cradle_r).abs())
                };
                if fy >= cradle_cy || ((fx - cx).abs() - cradle_r).abs() < stroke {
                    d = d.min(d_cradle);
                }
            }

            if fy >= stem_top - hs && fy <= stem_bot + hs {
                let dy = if fy < stem_top {
                    stem_top - fy
                } else if fy > stem_bot {
                    fy - stem_bot
                } else {
                    0.0
                };
                d = d.min((fx - cx).abs().hypot(dy));
            }

            let dx_base = ((fx - cx).abs() - base_hw).max(0.0);
            d = d.min(dx_base.hypot((fy - stem_bot).abs()));

            let cov = (hs + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.01 {
                blend_pixel(buf, stride, (bw, bh), (px, py), rgb, cov);
            }
        }
    }
}

/// Crisp Copy icon (`clock.copy`, two overlapping sheets).
pub fn draw_copy_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, rgb: Rgb) {
    let t = (size / 16).max(1);
    let w = (size * 10) / 16;
    let h = (size * 11) / 16;
    let bx = x + size - w - t;
    let by = y + t;
    surf.fill_rect(bx, by, w, t, rgb);
    surf.fill_rect(bx + w - t, by, t, h, rgb);
    surf.fill_rect(bx, by, t, h / 3, rgb);
    surf.fill_rect(bx + w / 2, by + h - t, w - w / 2, t, rgb);
    let fx = x + t;
    let fy = y + size - h - t;
    surf.stroke_rect(fx, fy, w, h, t, rgb);
}

/// Crisp checkmark inside `(x, y, sz, sz)`.
pub fn draw_checkmark(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: Rgb) {
    let stroke = (sz as f32 / 8.0).max(1.5);
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let p0 = (x as f32 + sz as f32 * 0.22, y as f32 + sz as f32 * 0.52);
    let p1 = (x as f32 + sz as f32 * 0.42, y as f32 + sz as f32 * 0.72);
    let p2 = (x as f32 + sz as f32 * 0.78, y as f32 + sz as f32 * 0.28);

    let hs = stroke * 0.5;
    for py in y..(y + sz) {
        let fy = py as f32 + 0.5;
        for px in x..(x + sz) {
            let fx = px as f32 + 0.5;
            let d = seg_dist(fx, fy, p0, p1).min(seg_dist(fx, fy, p1, p2));
            let cov = (hs + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.01 {
                blend_pixel(buf, stride, (bw, bh), (px, py), rgb, cov);
            }
        }
    }
}

/// Crisp vector Play triangle inside `(x, y, sz, sz)`.
pub fn draw_play_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let s = sz.max(8) as f32;
    let x0 = x as f32 + s * 0.24;
    let x1 = x as f32 + s * 0.84;
    let y0 = y as f32 + s * 0.16;
    let y1 = y as f32 + s * 0.84;
    let ym = (y0 + y1) * 0.5;
    let dx = (x1 - x0).max(1.0);
    let half_h = ((y1 - y0) * 0.5).max(1.0);

    for py in (y - 1).max(0)..(y + sz + 1).min(bh) {
        let fy = py as f32 + 0.5;
        for px in (x - 1).max(0)..(x + sz + 1).min(bw) {
            let fx = px as f32 + 0.5;
            let t = ((fx - x0) / dx).clamp(0.0, 1.0);
            let max_dy = (1.0 - t) * half_h;
            let cov_l = (fx - x0 + 0.5).clamp(0.0, 1.0);
            let cov_r = (x1 - fx + 0.5).clamp(0.0, 1.0);
            let cov_v = (max_dy - (fy - ym).abs() + 0.5).clamp(0.0, 1.0);
            let cov = cov_l.min(cov_r).min(cov_v);
            if cov > 0.01 {
                blend_pixel(buf, stride, (bw, bh), (px, py), rgb, cov);
            }
        }
    }
}

/// Crisp vector Pause icon (two vertical bars) inside `(x, y, sz, sz)`.
pub fn draw_pause_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: Rgb) {
    let bar_w = ((sz as f32) * 0.24).round().max(2.0) as i32;
    let bar_h = ((sz as f32) * 0.68).round().max(6.0) as i32;
    let gap = ((sz as f32) * 0.20).round().max(2.0) as i32;
    let total_w = bar_w * 2 + gap;
    let bx = x + (sz - total_w) / 2;
    let by = y + (sz - bar_h) / 2;
    let r = (bar_w / 3).max(1);
    fill_rounded_rect(surf, bx, by, bar_w, bar_h, r, rgb);
    fill_rounded_rect(surf, bx + bar_w + gap, by, bar_w, bar_h, r, rgb);
}

/// Crisp vector Stop square inside `(x, y, sz, sz)`.
pub fn draw_stop_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: Rgb) {
    let side = ((sz as f32) * 0.58).round().max(5.0) as i32;
    let sx = x + (sz - side) / 2;
    let sy = y + (sz - side) / 2;
    fill_rounded_rect(surf, sx, sy, side, side, (side / 5).max(1), rgb);
}

/// Crisp vector Restart / Reset circular counter-clockwise arrow inside `(x, y, sz, sz)`.
pub fn draw_restart_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let s = sz.max(10) as f32;
    let cx = x as f32 + s * 0.52;
    let cy = y as f32 + s * 0.52;
    let r = s * 0.34;
    let stroke = (s * 0.13).max(1.6);
    let hs = stroke * 0.5;

    let tip = (cx - r * 0.72, cy - r * 0.62);
    let wing1 = (tip.0 + s * 0.28, tip.1 - s * 0.04);
    let wing2 = (tip.0 + s * 0.02, tip.1 - s * 0.28);

    for py in (y - 1).max(0)..(y + sz + 1).min(bh) {
        let fy = py as f32 + 0.5;
        for px in (x - 1).max(0)..(x + sz + 1).min(bw) {
            let fx = px as f32 + 0.5;
            let dx = fx - cx;
            let dy = fy - cy;
            let dist = dx.hypot(dy);
            let mut ang = dx.atan2(-dy);
            if ang < 0.0 {
                ang += std::f32::consts::TAU;
            }
            let deg = ang.to_degrees();
            let on_arc = !(235.0..312.0).contains(&deg);
            let mut d = if on_arc { (dist - r).abs() } else { 99.0 };
            d = d.min(seg_dist(fx, fy, tip, wing1));
            d = d.min(seg_dist(fx, fy, tip, wing2));
            let cov = (hs + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.01 {
                blend_pixel(buf, stride, (bw, bh), (px, py), rgb, cov);
            }
        }
    }
}

/// Crisp vector Skip icon (triangle + right bar) inside `(x, y, sz, sz)`.
pub fn draw_skip_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: Rgb) {
    let sub = ((sz as f32) * 0.78).round() as i32;
    draw_play_icon(
        surf,
        x - ((sz as f32) * 0.06).round() as i32,
        y + (sz - sub) / 2,
        sub,
        rgb,
    );
    let bar_w = ((sz as f32) * 0.16).round().max(2.0) as i32;
    let bar_h = ((sz as f32) * 0.58).round().max(6.0) as i32;
    let bx = x + sz - bar_w - ((sz as f32) * 0.14).round() as i32;
    let by = y + (sz - bar_h) / 2;
    fill_rounded_rect(surf, bx, by, bar_w, bar_h, (bar_w / 2).max(1), rgb);
}

/// Crisp vector Pencil / Edit icon inside `(x, y, sz, sz)`.
pub fn draw_edit_icon(surf: &mut ShmSurface, x: i32, y: i32, sz: i32, rgb: Rgb) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let s = sz.max(10) as f32;
    let stroke = (s * 0.13).max(1.5);
    let hs = stroke * 0.5;
    let p_tip = (x as f32 + s * 0.14, y as f32 + s * 0.86);
    let p_a = (x as f32 + s * 0.30, y as f32 + s * 0.70);
    let p_b = (x as f32 + s * 0.78, y as f32 + s * 0.22);

    for py in (y - 1).max(0)..(y + sz + 1).min(bh) {
        let fy = py as f32 + 0.5;
        for px in (x - 1).max(0)..(x + sz + 1).min(bw) {
            let fx = px as f32 + 0.5;
            let d_body = seg_dist(fx, fy, p_a, p_b) - hs * 0.9;
            let d_tip = seg_dist(fx, fy, p_tip, p_a);
            let d = d_body.min(d_tip);
            let cov = (hs + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.01 {
                blend_pixel(buf, stride, (bw, bh), (px, py), rgb, cov);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_c6_titanium_neon_palette_tokens() {
        // Canonical shared Titanium Neon ladder from `nfua-ui`.
        use nfua_common_rs::modern_ui::ModernPaletteId;
        let dark = Palette::from_tokens(
            false,
            nfua_ui::palette::tokens_for(ModernPaletteId::TitaniumNeon, false, "#3898ff"),
        );
        assert_eq!(dark.window, (0x0b, 0x10, 0x18));
        assert_eq!(dark.header_bg, (0x0e, 0x14, 0x1f));
        assert_eq!(dark.card, (0x10, 0x18, 0x26));
        assert_eq!(dark.card2, (0x14, 0x1f, 0x30));
        assert_eq!(dark.hover, (0x16, 0x22, 0x35));
        assert_eq!(dark.border, (0x24, 0x35, 0x4d));
        assert_eq!(dark.border_strong, (0x3a, 0x51, 0x70));
        assert_eq!(dark.text, (0xee, 0xf4, 0xff));
        assert_eq!(dark.text_dim, (0x8e, 0xa3, 0xc2));
        assert_eq!(dark.ring_track, dark.card2);

        let light = Palette::from_tokens(
            true,
            nfua_ui::palette::tokens_for(ModernPaletteId::TitaniumNeon, true, "#0078d7"),
        );
        assert_eq!(light.window, (0xf2, 0xf6, 0xfc));
        assert_eq!(light.header_bg, (0xea, 0xf0, 0xf8));
        assert_eq!(light.card, (0xff, 0xff, 0xff));
        assert_eq!(light.hover, (0xe5, 0xed, 0xf8));
        assert_eq!(light.border, (0xc5, 0xd4, 0xe8));
        assert_eq!(light.text, (0x10, 0x18, 0x28));
        assert_eq!(light.text_dim, (0x4f, 0x60, 0x7a));
    }
}
