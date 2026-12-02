//! Exact Dark & Light palettes matching `nfua_common/theme.py` + `nfua-sysprop/look.py`,
//! plus crisp procedural icons (with strict 90-degree sharp-corner 3x3 NFUA emblem).

use nfua_common_rs::icon_loader::IconLoader;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::theme::{self, ThemeMode};

pub type Rgb = (u8, u8, u8);

pub const GRID_CYAN: Rgb = (0x38, 0xbd, 0xf8);
pub const GRID_GOLD: Rgb = (0xff, 0xd7, 0x00);

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub dialog: Rgb,
    pub page: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub disabled_text: Rgb,
    pub error_text: Rgb,
    pub link: Rgb,
    pub border: Rgb,
    pub group_line: Rgb,
    pub accent: Rgb,
    pub on_accent: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_pressed: Rgb,
    pub button_border: Rgb,
    pub button_border_hover: Rgb,
    pub button_border_disabled: Rgb,
    pub field: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub field_border_hover: Rgb,
    pub field_border_focus: Rgb,
    pub table: Rgb,
    pub table_text: Rgb,
    pub table_sel: Rgb,
    pub table_sel_text: Rgb,
    pub table_hover: Rgb,
    pub header_line: Rgb,
    pub row_dim: Rgb,
    pub box_bg: Rgb,
    pub box_border: Rgb,
    pub box_hover: Rgb,
    pub box_disabled: Rgb,
    pub box_disabled_bg: Rgb,
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
    pub scroll_handle_active: Rgb,
    pub bezel_line: Rgb,
    pub warn_head: Rgb,
    pub warn_head_text: Rgb,
    pub warn_bg: Rgb,
    pub warn_line: Rgb,
    pub note_bg: Rgb,
    pub note_line: Rgb,
    pub mono: Rgb,
    pub diff_add: Rgb,
    pub diff_del: Rgb,
}

