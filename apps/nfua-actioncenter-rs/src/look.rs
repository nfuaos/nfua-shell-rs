//! Dark / Light / Accent palettes matching `nfua-actioncenter/look.py`
//! and taskbar geometry placement matching `nfua-actioncenter/taskbar_geom.py`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::config;
use nfua_common_rs::modern_ui::{ModernPaletteId, ModernTokens};
use nfua_common_rs::paths;
use nfua_common_rs::theme;
use serde_json::{Map, Value};

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
pub struct PanelLook {
    pub bg: Rgb,
    pub edge: Rgb,
    pub card: Rgb,
    pub card_hover: Rgb,
    pub card_down: Rgb,
    pub text: Rgb,
    pub dim: Rgb,
    pub link: Rgb,
    pub link_hover: Rgb,
    pub tile: Rgb,
    pub tile_hover: Rgb,
    pub tile_down: Rgb,
    pub accent: Rgb,
    pub accent_hover: Rgb,
    pub accent_down: Rgb,
    pub on_accent: Rgb,
    pub disabled: Rgb,
    pub btn: Rgb,
    pub btn_hover: Rgb,
    pub sb: Rgb,
    pub track: Rgb,
    pub url: Rgb,
    pub url_hover: Rgb,
    pub warn: Rgb,
    pub crit: Rgb,
    pub thumb_hot: Rgb,
    pub more: Rgb,
}

#[derive(Debug, Clone, Copy)]
pub struct ToastLook {
    pub bg: Rgb,
    pub bg_hover: Rgb,
    pub head: Rgb,
    pub edge: Rgb,
    pub accent: Rgb,
    pub accent_hover: Rgb,
    pub on_accent: Rgb,
    pub track: Rgb,
    pub text: Rgb,
    pub dim: Rgb,
    pub btn: Rgb,
    pub btn_hover: Rgb,
    pub close_hover: Rgb,
    pub close: Rgb,
    pub crit: Rgb,
}

pub fn parse_hex(hex: &str, fallback: Rgb) -> Rgb {
    let h = hex.trim().trim_start_matches('#');
    // `is_ascii` guards the byte slicing below: a 6-byte string with a multibyte
    // character (e.g. a corrupt `theme.json` accent) must fall back, never panic.
    if h.len() == 6 && h.is_ascii() {
        let r = u8::from_str_radix(&h[0..2], 16).unwrap_or(fallback.0);
        let g = u8::from_str_radix(&h[2..4], 16).unwrap_or(fallback.1);
        let b = u8::from_str_radix(&h[4..6], 16).unwrap_or(fallback.2);
        (r, g, b)
    } else {
        fallback
    }
}

fn shift_rgb(c: Rgb, delta: i16) -> Rgb {
    (
        (c.0 as i16 + delta).clamp(0, 255) as u8,
        (c.1 as i16 + delta).clamp(0, 255) as u8,
        (c.2 as i16 + delta).clamp(0, 255) as u8,
    )
}

