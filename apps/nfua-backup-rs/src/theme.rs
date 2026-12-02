//! Modern dark & light colour palette for Backup and Restore (`nfua-backup-rs`),
//! synchronized with `nfua_common_rs::theme` accent & light/dark mode.

use nfua_common_rs::theme::{self as shell_theme, ThemeMode, ThemeTarget};

pub type Rgb = (u8, u8, u8);

/// Blend `a` toward `b` by `t` in `0.0..=1.0`.
pub fn mix_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    (
        (a.0 as f32 * inv + b.0 as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a.1 as f32 * inv + b.1 as f32 * t).round().clamp(0.0, 255.0) as u8,
        (a.2 as f32 * inv + b.2 as f32 * t).round().clamp(0.0, 255.0) as u8,
    )
}

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub window: Rgb,
    pub menubar: Rgb,
    pub nav: Rgb,
    pub nav_hover: Rgb,
    pub nav_sel: Rgb,
    pub nav_sel_border: Rgb,
    pub nav_sel_text: Rgb,
    pub heading: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_disabled: Rgb,
    pub warn: Rgb,
    pub danger_bg: Rgb,
    pub danger_border: Rgb,
    pub good: Rgb,
    pub good_bg: Rgb,
    pub good_border: Rgb,
    pub amber: Rgb,
    pub amber_bg: Rgb,
    pub amber_border: Rgb,
    pub box_bg: Rgb,
    pub card_elevated: Rgb,
    pub card_elevated_hover: Rgb,
    pub box_line: Rgb,
    pub chip_bg: Rgb,
    pub chip_border: Rgb,
    pub bar_bg: Rgb,
    #[allow(dead_code)]
    pub bar_fill: Rgb,
    pub hover: Rgb,
    pub hover_list: Rgb,
    pub selected: Rgb,
    pub pressed: Rgb,
    pub line: Rgb,
    pub accent: Rgb,
    pub accent_hover: Rgb,
    pub accent_pressed: Rgb,
    pub accent_bg: Rgb,
    pub accent_border: Rgb,
    #[allow(dead_code)]
    pub link: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_border: Rgb,
    pub button_border_hover: Rgb,
    pub button_border_disabled: Rgb,
    pub field: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub field_border_focus: Rgb,
    pub list: Rgb,
    pub list_border: Rgb,
    pub box_border: Rgb,
    pub box_ctrl_bg: Rgb,
    pub box_disabled: Rgb,
    pub box_disabled_bg: Rgb,
    pub toggle_off: Rgb,
    pub toggle_knob: Rgb,
    pub seg_track: Rgb,
    pub seg_active: Rgb,
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
    pub dialog_bg: Rgb,
    pub dialog_strip: Rgb,
    pub dialog_strip_line: Rgb,
}