impl Palette {
    pub fn for_mode(mode: ThemeMode, accent_hex: &str) -> Self {
        let raw = theme::hex_to_rgb(accent_hex).unwrap_or((0x00, 0x78, 0xd7));
        let dialog = match mode {
            ThemeMode::Dark => (0x20, 0x20, 0x20),
            ThemeMode::Light => (0xf0, 0xf0, 0xf0),
        };
        let accent = theme::ensure_visible_on_bg(raw, dialog, 3.5);
        let on_accent = theme::contrast_ink(accent);
        match mode {
            ThemeMode::Dark => Self {
                light: false,
                dialog: (0x20, 0x20, 0x20),
                page: (0x2b, 0x2b, 0x2b),
                text: (0xff, 0xff, 0xff),
                text_dim: (0xa6, 0xa6, 0xa6),
                disabled_text: (0x8a, 0x8a, 0x8a),
                error_text: (0xff, 0x6b, 0x6b),
                link: (0x4c, 0xc2, 0xff),
                border: (0x53, 0x53, 0x53),
                group_line: (0x5a, 0x5a, 0x5a),
                accent,
                on_accent,
                button: (0x33, 0x33, 0x33),
                button_hover: (0x45, 0x45, 0x45),
                button_pressed: (0x55, 0x55, 0x55),
                button_border: (0x9b, 0x9b, 0x9b),
                button_border_hover: (0xd6, 0xd6, 0xd6),
                button_border_disabled: (0x55, 0x55, 0x55),
                field: (0x19, 0x19, 0x19),
                field_text: (0xff, 0xff, 0xff),
                field_border: (0x9b, 0x9b, 0x9b),
                field_border_hover: (0xd6, 0xd6, 0xd6),
                field_border_focus: accent,
                table: (0x19, 0x19, 0x19),
                table_text: (0xff, 0xff, 0xff),
                table_sel: accent,
                table_sel_text: on_accent,
                table_hover: (0x4d, 0x4d, 0x4d),
                header_line: (0x63, 0x63, 0x63),
                row_dim: (0x8a, 0x8a, 0x8a),
                box_bg: (0x1a, 0x1a, 0x1a),
                box_border: (0xc8, 0xc8, 0xc8),
                box_hover: (0xff, 0xff, 0xff),
                box_disabled: (0x55, 0x55, 0x55),
                box_disabled_bg: (0x2b, 0x2b, 0x2b),
                scroll_track: (0x17, 0x17, 0x17),
                scroll_handle: (0x4d, 0x4d, 0x4d),
                scroll_handle_hover: (0x6e, 0x6e, 0x6e),
                scroll_handle_active: (0x92, 0x92, 0x92),
                bezel_line: (0x8a, 0x8a, 0x8a),
                warn_head: (0xc5, 0x0f, 0x1f),
                warn_head_text: (0xff, 0xff, 0xff),
                warn_bg: (0x3a, 0x20, 0x23),
                warn_line: (0xe8, 0x11, 0x23),
                note_bg: (0x2b, 0x3a, 0x4a),
                note_line: (0x3a, 0x7b, 0xd5),
                mono: (0xd0, 0xd0, 0xd0),
                diff_add: (0x7e, 0xe7, 0x87),
                diff_del: (0xff, 0x7b, 0x72),
            },
            ThemeMode::Light => Self {
                light: true,
                dialog: (0xf0, 0xf0, 0xf0),
                page: (0xff, 0xff, 0xff),
                text: (0x00, 0x00, 0x00),
                text_dim: (0x57, 0x57, 0x57),
                disabled_text: (0x6d, 0x6d, 0x6d),
                error_text: (0xc5, 0x0f, 0x1f),
                link: (0x00, 0x66, 0xcc),
                border: (0xad, 0xad, 0xad),
                group_line: (0xdc, 0xdc, 0xdc),
                accent,
                on_accent,
                button: (0xe1, 0xe1, 0xe1),
                button_hover: (0xe5, 0xf1, 0xfb),
                button_pressed: (0xcc, 0xe4, 0xf7),
                button_border: (0xad, 0xad, 0xad),
                button_border_hover: accent,
                button_border_disabled: (0xbf, 0xbf, 0xbf),
                field: (0xff, 0xff, 0xff),
                field_text: (0x00, 0x00, 0x00),
                field_border: (0x7a, 0x7a, 0x7a),
                field_border_hover: (0x17, 0x17, 0x17),
                field_border_focus: accent,
                table: (0xff, 0xff, 0xff),
                table_text: (0x00, 0x00, 0x00),
                table_sel: (0xcc, 0xe8, 0xff),
                table_sel_text: (0x00, 0x00, 0x00),
                table_hover: (0xe5, 0xf3, 0xff),
                header_line: (0xd7, 0xd7, 0xd7),
                row_dim: (0x6d, 0x6d, 0x6d),
                box_bg: (0xff, 0xff, 0xff),
                box_border: (0x33, 0x33, 0x33),
                box_hover: accent,
                box_disabled: (0xbf, 0xbf, 0xbf),
                box_disabled_bg: (0xf0, 0xf0, 0xf0),
                scroll_track: (0xf0, 0xf0, 0xf0),
                scroll_handle: (0xcd, 0xcd, 0xcd),
                scroll_handle_hover: (0xa6, 0xa6, 0xa6),
                scroll_handle_active: (0x60, 0x60, 0x60),
                bezel_line: (0x2b, 0x2b, 0x2b),
                warn_head: (0xc5, 0x0f, 0x1f),
                warn_head_text: (0xff, 0xff, 0xff),
                warn_bg: (0xfd, 0xf1, 0xf1),
                warn_line: (0xd7, 0x0f, 0x1f),
                note_bg: (0xe5, 0xf1, 0xfb),
                note_line: (0x2a, 0x62, 0xc9),
                mono: (0x20, 0x20, 0x20),
                diff_add: (0x11, 0x63, 0x29),
                diff_del: (0xa4, 0x0e, 0x26),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Crisp procedural icons matching `icons.py` 1:1 (strict 90-deg NFUA 3x3 grid!)
// ---------------------------------------------------------------------------

fn sc(v: f32, size: i32) -> i32 {
    ((v * size as f32) / 32.0).round() as i32
}

/// Draw the Computer / Remote monitor icon with strict 90-degree sharp-corner 3x3 NFUA grid.
pub fn draw_monitor_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32, pal: &Palette, is_remote: bool) {
    let bdr = (size / 32).max(1);
    let bx = x + sc(2.0, size);
    let by = y + sc(4.0, size);
    let bw = sc(28.0, size);
    let bh = sc(19.0, size);
    // Outer bezel
    surf.fill_rect(bx, by, bw, bh, (0x4a, 0x4a, 0x4a));
    surf.stroke_rect(bx, by, bw, bh, bdr, pal.bezel_line);
    // Screen fill
    let sx = x + sc(4.0, size);
    let sy = y + sc(6.0, size);
    let sw = sc(24.0, size);
    let sh = sc(15.0, size);
    let screen_col = if is_remote {
        (0x5a, 0x5a, 0x5a)
    } else {
        (0x16, 0x21, 0x2e)
    };
    surf.fill_rect(sx, sy, sw, sh, screen_col);

    // Strict 90-degree sharp-corner 3x3 NFUA grid centered in screen (matches icons.py grid_logo_rects)
    let cell = (size * 2) / 32;
    if cell >= 2 {
        let gap = (cell / 2).max(1);
        let total = 3 * cell + 2 * gap;
        let cx = x + sc(16.0, size);
        let cy = y + sc(13.5, size);
        let gx0 = cx - total / 2;
        let gy0 = cy - total / 2;
        for j in 0..3 {
            for i in 0..3 {
                let col = if i == 1 && j == 1 { GRID_GOLD } else { GRID_CYAN };
                surf.fill_rect(gx0 + i * (cell + gap), gy0 + j * (cell + gap), cell, cell, col);
            }
        }
    }

    // Stand neck and base
    surf.fill_rect(x + sc(13.0, size), y + sc(23.0, size), sc(6.0, size), sc(4.0, size), (0x7a, 0x7a, 0x7a));
    surf.fill_rect(x + sc(8.0, size), y + sc(27.0, size), sc(16.0, size), sc(2.5, size).max(2), (0x5a, 0x5a, 0x5a));
}

/// Draw the admin shield icon (tries shared `symbol.admin-shield` slot first, else crisp fallback
/// with strict 90-degree sharp 3x3 NFUA emblem inside shield outline).
pub fn draw_shield_icon(
    surf: &mut ShmSurface,
    icons: &mut IconLoader,
    x: i32,
    y: i32,
    size: i32,
    disabled: bool,
) {
    if let Some(pix) = icons.load("symbol.admin-shield", size.max(16) as u32) {
        if disabled {
            let mut grey = pix.clone();
            for chunk in grey.rgba.chunks_exact_mut(4) {
                let luma = ((chunk[0] as u32 * 77 + chunk[1] as u32 * 150 + chunk[2] as u32 * 29) >> 8) as u8;
                chunk[0] = luma;
                chunk[1] = luma;
                chunk[2] = luma;
                chunk[3] = (chunk[3] as u32 * 145 / 255) as u8;
            }
            surf.blit_icon(x, y, &grey);
        } else {
            surf.blit_icon(x, y, pix);
        }
        return;
    }

    // Procedural fallback: classic shield silhouette + strict 90-deg 3x3 NFUA grid
    let pad = (size / 8).max(1);
    let sw = size - 2 * pad;
    let sh = size - 2 * pad;
    let x0 = x + pad;
    let y0 = y + pad;
    let outer = if disabled { (0x6e, 0x6e, 0x6e) } else { (0x2a, 0x62, 0xc9) };
    let inner = if disabled { (0x38, 0x38, 0x38) } else { (0x16, 0x26, 0x40) };
    let top_h = (sh * 65) / 100;
    surf.fill_rect(x0, y0, sw, top_h, outer);
    let bdr = (size / 16).max(1);
    surf.fill_rect(x0 + bdr, y0 + bdr, sw - 2 * bdr, top_h - bdr, inner);
    // Tapered bottom point
    let bot_h = (sh - top_h).max(1);
    for row in 0..bot_h {
        let inset = ((row + 1) * (sw / 2)) / (bot_h + 1);
        let rw = (sw - 2 * inset).max(2);
        surf.fill_rect(x0 + inset, y0 + top_h + row, rw, 1, outer);
        if rw > 2 * bdr && row + bdr < bot_h {
            surf.fill_rect(x0 + inset + bdr, y0 + top_h + row, rw - 2 * bdr, 1, inner);
        }
    }
    // Strict 90-degree 3x3 grid inside shield
    let cell = (size / 7).max(2);
    let gap = (cell / 3).max(1);
    let total = 3 * cell + 2 * gap;
    let gx0 = x + (size - total) / 2;
    let gy0 = y + (size - total) / 2 - (size / 14);
    for r in 0..3 {
        for c in 0..3 {
            let col = if disabled {
                if r == 1 && c == 1 { (0xa8, 0xa8, 0xa8) } else { (0x80, 0x80, 0x80) }
            } else if r == 1 && c == 1 {
                GRID_GOLD
            } else {
                GRID_CYAN
            };
            surf.fill_rect(gx0 + c * (cell + gap), gy0 + r * (cell + gap), cell, cell, col);
        }
    }
}

/// Device Manager icon: computer tower case with blue bay & green LED.
pub fn draw_devmgr_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32) {
    let bdr = (size / 32).max(1);
    let cx = x + sc(8.0, size);
    let cy = y + sc(3.0, size);
    let cw = sc(16.0, size);
    let ch = sc(26.0, size);
    surf.fill_rect(cx, cy, cw, ch, (0xd6, 0xd6, 0xd6));
    surf.stroke_rect(cx, cy, cw, ch, bdr, (0x3c, 0x3c, 0x3c));
    surf.fill_rect(x + sc(11.0, size), y + sc(7.0, size), sc(10.0, size), sc(3.0, size), (0x2a, 0x62, 0xc9));
    // Green power indicator circle
    let rad = sc(2.2, size).max(2);
    fill_circle(surf, x + sc(16.0, size), y + sc(22.0, size), rad, (0x3f, 0xae, 0x49));
}

/// Backup drive icon: horizontal drive chassis + green LED + blue restore arc.
pub fn draw_drive_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32) {
    let bdr = (size / 32).max(1);
    let dx = x + sc(3.0, size);
    let dy = y + sc(11.0, size);
    let dw = sc(26.0, size);
    let dh = sc(12.0, size);
    surf.fill_rect(dx, dy, dw, dh, (0xc8, 0xc8, 0xc8));
    surf.stroke_rect(dx, dy, dw, dh, bdr, (0x3c, 0x3c, 0x3c));
    fill_circle(surf, x + sc(24.0, size), y + sc(17.0, size), sc(1.8, size).max(2), (0x3f, 0xae, 0x49));
    // Blue arc above drive
    let thick = sc(2.0, size).max(1);
    let ax = x + sc(9.0, size);
    let ay = y + sc(4.0, size);
    let aw = sc(12.0, size);
    surf.fill_rect(ax + thick, ay, (aw - 2 * thick).max(2), thick, (0x2a, 0x62, 0xc9));
    surf.fill_rect(ax, ay + thick, thick, sc(3.0, size).max(2), (0x2a, 0x62, 0xc9));
    surf.fill_rect(ax + aw - thick, ay + thick, thick, sc(3.0, size).max(2), (0x2a, 0x62, 0xc9));
}

/// Cloud backup icon.
pub fn draw_cloud_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32) {
    let col = (0x9f, 0xc8, 0xff);
    let rim = (0x2a, 0x62, 0xc9);
    fill_circle(surf, x + sc(10.0, size), y + sc(18.0, size), sc(5.0, size).max(2), rim);
    fill_circle(surf, x + sc(17.0, size), y + sc(14.5, size), sc(6.5, size).max(3), rim);
    fill_circle(surf, x + sc(23.5, size), y + sc(17.5, size), sc(4.5, size).max(2), rim);
    surf.fill_rect(x + sc(10.0, size), y + sc(17.0, size), sc(14.0, size), sc(6.0, size), rim);
    let ins = (size / 24).max(1);
    fill_circle(surf, x + sc(10.0, size), y + sc(18.0, size), (sc(5.0, size) - ins).max(1), col);
    fill_circle(surf, x + sc(17.0, size), y + sc(14.5, size), (sc(6.5, size) - ins).max(2), col);
    fill_circle(surf, x + sc(23.5, size), y + sc(17.5, size), (sc(4.5, size) - ins).max(1), col);
    surf.fill_rect(
        x + sc(10.0, size),
        y + sc(17.0, size) + ins,
        sc(14.0, size),
        (sc(6.0, size) - 2 * ins).max(2),
        col,
    );
}

