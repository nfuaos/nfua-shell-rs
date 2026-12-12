//! Exact 1:1 Dark & Light Classic palettes + Modern (`C6 — Titanium Neon`) tokens,
//! scale metrics, and real CC0 `app-run` / error icons matching `nfua-run/app.py`.

use nfua_common_rs::assets;
use nfua_common_rs::icon_loader::{self, IconPixmap};
use nfua_common_rs::modern_ui::ModernTokens;
use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot, UiStyle};

const APP_RUN_32: &[u8] = include_bytes!("../assets/app-run_32.png");
const APP_RUN_64: &[u8] = include_bytes!("../assets/app-run_64.png");
const APP_RUN_128: &[u8] = include_bytes!("../assets/app-run_128.png");

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub ui_style: UiStyle,
    pub tok: ModernTokens,
    pub body: Rgb,
    pub strip: Rgb,
    pub strip_line: Rgb,
    pub text: Rgb,
    pub text_disabled: Rgb,
    pub edit: Rgb,
    pub edit_border: Rgb,
    pub edit_hover: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_border: Rgb,
    pub button_hover_line: Rgb,
    pub button_border_disabled: Rgb,
    pub pressed: Rgb,
    pub focus_line: Rgb,
    pub accent: Rgb,
    pub accent_hover: Rgb,
    pub on_accent: Rgb,
    pub list: Rgb,
    pub list_border: Rgb,
    pub hover: Rgb,
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub critical: Rgb,
}

impl Palette {
    pub fn from_snapshot(snap: &ThemeSnapshot, ui_style: UiStyle) -> Self {
        let is_light = snap.apps_mode == ThemeMode::Light;
        let tok = ModernTokens::from_mode_accent(is_light, &snap.accent);
        Self::from_snapshot_with_tokens(snap, ui_style, tok)
    }

    pub fn from_snapshot_with_tokens(
        snap: &ThemeSnapshot,
        ui_style: UiStyle,
        tok: ModernTokens,
    ) -> Self {
        let dark = !tok.is_light;
        let body = if dark { (0x20, 0x20, 0x20) } else { (0xff, 0xff, 0xff) };
        let accent = theme::ensure_visible_on_bg(
            theme::hex_to_rgb(&snap.accent).unwrap_or((0x00, 0x78, 0xd7)),
            body,
            3.5,
        );
        let on_accent = theme::contrast_ink(accent);
        let accent_hover_hex = if snap.accent.eq_ignore_ascii_case("#0078d7") {
            "#1a8ae6".to_string()
        } else {
            theme::mix_hex(&snap.accent, "#ffffff", 0.14)
        };
        let accent_hover = theme::ensure_visible_on_bg(
            theme::hex_to_rgb(&accent_hover_hex).unwrap_or((0x1a, 0x8a, 0xe6)),
            body,
            3.5,
        );

        if dark {
            Self {
                ui_style,
                tok,
                body,
                strip: (0x2b, 0x2b, 0x2b),
                strip_line: (0x3a, 0x3a, 0x3a),
                text: (0xff, 0xff, 0xff),
                text_disabled: (0x6d, 0x6d, 0x6d),
                edit: (0x19, 0x19, 0x19),
                edit_border: (0x9b, 0x9b, 0x9b),
                edit_hover: (0xd6, 0xd6, 0xd6),
                button: (0x33, 0x33, 0x33),
                button_hover: (0x45, 0x45, 0x45),
                button_border: (0x9b, 0x9b, 0x9b),
                button_hover_line: (0xff, 0xff, 0xff),
                button_border_disabled: (0x55, 0x55, 0x55),
                pressed: (0x66, 0x66, 0x66),
                focus_line: (0xff, 0xff, 0xff),
                accent,
                accent_hover,
                on_accent,
                list: (0x2b, 0x2b, 0x2b),
                list_border: (0x76, 0x76, 0x76),
                hover: (0x41, 0x41, 0x41),
                scroll_track: (0x17, 0x17, 0x17),
                scroll_handle: (0x4d, 0x4d, 0x4d),
                critical: (0xe8, 0x11, 0x23),
            }
        } else {
            Self {
                ui_style,
                tok,
                body,
                strip: (0xf0, 0xf0, 0xf0),
                strip_line: (0xdf, 0xdf, 0xdf),
                text: (0x00, 0x00, 0x00),
                text_disabled: (0x6d, 0x6d, 0x6d),
                edit: (0xff, 0xff, 0xff),
                edit_border: (0x7a, 0x7a, 0x7a),
                edit_hover: (0x17, 0x17, 0x17),
                button: (0xe1, 0xe1, 0xe1),
                button_hover: (0xe5, 0xf1, 0xfb),
                button_border: (0xad, 0xad, 0xad),
                button_hover_line: (0x00, 0x78, 0xd7),
                button_border_disabled: (0xbf, 0xbf, 0xbf),
                pressed: (0xcc, 0xe4, 0xf7),
                focus_line: (0x00, 0x78, 0xd7),
                accent,
                accent_hover,
                on_accent,
                list: (0xff, 0xff, 0xff),
                list_border: (0x64, 0x64, 0x64),
                hover: (0x91, 0xc9, 0xf7),
                scroll_track: (0xf0, 0xf0, 0xf0),
                scroll_handle: (0xcd, 0xcd, 0xcd),
                critical: (0xe8, 0x11, 0x23),
            }
        }
    }