impl Palette {
    pub fn dark(accent: Rgb) -> Self {
        // Official NFUA OS C6 — Titanium Neon palette
        let canvas = (0x06, 0x07, 0x09);
        let card = (0x12, 0x15, 0x1c);
        let list = (0x0c, 0x0e, 0x13);
        let accent = shell_theme::ensure_visible_on_bg(accent, card, 3.5);
        let nav_sel = mix_rgb(card, accent, 0.24);
        let nav_sel_text = shell_theme::contrast_ink(nav_sel);
        Self {
            light: false,
            window: canvas,
            menubar: (0x0c, 0x0e, 0x13),
            nav: (0x0c, 0x0e, 0x13),
            nav_hover: (0x1b, 0x20, 0x2b),
            nav_sel,
            nav_sel_border: (0x4a, 0x57, 0x72),
            nav_sel_text,
            heading: (0xff, 0xff, 0xff),
            text: (0xff, 0xff, 0xff),
            text_dim: (0x8f, 0x9b, 0xb0),
            text_disabled: (0x54, 0x5e, 0x72),
            warn: (0xef, 0x44, 0x44),
            danger_bg: (0x2c, 0x12, 0x17),
            danger_border: (0x72, 0x27, 0x33),
            good: (0x22, 0xc5, 0x5e),
            good_bg: (0x0e, 0x26, 0x1a),
            good_border: (0x1e, 0x56, 0x38),
            amber: (0xf5, 0x9e, 0x0b),
            amber_bg: (0x2b, 0x20, 0x0d),
            amber_border: (0x66, 0x48, 0x18),
            box_bg: card,
            card_elevated: (0x1b, 0x20, 0x2b),
            card_elevated_hover: (0x24, 0x2b, 0x3a),
            box_line: (0x2c, 0x34, 0x45),
            chip_bg: (0x1b, 0x20, 0x2b),
            chip_border: (0x4a, 0x57, 0x72),
            bar_bg: (0x1b, 0x20, 0x2b),
            bar_fill: (0x22, 0xc5, 0x5e),
            hover: (0x24, 0x2b, 0x3a),
            hover_list: (0x1b, 0x20, 0x2b),
            selected: mix_rgb(list, accent, 0.28),
            pressed: (0x2c, 0x34, 0x45),
            line: (0x2c, 0x34, 0x45),
            accent,
            accent_hover: mix_rgb(accent, (0xff, 0xff, 0xff), 0.14),
            accent_pressed: mix_rgb(accent, (0x00, 0x00, 0x00), 0.16),
            accent_bg: mix_rgb(card, accent, 0.24),
            accent_border: mix_rgb(card, accent, 0.50),
            link: mix_rgb(accent, (0xff, 0xff, 0xff), 0.35),
            button: (0x1b, 0x20, 0x2b),
            button_hover: (0x24, 0x2b, 0x3a),
            button_border: (0x4a, 0x57, 0x72),
            button_border_hover: (0x64, 0x74, 0x96),
            button_border_disabled: (0x24, 0x2b, 0x3a),
            field: (0x0c, 0x0e, 0x13),
            field_text: (0xff, 0xff, 0xff),
            field_border: (0x2c, 0x34, 0x45),
            field_border_focus: accent,
            list,
            list_border: (0x2c, 0x34, 0x45),
            box_border: (0x4a, 0x57, 0x72),
            box_ctrl_bg: (0x0c, 0x0e, 0x13),
            box_disabled: (0x36, 0x3e, 0x50),
            box_disabled_bg: (0x12, 0x15, 0x1c),
            toggle_off: (0x4a, 0x57, 0x72),
            toggle_knob: (0xff, 0xff, 0xff),
            seg_track: (0x0c, 0x0e, 0x13),
            seg_active: (0x1b, 0x20, 0x2b),
            scroll_track: canvas,
            scroll_handle: (0x2c, 0x34, 0x45),
            scroll_handle_hover: (0x4a, 0x57, 0x72),
            dialog_bg: (0x12, 0x15, 0x1c),
            dialog_strip: (0x0c, 0x0e, 0x13),
            dialog_strip_line: (0x2c, 0x34, 0x45),
        }
    }