/// Yellow warning triangle with exclamation mark.
pub fn draw_warning_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32) {
    let top_y = y + sc(3.0, size);
    let bot_y = y + sc(28.0, size);
    let h = (bot_y - top_y).max(4);
    let cx = x + size / 2;
    let half_base = sc(14.0, size).max(4);
    let bdr = (size / 16).max(1);
    for dy in 0..h {
        let span = ((dy * half_base) / h).max(1);
        surf.fill_rect(cx - span, top_y + dy, span * 2, 1, (0x9a, 0x72, 0x00));
        if span > bdr && dy >= bdr && dy + bdr < h {
            surf.fill_rect(cx - (span - bdr), top_y + dy, (span - bdr) * 2, 1, (0xff, 0xcc, 0x00));
        }
    }
    let ex_w = sc(3.0, size).max(2);
    surf.fill_rect(cx - ex_w / 2, y + sc(11.0, size), ex_w, sc(9.0, size).max(3), (0x00, 0x00, 0x00));
    surf.fill_rect(cx - ex_w / 2, y + sc(22.5, size), ex_w, ex_w, (0x00, 0x00, 0x00));
}

/// Blue info circle with white 'i'.
pub fn draw_info_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32) {
    let cx = x + size / 2;
    let cy = y + size / 2;
    let r = sc(13.5, size).max(5);
    fill_circle(surf, cx, cy, r, (0x1e, 0x74, 0xd0));
    let w = sc(3.0, size).max(2);
    surf.fill_rect(cx - w / 2, y + sc(8.5, size), w, w, (0xff, 0xff, 0xff));
    surf.fill_rect(cx - w / 2, y + sc(14.0, size), w, sc(9.5, size).max(4), (0xff, 0xff, 0xff));
}