pub fn panel_look(light: bool, accent_hex: &str) -> PanelLook {
    let default_acc = (0, 120, 215);
    let bg = if light {
        (0xe4, 0xe4, 0xe4)
    } else {
        (0x1f, 0x1f, 0x1f)
    };
    let accent = theme::ensure_visible_on_bg(parse_hex(accent_hex, default_acc), bg, 3.5);
    let on_accent = theme::contrast_ink(accent);
    let is_default = accent == default_acc;
    let accent_hover = if is_default {
        if light {
            (0, 108, 193)
        } else {
            (26, 136, 224)
        }
    } else if light {
        shift_rgb(accent, -14)
    } else {
        shift_rgb(accent, 18)
    };
    let accent_down = if is_default {
        if light {
            (0, 90, 158)
        } else {
            (0, 95, 168)
        }
    } else {
        shift_rgb(accent, -30)
    };

    if light {
        PanelLook {
            bg,
            edge: (0xa8, 0xa8, 0xa8),
            card: (0xf5, 0xf5, 0xf5),
            card_hover: (0xff, 0xff, 0xff),
            card_down: (0xd6, 0xd6, 0xd6),
            text: (0x00, 0x00, 0x00),
            dim: (0x4f, 0x4f, 0x4f),
            link: (0x00, 0x00, 0x00),
            link_hover: (0x40, 0x40, 0x40),
            tile: (0xcd, 0xcd, 0xcd),
            tile_hover: (0xbd, 0xbd, 0xbd),
            tile_down: (0xad, 0xad, 0xad),
            accent,
            accent_hover,
            accent_down,
            on_accent,
            disabled: (0x7a, 0x7a, 0x7a),
            btn: (0xcd, 0xcd, 0xcd),
            btn_hover: (0xbd, 0xbd, 0xbd),
            sb: (0x8a, 0x8a, 0x8a),
            track: (0x8a, 0x8a, 0x8a),
            url: (0x00, 0x5a, 0x9e),
            url_hover: (0x00, 0x3e, 0x73),
            warn: (0x7a, 0x49, 0x00),
            crit: (0xc4, 0x2b, 0x1c),
            thumb_hot: (0x1a, 0x1a, 0x1a),
            more: (0xeb, 0xeb, 0xeb),
        }
    } else {
        PanelLook {
            bg,
            edge: (0x3c, 0x3c, 0x3c),
            card: (0x2b, 0x2b, 0x2b),
            card_hover: (0x38, 0x38, 0x38),
            card_down: (0x44, 0x44, 0x44),
            text: (0xff, 0xff, 0xff),
            dim: (0xa8, 0xa8, 0xa8),
            link: (0xff, 0xff, 0xff),
            link_hover: (0xc8, 0xc8, 0xc8),
            tile: (0x3a, 0x3a, 0x3a),
            tile_hover: (0x4a, 0x4a, 0x4a),
            tile_down: (0x2e, 0x2e, 0x2e),
            accent,
            accent_hover,
            accent_down,
            on_accent,
            disabled: (0x7a, 0x7a, 0x7a),
            btn: (0x45, 0x45, 0x45),
            btn_hover: (0x5a, 0x5a, 0x5a),
            sb: (0x8a, 0x8a, 0x8a),
            track: (0x8a, 0x8a, 0x8a),
            url: (0x4c, 0xc2, 0xff),
            url_hover: (0x99, 0xeb, 0xff),
            warn: (0xff, 0xb9, 0x00),
            crit: (0xc4, 0x2b, 0x1c),
            thumb_hot: (0xf0, 0xf0, 0xf0),
            more: (0x25, 0x25, 0x25),
        }
    }
}

pub fn toast_look(light: bool, accent_hex: &str) -> ToastLook {
    let default_acc = (0, 120, 215);
    let bg = if light {
        (0xf2, 0xf2, 0xf2)
    } else {
        (0x24, 0x24, 0x24)
    };
    let accent = theme::ensure_visible_on_bg(parse_hex(accent_hex, default_acc), bg, 3.5);
    let on_accent = theme::contrast_ink(accent);
    let is_default = accent == default_acc;
    let accent_hover = if is_default {
        if light {
            (0, 108, 193)
        } else {
            (26, 136, 224)
        }
    } else if light {
        shift_rgb(accent, -14)
    } else {
        shift_rgb(accent, 18)
    };

    if light {
        ToastLook {
            bg,
            bg_hover: (0xff, 0xff, 0xff),
            head: (0xe0, 0xe0, 0xe0),
            edge: (0xa0, 0xa0, 0xa0),
            accent,
            accent_hover,
            on_accent,
            track: (0xcd, 0xcd, 0xcd),
            text: (0x00, 0x00, 0x00),
            dim: (0x4f, 0x4f, 0x4f),
            btn: (0xd4, 0xd4, 0xd4),
            btn_hover: (0xc2, 0xc2, 0xc2),
            close_hover: (0xcf, 0xcf, 0xcf),
            close: (0x50, 0x50, 0x50),
            crit: (0xc4, 0x2b, 0x1c),
        }
    } else {
        ToastLook {
            bg,
            bg_hover: (0x2d, 0x2d, 0x2d),
            head: (0x1b, 0x1b, 0x1b),
            edge: (0x50, 0x50, 0x50),
            accent,
            accent_hover,
            on_accent,
            track: (0x3a, 0x3a, 0x3a),
            text: (0xff, 0xff, 0xff),
            dim: (0xa8, 0xa8, 0xa8),
            btn: (0x3a, 0x3a, 0x3a),
            btn_hover: (0x4f, 0x4f, 0x4f),
            close_hover: (0x4f, 0x4f, 0x4f),
            close: (0x8a, 0x8a, 0x8a),
            crit: (0xc4, 0x2b, 0x1c),
        }
    }
}