    pub fn light(accent: Rgb) -> Self {
        let canvas = (0xf5, 0xf6, 0xf8);
        let card = (0xff, 0xff, 0xff);
        let list = (0xff, 0xff, 0xff);
        let accent = shell_theme::ensure_visible_on_bg(accent, card, 3.5);
        Self {
            light: true,
            window: canvas,
            menubar: (0xee, 0xf0, 0xf4),
            nav: (0xeb, 0xed, 0xf2),
            nav_hover: (0xe0, 0xe4, 0xec),
            nav_sel: (0xff, 0xff, 0xff),
            nav_sel_border: (0xd5, 0xda, 0xe3),
            nav_sel_text: (0x11, 0x18, 0x27),
            heading: (0x11, 0x18, 0x27),
            text: (0x1f, 0x29, 0x37),
            text_dim: (0x5a, 0x64, 0x74),
            text_disabled: (0x98, 0xa2, 0xb3),
            warn: (0xc8, 0x1e, 0x1e),
            danger_bg: (0xfd, 0xec, 0xec),
            danger_border: (0xf3, 0xbc, 0xbc),
            good: (0x15, 0x80, 0x3d),
            good_bg: (0xe9, 0xf7, 0xee),
            good_border: (0xa7, 0xdf, 0xba),
            amber: (0xb4, 0x53, 0x09),
            amber_bg: (0xfe, 0xf5, 0xe4),
            amber_border: (0xf2, 0xcc, 0x82),
            box_bg: card,
            card_elevated: (0xf8, 0xf9, 0xfb),
            card_elevated_hover: (0xf0, 0xf3, 0xf8),
            box_line: (0xdd, 0xe1, 0xe8),
            chip_bg: (0xee, 0xf1, 0xf6),
            chip_border: (0xd7, 0xdc, 0xe5),
            bar_bg: (0xe5, 0xe7, 0xeb),
            bar_fill: (0x16, 0xa3, 0x4a),
            hover: (0xe2, 0xe7, 0xf0),
            hover_list: (0xf1, 0xf4, 0xf9),
            selected: mix_rgb(list, accent, 0.16),
            pressed: (0xd9, 0xe0, 0xec),
            line: (0xdd, 0xe1, 0xe8),
            accent,
            accent_hover: mix_rgb(accent, (0x00, 0x00, 0x00), 0.10),
            accent_pressed: mix_rgb(accent, (0x00, 0x00, 0x00), 0.22),
            accent_bg: mix_rgb(card, accent, 0.12),
            accent_border: mix_rgb(card, accent, 0.35),
            link: accent,
            button: (0xf3, 0xf4, 0xf6),
            button_hover: (0xe7, 0xea, 0xf0),
            button_border: (0xcf, 0xd5, 0xdf),
            button_border_hover: (0x9e, 0xa7, 0xb8),
            button_border_disabled: (0xe1, 0xe5, 0xec),
            field: (0xff, 0xff, 0xff),
            field_text: (0x11, 0x18, 0x27),
            field_border: (0xcf, 0xd5, 0xdf),
            field_border_focus: accent,
            list,
            list_border: (0xdd, 0xe1, 0xe8),
            box_border: (0x98, 0xa2, 0xb3),
            box_ctrl_bg: (0xff, 0xff, 0xff),
            box_disabled: (0xcb, 0xd2, 0xdc),
            box_disabled_bg: (0xf1, 0xf3, 0xf6),
            toggle_off: (0xc6, 0xcc, 0xd6),
            toggle_knob: (0xff, 0xff, 0xff),
            seg_track: (0xeb, 0xee, 0xf4),
            seg_active: (0xff, 0xff, 0xff),
            scroll_track: canvas,
            scroll_handle: (0xc4, 0xca, 0xd4),
            scroll_handle_hover: (0x9c, 0xa4, 0xb2),
            dialog_bg: (0xf8, 0xf9, 0xfb),
            dialog_strip: (0xee, 0xf0, 0xf4),
            dialog_strip_line: (0xdd, 0xe1, 0xe8),
        }
    }
}

/// Resolve effective light/dark mode and accent from shell theme + app theme setting (`follow|light|dark`).
pub fn resolve_palette(setting: &str, force_override: Option<bool>) -> Palette {
    let snap = shell_theme::current_theme();
    let raw_accent = shell_theme::hex_to_rgb(&snap.accent).unwrap_or((0x00, 0x78, 0xd7));
    let is_light = match force_override {
        Some(l) => l,
        None => match setting {
            "light" => true,
            "dark" => false,
            _ => snap.mode(ThemeTarget::Apps) == ThemeMode::Light,
        },
    };
    let bg = if is_light {
        (0xff, 0xff, 0xff)
    } else {
        (0x12, 0x15, 0x1c)
    };
    let accent = shell_theme::ensure_visible_on_bg(raw_accent, bg, 3.5);
    if is_light {
        Palette::light(accent)
    } else {
        Palette::dark(accent)
    }
}