    pub fn from_mode(mode: ThemeMode, accent_hex: &str, ui_style: UiStyle) -> Self {
        let snap = ThemeSnapshot {
            apps_mode: mode,
            shell_mode: mode,
            accent: accent_hex.to_string(),
            font_smoothing: theme::font_smoothing(),
        };
        Self::from_snapshot(&snap, ui_style)
    }

    #[inline]
    pub fn is_modern(&self) -> bool {
        self.ui_style.is_modern()
    }

    #[inline]
    pub fn error_badge_color(&self) -> Rgb {
        if self.is_modern() {
            self.tok.danger
        } else {
            self.critical
        }
    }
}

/// Scale a logical pixel value to physical device pixels matching Python `scale.Metrics.px`.
#[inline]
pub fn px(logical: i32, scale: f32) -> i32 {
    if logical == 0 {
        return 0;
    }
    let v = ((logical as f32) * scale).round() as i32;
    if logical > 0 {
        v.max(1)
    } else {
        v.min(-1)
    }
}

/// Load the real `app-run` icon (`run.app` user slot override -> embedded exact CC0 PNG).
pub fn load_run_icon(target_px: u32) -> Option<IconPixmap> {
    if let Some(res) = assets::resolve_slot_png("run.app", target_px, false) {
        if let Some(pix) = icon_loader::decode_icon_file(&res.path, target_px) {
            return Some(pix);
        }
    }
    let bytes = if target_px <= 32 {
        APP_RUN_32
    } else if target_px <= 64 {
        APP_RUN_64
    } else {
        APP_RUN_128
    };
    icon_loader::decode_png_bytes(bytes, target_px)
}