/// Red error circle with white 'X'.
pub fn draw_error_icon(surf: &mut ShmSurface, x: i32, y: i32, size: i32) {
    let cx = x + size / 2;
    let cy = y + size / 2;
    let r = sc(13.5, size).max(5);
    fill_circle(surf, cx, cy, r, (0xd7, 0x0f, 0x1f));
    let pad = sc(10.0, size).max(4);
    let stroke = sc(3.0, size).max(2);
    surf.draw_x_mark(x, y, size, size, pad, stroke, (0xff, 0xff, 0xff));
}

pub fn fill_circle(surf: &mut ShmSurface, cx: i32, cy: i32, r: i32, rgb: Rgb) {
    if r <= 0 {
        return;
    }
    let r2 = r * r;
    for dy in -r..=r {
        let dx_max = ((r2 - dy * dy).max(0) as f32).sqrt() as i32;
        surf.fill_rect(cx - dx_max, cy + dy, dx_max * 2 + 1, 1, rgb);
    }
}

pub fn stroke_circle(surf: &mut ShmSurface, cx: i32, cy: i32, r: i32, thick: i32, rgb: Rgb) {
    if r <= 0 {
        return;
    }
    let outer2 = r * r;
    let inner = (r - thick.max(1)).max(0);
    let inner2 = inner * inner;
    for dy in -r..=r {
        for dx in -r..=r {
            let d2 = dx * dx + dy * dy;
            if d2 <= outer2 && d2 >= inner2 {
                surf.fill_rect(cx + dx, cy + dy, 1, 1, rgb);
            }
        }
    }
}

#[cfg(test)]
mod contrast_tests {
    use super::*;

    /// Pitch-black, pure-white and mid-tone accents must never blend into the window.
    #[test]
    fn accent_stays_visible_and_readable() {
        for light in [false, true] {
            for acc in ["#000000", "#ffffff", "#202020", "#f0f0f0", "#ffff00", "#0078d7"] {
                let p = Palette::for_mode(if light { ThemeMode::Light } else { ThemeMode::Dark }, acc);
                let r = nfua_common_rs::theme::contrast_ratio_rgb(p.accent, p.dialog);
                assert!(r >= 3.5, "{acc} light={light}: {r:.2}");
                assert_eq!(p.on_accent, nfua_common_rs::theme::contrast_ink(p.accent), "{acc} light={light}");
            }
        }
    }
}
