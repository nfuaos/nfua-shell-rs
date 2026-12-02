//! Modern Audio Center colour palettes for `nfua-sound-rs` (Dark + Light themes).

use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot};

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    // Core surfaces
    pub canvas: Rgb,
    pub header: Rgb,
    pub card: Rgb,
    pub card_hover: Rgb,
    pub card_sel: Rgb,
    pub surface_alt: Rgb,
    // Borders & hairlines
    pub border: Rgb,
    pub border_strong: Rgb,
    pub line: Rgb,
    // Typography
    pub text: Rgb,
    pub text_muted: Rgb,
    pub text_disabled: Rgb,
    // Brand & semantic accents
    pub accent: Rgb,
    pub accent_hover: Rgb,
    pub accent_soft: Rgb,
    pub emerald: Rgb,
    pub emerald_bg: Rgb,
    pub emerald_border: Rgb,
    pub amber: Rgb,
    pub danger: Rgb,
    pub danger_bg: Rgb,
    pub danger_border: Rgb,
    // Interactive controls
    pub pill_bg: Rgb,
    pub pill_hover: Rgb,
    pub pill_pressed: Rgb,
    pub field: Rgb,
    pub field_border: Rgb,
    pub field_border_hover: Rgb,
    pub slider_track: Rgb,
    pub slider_thumb_ring: Rgb,
    pub vu_track: Rgb,
    // Scrollbars
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
}

fn blend_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 { ((x as f32) * (1.0 - t) + (y as f32) * t).round().clamp(0.0, 255.0) as u8 };
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

impl Palette {
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        let accent = theme::hex_to_rgb(accent_hex).unwrap_or((0x00, 0x78, 0xd7));

        if light {
            let accent_hover = blend_rgb(accent, (0x00, 0x00, 0x00), 0.12);
            let accent_soft = blend_rgb((0xff, 0xff, 0xff), accent, 0.12);
            Self {
                light: true,
                canvas: (0xf5, 0xf6, 0xf8),
                header: (0xff, 0xff, 0xff),
                card: (0xff, 0xff, 0xff),
                card_hover: (0xf9, 0xfa, 0xfc),
                card_sel: blend_rgb((0xff, 0xff, 0xff), accent, 0.08),
                surface_alt: (0xec, 0xef, 0xf4),
                border: (0xdf, 0xe3, 0xe8),
                border_strong: (0xc0, 0xc7, 0xd2),
                line: (0xe8, 0xeb, 0xf0),
                text: (0x11, 0x18, 0x27),
                text_muted: (0x5a, 0x63, 0x72),
                text_disabled: (0x99, 0xa2, 0xb0),
                accent,
                accent_hover,
                accent_soft,
                emerald: (0x15, 0x80, 0x3d),
                emerald_bg: (0xe6, 0xf7, 0xed),
                emerald_border: (0x9c, 0xdc, 0xb6),
                amber: (0xd9, 0x77, 0x06),
                danger: (0xdc, 0x26, 0x26),
                danger_bg: (0xfd, 0xec, 0xec),
                danger_border: (0xf4, 0xb6, 0xb6),
                pill_bg: (0xee, 0xf1, 0xf5),
                pill_hover: (0xe2, 0xe7, 0xee),
                pill_pressed: (0xd5, 0xdc, 0xe6),
                field: (0xff, 0xff, 0xff),
                field_border: (0xc8, 0xd0, 0xda),
                field_border_hover: (0x8c, 0x97, 0xa8),
                slider_track: (0xd8, 0xdd, 0xe5),
                slider_thumb_ring: (0xff, 0xff, 0xff),
                vu_track: (0xe6, 0xea, 0xf0),
                scroll_track: (0xf5, 0xf6, 0xf8),
                scroll_handle: (0xc5, 0xcc, 0xd6),
                scroll_handle_hover: (0x9a, 0xa3, 0xb0),
            }
        } else {
            let card = (0x12, 0x15, 0x1c);
            let accent_hover = blend_rgb(accent, (0xff, 0xff, 0xff), 0.14);
            let accent_soft = blend_rgb(card, accent, 0.22);
            Self {
                light: false,
                canvas: (0x06, 0x07, 0x09),
                header: (0x0c, 0x0e, 0x13),
                card,
                card_hover: (0x24, 0x2b, 0x3a),
                card_sel: blend_rgb(card, accent, 0.12),
                surface_alt: (0x0c, 0x0e, 0x13),
                border: (0x2c, 0x34, 0x45),
                border_strong: (0x4a, 0x57, 0x72),
                line: (0x2c, 0x34, 0x45),
                text: (0xff, 0xff, 0xff),
                text_muted: (0x8f, 0x9b, 0xb0),
                text_disabled: (0x5a, 0x65, 0x7a),
                accent,
                accent_hover,
                accent_soft,
                emerald: (0x22, 0xc5, 0x5e),
                emerald_bg: (0x0d, 0x26, 0x19),
                emerald_border: (0x1b, 0x4d, 0x32),
                amber: (0xf5, 0x9e, 0x0b),
                danger: (0xef, 0x44, 0x44),
                danger_bg: (0x2b, 0x11, 0x16),
                danger_border: (0x64, 0x22, 0x2a),
                pill_bg: (0x1b, 0x20, 0x2b),
                pill_hover: (0x24, 0x2b, 0x3a),
                pill_pressed: (0x2c, 0x34, 0x45),
                field: (0x0c, 0x0e, 0x13),
                field_border: (0x2c, 0x34, 0x45),
                field_border_hover: (0x4a, 0x57, 0x72),
                slider_track: (0x1b, 0x20, 0x2b),
                slider_thumb_ring: (0x06, 0x07, 0x09),
                vu_track: (0x1b, 0x20, 0x2b),
                scroll_track: (0x06, 0x07, 0x09),
                scroll_handle: (0x2c, 0x34, 0x45),
                scroll_handle_hover: (0x4a, 0x57, 0x72),
            }
        }
    }
}

pub fn resolve_light(theme_setting: &str, shell: &ThemeSnapshot) -> bool {
    match theme_setting.trim().to_ascii_lowercase().as_str() {
        "light" => true,
        "dark" => false,
        _ => shell.apps_mode == ThemeMode::Light,
    }
}
