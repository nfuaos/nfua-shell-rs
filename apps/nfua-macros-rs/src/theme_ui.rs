//! Official NFUA OS **C6 — Titanium Neon** (Code C Plush Shapes) Dark & Light UI palettes
//! for `nfua-macros-rs`, built on `nfua_common_rs::modern_ui::{ModernTokens, mix_rgb}`.

use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct Palette {
    pub light: bool,
    pub tok: ModernTokens,
    pub window: Rgb,
    pub bar: Rgb,
    pub pane: Rgb,
    pub alt_row: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_faint: Rgb,
    pub text_disabled: Rgb,
    pub hover: Rgb,
    pub hover_list: Rgb,
    pub selected: Rgb,
    pub selected_text: Rgb,
    pub pressed: Rgb,
    pub border: Rgb,
    pub line: Rgb,
    pub accent: Rgb,
    pub accent_hover: Rgb,
    pub accent_pressed: Rgb,
    pub accent_text: Rgb,
    pub accent_text_bg: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_border: Rgb,
    pub button_border_hover: Rgb,
    pub button_border_disabled: Rgb,
    pub danger_hover: Rgb,
    pub field: Rgb,
    pub field_border: Rgb,
    pub field_border_hover: Rgb,
    pub field_border_focus: Rgb,
    pub field_text: Rgb,
    pub box_border: Rgb,
    pub box_bg: Rgb,
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
    pub ok: Rgb,
    pub warn: Rgb,
    pub conflict: Rgb,
    pub paused: Rgb,
    pub idle: Rgb,
    pub chip_bg: Rgb,
    pub chip_border: Rgb,
    pub pill_ok_bg: Rgb,
    pub pill_warn_bg: Rgb,
    pub pill_err_bg: Rgb,
    pub pill_snippet_bg: Rgb,
    pub pill_snippet_fg: Rgb,
    pub pill_macro_bg: Rgb,
    pub pill_macro_fg: Rgb,
}

pub fn resolve_mode(setting_choice: &str) -> ThemeMode {
    match setting_choice.trim().to_ascii_lowercase().as_str() {
        "dark" => ThemeMode::Dark,
        "light" => ThemeMode::Light,
        _ => theme::current_theme().mode(ThemeTarget::Apps),
    }
}

pub fn palette_for_tokens(tok: ModernTokens) -> Palette {
    let light = tok.is_light;
    let accent = tok.accent;
    let accent_hover = if light {
        mix_rgb(accent, (0, 0, 0), 0.12)
    } else {
        mix_rgb(accent, (255, 255, 255), 0.16)
    };
    let accent_pressed = if light {
        mix_rgb(accent, (0, 0, 0), 0.24)
    } else {
        mix_rgb(accent, (0, 0, 0), 0.18)
    };
    let danger_hover = if light {
        mix_rgb(tok.danger, (0, 0, 0), 0.12)
    } else {
        mix_rgb(tok.danger, (255, 255, 255), 0.14)
    };

    let ok = if light {
        mix_rgb(tok.success, (0, 0, 0), 0.26)
    } else {
        tok.success
    };
    let warn = if light {
        mix_rgb(tok.warning, (0, 0, 0), 0.28)
    } else {
        tok.warning
    };
    let conflict = if light {
        mix_rgb(tok.danger, (0, 0, 0), 0.10)
    } else {
        mix_rgb(tok.danger, (255, 255, 255), 0.14)
    };

    let alt_row = if light {
        tok.card2
    } else {
        mix_rgb(tok.card, tok.card2, 0.45)
    };
    let text_faint = mix_rgb(tok.muted, tok.card, if light { 0.28 } else { 0.36 });
    let text_disabled = mix_rgb(tok.muted, tok.card, if light { 0.38 } else { 0.46 });
    let field = if light { tok.card } else { tok.card2 };

    let pill_ok_bg = mix_rgb(tok.card, tok.success, if light { 0.13 } else { 0.20 });
    let pill_warn_bg = mix_rgb(tok.card, tok.warning, if light { 0.14 } else { 0.20 });
    let pill_err_bg = mix_rgb(tok.card, tok.danger, if light { 0.11 } else { 0.22 });
    let pill_snippet_bg = mix_rgb(tok.card, accent, if light { 0.13 } else { 0.20 });
    let pill_snippet_fg = if light {
        mix_rgb(accent, (0, 0, 0), 0.18)
    } else {
        mix_rgb(accent, (255, 255, 255), 0.22)
    };
    let macro_hue: Rgb = (168, 85, 247);
    let pill_macro_bg = mix_rgb(tok.card, macro_hue, if light { 0.12 } else { 0.22 });
    let pill_macro_fg = if light {
        (126, 34, 206)
    } else {
        (216, 180, 254)
    };

    Palette {
        light,
        tok,
        window: tok.canvas,
        bar: tok.sidebar,
        pane: tok.card,
        alt_row,
        text: tok.text,
        text_dim: tok.muted,
        text_faint,
        text_disabled,
        hover: tok.hover,
        hover_list: tok.hover,
        selected: tok.accent_soft,
        selected_text: tok.text,
        pressed: mix_rgb(tok.hover, accent, 0.24),
        border: tok.border_strong,
        line: tok.border,
        accent,
        accent_hover,
        accent_pressed,
        accent_text: tok.accent_ink,
        accent_text_bg: accent,
        button: tok.card2,
        button_hover: tok.hover,
        button_border: tok.border,
        button_border_hover: tok.border_strong,
        button_border_disabled: tok.border,
        danger_hover,
        field,
        field_border: tok.border_strong,
        field_border_hover: mix_rgb(tok.border_strong, tok.text, 0.22),
        field_border_focus: accent,
        field_text: tok.text,
        box_border: tok.border_strong,
        box_bg: field,
        scroll_track: tok.sidebar,
        scroll_handle: tok.border_strong,
        scroll_handle_hover: mix_rgb(tok.border_strong, tok.text, 0.25),
        ok,
        warn,
        conflict,
        paused: warn,
        idle: tok.muted,
        chip_bg: tok.card2,
        chip_border: tok.border_strong,
        pill_ok_bg,
        pill_warn_bg,
        pill_err_bg,
        pill_snippet_bg,
        pill_snippet_fg,
        pill_macro_bg,
        pill_macro_fg,
    }
}

pub fn palette_for(mode: ThemeMode) -> Palette {
    let snap = theme::current_theme();
    let tok = ModernTokens::from_mode_accent(mode == ThemeMode::Light, &snap.accent);
    palette_for_tokens(tok)
}