/// Load `run.error` user slot override, else render crisp 4x4 SSAA red circle with white X
/// matching `app.py::error_icon_image(size)` 1:1.
pub fn load_error_icon(target_px: u32, critical: Rgb) -> IconPixmap {
    if let Some(res) = assets::resolve_slot_png("run.error", target_px, false) {
        if let Some(pix) = icon_loader::decode_icon_file(&res.path, target_px) {
            return pix;
        }
    }
    let sz = target_px.max(16);
    let mut rgba = vec![0u8; (sz as usize) * (sz as usize) * 4];
    let u = sz as f32 / 32.0;
    let cx = 16.0 * u;
    let cy = 16.0 * u;
    let radius = 15.0 * u;
    let half_stroke = 1.3 * u;
    let x_min = 11.0 * u;
    let x_max = 21.0 * u;

    // Distance to a segment with square caps matching Qt::SquareCap
    let in_cross = |px_f: f32, py_f: f32| -> bool {
        let diag1 = (px_f - py_f).abs() * std::f32::consts::FRAC_1_SQRT_2;
        let along1 = (px_f + py_f) * 0.5;
        if diag1 <= half_stroke && along1 >= x_min - half_stroke * 0.7 && along1 <= x_max + half_stroke * 0.7 {
            return true;
        }
        let diag2 = ((px_f + py_f) - 32.0 * u).abs() * std::f32::consts::FRAC_1_SQRT_2;
        let along2 = (px_f - py_f + 32.0 * u) * 0.5;
        diag2 <= half_stroke && along2 >= x_min - half_stroke * 0.7 && along2 <= x_max + half_stroke * 0.7
    };

    for y in 0..sz {
        for x in 0..sz {
            let mut acc_r = 0.0f32;
            let mut acc_g = 0.0f32;
            let mut acc_b = 0.0f32;
            let mut acc_a = 0.0f32;
            for sy in 0..4 {
                for sx in 0..4 {
                    let fx = x as f32 + (sx as f32 + 0.5) * 0.25;
                    let fy = y as f32 + (sy as f32 + 0.5) * 0.25;
                    let dx = fx - cx;
                    let dy = fy - cy;
                    if dx * dx + dy * dy <= radius * radius {
                        acc_a += 1.0;
                        if in_cross(fx, fy) {
                            acc_r += 255.0;
                            acc_g += 255.0;
                            acc_b += 255.0;
                        } else {
                            acc_r += critical.0 as f32;
                            acc_g += critical.1 as f32;
                            acc_b += critical.2 as f32;
                        }
                    }
                }
            }
            if acc_a > 0.0 {
                let idx = ((y as usize) * (sz as usize) + (x as usize)) * 4;
                rgba[idx] = (acc_r / acc_a).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = (acc_g / acc_a).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = (acc_b / acc_a).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = ((acc_a / 16.0) * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    IconPixmap {
        w: sz,
        h: sz,
        rgba,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ThemeEnvGuard(Option<std::ffi::OsString>);
    impl ThemeEnvGuard {
        fn isolate() -> Self {
            let prev = std::env::var_os("NFUA_SHELL_THEME_FILE");
            // SAFETY: unit test runs serially with unique nonexistent file path; restored on drop.
            unsafe {
                std::env::set_var(
                    "NFUA_SHELL_THEME_FILE",
                    format!("/tmp/nfua-run-test-nonexistent-theme-{}.json", std::process::id()),
                );
            }
            Self(prev)
        }
    }
    impl Drop for ThemeEnvGuard {
        fn drop(&mut self) {
            unsafe {
                match self.0.take() {
                    Some(v) => std::env::set_var("NFUA_SHELL_THEME_FILE", v),
                    None => std::env::remove_var("NFUA_SHELL_THEME_FILE"),
                }
            }
        }
    }

    #[test]
    fn test_dual_mode_palette_classic_and_modern_c6() {
        use nfua_common_rs::modern_ui::ModernPaletteId;
        let _guard = ThemeEnvGuard::isolate();
        let classic = Palette::from_mode(ThemeMode::Dark, "#0078d7", UiStyle::Classic);
        assert!(!classic.is_modern());
        assert_eq!(classic.body, (0x20, 0x20, 0x20));
        assert_eq!(classic.error_badge_color(), classic.critical);

        let snap_dark = ThemeSnapshot {
            apps_mode: ThemeMode::Dark,
            shell_mode: ThemeMode::Dark,
            accent: "#3898ff".to_string(),
            font_smoothing: theme::font_smoothing(),
        };
        let modern_dark = Palette::from_snapshot_with_tokens(
            &snap_dark,
            UiStyle::Modern,
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#3898ff"),
        );
        assert!(modern_dark.is_modern());
        assert_eq!(modern_dark.tok.canvas, (0x06, 0x07, 0x09));
        assert_eq!(modern_dark.tok.card, (0x12, 0x15, 0x1c));
        assert_eq!(modern_dark.tok.r_window, 14);
        assert_eq!(modern_dark.tok.r_card, 12);
        assert_eq!(modern_dark.tok.r_input, 10);
        assert_eq!(modern_dark.tok.r_pill, 999);
        assert_eq!(modern_dark.error_badge_color(), modern_dark.tok.danger);

        let snap_light = ThemeSnapshot {
            apps_mode: ThemeMode::Light,
            shell_mode: ThemeMode::Light,
            accent: "#0078d7".to_string(),
            font_smoothing: theme::font_smoothing(),
        };
        let modern_light = Palette::from_snapshot_with_tokens(
            &snap_light,
            UiStyle::Modern,
            ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, true, "#0078d7"),
        );
        assert!(modern_light.is_modern());
        assert_eq!(modern_light.tok.canvas, (0xf5, 0xf6, 0xf9));
        assert_eq!(modern_light.tok.card, (0xff, 0xff, 0xff));
    }
}