/// Resolve Code C `ModernTokens` honoring BOTH dark and Cozy Warm / Soft Pastel
/// `modern_colors` overrides while preventing mismatched dark/light overrides from
/// bleeding across modes and keeping default Titanium Neon presets pixel-identical.
pub fn resolve_modern_tokens_with(
    palette: ModernPaletteId,
    is_light: bool,
    accent_hex: &str,
    overrides: &Map<String, Value>,
) -> ModernTokens {
    let mut tok = nfua_ui::palette::tokens_for(palette, is_light, accent_hex);
    tok.apply_overrides(overrides);
    tok
}

/// Resolve shell `ModernTokens` from an explicit `shell/theme.json` path.
pub fn resolve_shell_modern_tokens_from(
    theme_path: &Path,
    is_light: bool,
    accent_hex: &str,
) -> ModernTokens {
    let map = config::read(theme_path);
    let palette = map
        .get("modern_palette")
        .and_then(Value::as_str)
        .and_then(ModernPaletteId::from_str_opt)
        .unwrap_or(ModernPaletteId::TitaniumNeon);
    let overrides = map
        .get("modern_colors")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    resolve_modern_tokens_with(palette, is_light, accent_hex, &overrides)
}

/// Resolve live shell `ModernTokens` from the active `shell/theme.json`.
pub fn resolve_shell_modern_tokens(is_light: bool, accent_hex: &str) -> ModernTokens {
    resolve_shell_modern_tokens_from(&theme::theme_file(), is_light, accent_hex)
}

// ---------------------------------------------------------------------------
// Taskbar Geometry Contract (taskbar_geom.py)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TaskbarGeom {
    pub edge: String, // "bottom" | "top" | "left" | "right"
    /// Physical screen pixels `[x, y, w, h]` of the workarea.
    pub workarea: (i32, i32, i32, i32),
}

pub fn taskbar_geom_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_TASKBAR_GEOMETRY_FILE") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::runtime_dir().join("nfua").join("taskbar").join("geometry.json")
}

pub fn read_taskbar_geom() -> Option<TaskbarGeom> {
    let raw = fs::read_to_string(taskbar_geom_path()).ok()?;
    parse_taskbar_geom(&raw)
}

/// Parse the taskbar geometry contract; `None` for anything malformed.
pub fn parse_taskbar_geom(raw: &str) -> Option<TaskbarGeom> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    if v.get("version").and_then(|x| x.as_i64()) != Some(1) {
        return None;
    }
    let edge = v.get("edge").and_then(|x| x.as_str())?.to_string();
    if !matches!(edge.as_str(), "bottom" | "top" | "left" | "right") {
        return None;
    }
    let wa = v.get("workarea").and_then(|x| x.as_array())?;
    if wa.len() != 4 {
        return None;
    }
    // Bound to the X11 coordinate range so later `x + w - pw` math can never overflow.
    let coord = |i: usize| {
        wa[i]
            .as_i64()
            .filter(|n| (-32_768..=65_535).contains(n))
            .map(|n| n as i32)
    };
    let x = coord(0)?;
    let y = coord(1)?;
    let w = coord(2)?;
    let h = coord(3)?;
    if w <= 0 || h <= 0 {
        return None;
    }
    Some(TaskbarGeom {
        edge,
        workarea: (x, y, w, h),
    })
}

/// Physical screen workarea `(x, y, w, h)`.
pub fn workarea_phys(scr_w: i32, scr_h: i32, scale: f32) -> (i32, i32, i32, i32, String) {
    if let Some(g) = read_taskbar_geom() {
        return (g.workarea.0, g.workarea.1, g.workarea.2, g.workarea.3, g.edge);
    }
    let bar_h = (40.0 * scale).round() as i32;
    (0, 0, scr_w, (scr_h - bar_h).max(200), "bottom".into())
}

/// Logical outer inset margin (`8 lpx`) for the floating Modern Action Center drawer.
pub const MODERN_DRAWER_MARGIN: i32 = 8;

/// Physical panel rect `(x, y, w, h)`.
pub fn panel_rect_phys(scr_w: i32, scr_h: i32, width_logical: i32, scale: f32) -> (i32, i32, u32, u32) {
    let (wx, wy, ww, wh, _edge) = workarea_phys(scr_w, scr_h, scale);
    let pw = ((width_logical as f32) * scale).round() as i32;
    let pw = pw.clamp(200, ww.max(200));
    (wx + ww - pw, wy, pw as u32, wh.max(200) as u32)
}

/// Physical panel rect `(x, y, w, h)` supporting Classic (sharp docked) and Modern
/// (floating rounded drawer inset `8 lpx` from screen right & taskbar edges).
pub fn panel_rect_phys_styled(
    scr_w: i32,
    scr_h: i32,
    width_logical: i32,
    scale: f32,
    modern: bool,
) -> (i32, i32, u32, u32) {
    if !modern {
        return panel_rect_phys(scr_w, scr_h, width_logical, scale);
    }
    let (wx, wy, ww, wh, _edge) = workarea_phys(scr_w, scr_h, scale);
    let m = ((MODERN_DRAWER_MARGIN as f32) * scale).round() as i32;
    let max_w = (ww - 2 * m).max(200);
    let pw = (((width_logical as f32) * scale).round() as i32).clamp(200, max_w);
    let ph = (wh - 2 * m).max(200);
    let px = (wx + ww - m - pw).max(wx);
    let py = wy + m;
    (px, py, pw as u32, ph as u32)
}

/// Corner code (`"br"`, `"tr"`, `"bl"`, `"tl"`) for toast stacking.
pub fn resolve_toast_corner<'a>(setting: &'a str, bar_edge: &str) -> &'a str {
    match setting {
        "bottom-right" => "br",
        "top-right" => "tr",
        "bottom-left" => "bl",
        "top-left" => "tl",
        _ => match bar_edge {
            "top" => "tr",
            "left" => "bl",
            _ => "br",
        },
    }
}

/// Physical `(x, y)` positions for toasts (oldest first, newest nearest corner).
#[allow(clippy::too_many_arguments)]
pub fn toast_spots_phys(
    scr_w: i32,
    scr_h: i32,
    scale: f32,
    heights_phys: &[i32],
    width_phys: i32,
    margin_logical: i32,
    gap_logical: i32,
    corner_setting: &str,
) -> Vec<(i32, i32)> {
    let (wx, wy, ww, wh, edge) = workarea_phys(scr_w, scr_h, scale);
    let corner = resolve_toast_corner(corner_setting, &edge);
    let margin = ((margin_logical as f32) * scale).round() as i32;
    let gap = ((gap_logical as f32) * scale).round() as i32;
    let tx = if matches!(corner, "bl" | "tl") {
        wx + margin
    } else {
        wx + ww - margin - width_phys
    };
    let mut out = vec![(tx, wy); heights_phys.len()];
    if matches!(corner, "tr" | "tl") {
        let mut cy = wy + margin;
        for i in (0..heights_phys.len()).rev() {
            out[i] = (tx, cy);
            cy += heights_phys[i] + gap;
        }
    } else {
        let mut cy = wy + wh - margin;
        for i in (0..heights_phys.len()).rev() {
            cy -= heights_phys[i];
            out[i] = (tx, cy);
            cy -= gap;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hex_never_panics_on_multibyte_or_malformed_input() {
        let fb = (1, 2, 3);
        assert_eq!(parse_hex("#0078d7", fb), (0x00, 0x78, 0xd7));
        assert_eq!(parse_hex("  ff8000 ", fb), (0xff, 0x80, 0x00));
        // 6 bytes but contains a 2-byte char straddling the slice boundary.
        assert_eq!(parse_hex("aébcd", fb), fb);
        assert_eq!(parse_hex("#ґґґ", fb), fb);
        assert_eq!(parse_hex("", fb), fb);
        assert_eq!(parse_hex("#12345", fb), fb);
        // Non-hex ASCII keeps the fallback per channel.
        assert_eq!(parse_hex("zz8000", fb), (1, 0x80, 0x00));
    }

    #[test]
    fn taskbar_geom_rejects_corrupt_or_out_of_range_input() {
        let ok = parse_taskbar_geom(r#"{"version":1,"edge":"bottom","workarea":[0,0,3840,2080]}"#).unwrap();
        assert_eq!(ok.workarea, (0, 0, 3840, 2080));
        for bad in [
            "",
            "{",
            "[]",
            r#"{"version":2,"edge":"bottom","workarea":[0,0,10,10]}"#,
            r#"{"version":1,"edge":"middle","workarea":[0,0,10,10]}"#,
            r#"{"version":1,"edge":"top","workarea":[0,0,10]}"#,
            r#"{"version":1,"edge":"top","workarea":[0,0,0,10]}"#,
            r#"{"version":1,"edge":"top","workarea":[0,0,"a",10]}"#,
            r#"{"version":1,"edge":"top","workarea":[0,0,2147483647,10]}"#,
            r#"{"version":1,"edge":"top","workarea":[0,0,4294967396,10]}"#,
            r#"{"version":1,"edge":"top","workarea":[-9999999,0,100,10]}"#,
        ] {
            assert!(parse_taskbar_geom(bad).is_none(), "accepted {bad:?}");
        }
    }
}
