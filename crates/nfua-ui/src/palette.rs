//! Canonical Modern (Titanium Neon) palette.
//!
//! Dark: deep navy-slate base `#0b1018`, elevated surface `#101826`, header `#141f30`,
//! hover `#162235`, hairline border `#24354d`, primary text `#eef4ff`, secondary `#8ea3c2`.
//! Light: base `#f2f6fc`, elevated card `#ffffff`, hover `#e5edf8`, hairline `#c5d4e8`.
//!
//! [`tokens_for`] returns a full `ModernTokens` with these surfaces so every app that
//! already speaks `ModernTokens` gets the same look by changing one constructor call.
//! The other built-in dark palettes (OLED Obsidian, Midnight Cobalt, …) pass through
//! unchanged, and the user's `modern_colors` overrides in `theme.json` still win.

use nfua_common_rs::modern_ui::{self, mix_rgb, ModernPaletteId, ModernTokens};
use nfua_common_rs::theme::{self, ThemeMode, ThemeTarget};

pub type Rgb = (u8, u8, u8);

/// The Titanium Neon surface ladder for one mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeonSurfaces {
    /// Window / canvas background.
    pub base: Rgb,
    /// Navigation rails and side panes (between base and surface).
    pub sidebar: Rgb,
    /// Elevated surface: cards, tables, panels, menus, flyout bodies.
    pub surface: Rgb,
    /// Header strips, tab bars, secondary cards.
    pub header: Rgb,
    /// Hover fill for rows, pills and buttons.
    pub hover: Rgb,
    /// Hover fill for table rows (a hair bluer than `hover`).
    pub row_hover: Rgb,
    /// Alternating table row tint.
    pub row_alt: Rgb,
    /// Crisp 1 px hairline border / divider.
    pub border: Rgb,
    /// Stronger border: focused inputs (non-accent), scroll thumbs, separators on cards.
    pub border_strong: Rgb,
    /// Primary text.
    pub text: Rgb,
    /// Secondary text.
    pub muted: Rgb,
}

/// Dark Titanium Neon.
pub const DARK: NeonSurfaces = NeonSurfaces {
    base: (0x0b, 0x10, 0x18),
    sidebar: (0x0e, 0x14, 0x1f),
    surface: (0x10, 0x18, 0x26),
    header: (0x14, 0x1f, 0x30),
    hover: (0x16, 0x22, 0x35),
    row_hover: (0x16, 0x23, 0x38),
    row_alt: (0x0e, 0x15, 0x21),
    border: (0x24, 0x35, 0x4d),
    border_strong: (0x3a, 0x51, 0x70),
    text: (0xee, 0xf4, 0xff),
    muted: (0x8e, 0xa3, 0xc2),
};

/// Light Titanium Neon.
pub const LIGHT: NeonSurfaces = NeonSurfaces {
    base: (0xf2, 0xf6, 0xfc),
    sidebar: (0xea, 0xf0, 0xf8),
    surface: (0xff, 0xff, 0xff),
    header: (0xf6, 0xf9, 0xfd),
    hover: (0xe5, 0xed, 0xf8),
    row_hover: (0xe5, 0xed, 0xf8),
    row_alt: (0xf7, 0xfa, 0xfe),
    border: (0xc5, 0xd4, 0xe8),
    border_strong: (0xa3, 0xb8, 0xd4),
    text: (0x10, 0x18, 0x28),
    muted: (0x4f, 0x60, 0x7a),
};

/// Surfaces for a light / dark flag.
pub const fn surfaces(is_light: bool) -> NeonSurfaces {
    if is_light {
        LIGHT
    } else {
        DARK
    }
}

/// Lift `raw` accent until it reads on both the card and the canvas.
pub fn legible_accent(raw: Rgb, card: Rgb, canvas: Rgb) -> Rgb {
    let mut acc = theme::ensure_visible_on_bg(raw, card, 3.5);
    if theme::contrast_ratio_rgb(acc, canvas) < 3.5 {
        acc = theme::ensure_visible_on_bg(acc, canvas, 3.5);
    }
    acc
}

/// Build `ModernTokens` for `palette`, mode and `#rrggbb` accent without reading `theme.json`.
///
/// Titanium Neon (dark) and every Light palette use the canonical [`NeonSurfaces`];
/// the other dark palettes are returned exactly as `nfua-common-rs` defines them.
pub fn tokens_for(palette: ModernPaletteId, is_light: bool, accent_hex: &str) -> ModernTokens {
    let mut tok = ModernTokens::for_palette(palette, is_light, accent_hex);
    if !is_light && palette != ModernPaletteId::TitaniumNeon {
        return tok;
    }
    let s = surfaces(is_light);
    tok.canvas = s.base;
    tok.sidebar = s.sidebar;
    tok.card = s.surface;
    tok.card2 = s.header;
    tok.hover = s.hover;
    tok.border = s.border;
    tok.border_strong = s.border_strong;
    tok.text = s.text;
    tok.muted = s.muted;
    tok.key_num = if is_light { s.surface } else { s.header };
    tok.key_op = if is_light { s.sidebar } else { s.surface };
    let raw = theme::hex_to_rgb(accent_hex).unwrap_or((56, 152, 255));
    tok.accent = legible_accent(raw, s.surface, s.base);
    tok.accent_ink = theme::contrast_ink(tok.accent);
    tok.accent_soft = mix_rgb(s.surface, tok.accent, if is_light { 0.14 } else { 0.24 });
    tok
}

/// Build tokens for a mode + accent, honouring the user's `modern_palette` and
/// `modern_colors` choices in `theme.json`.
pub fn tokens(is_light: bool, accent_hex: &str) -> ModernTokens {
    let mut tok = tokens_for(modern_ui::current_palette_id(), is_light, accent_hex);
    let overrides = modern_ui::current_custom_colors();
    if !overrides.is_empty() {
        tok.apply_overrides(&overrides);
    }
    tok
}

/// Tokens from the live `theme.json` for `target` (`Apps` windows or `Shell` flyouts).
pub fn current_tokens(target: ThemeTarget) -> ModernTokens {
    let snap = theme::current_theme();
    tokens(snap.mode(target) == ThemeMode::Light, &snap.accent)
}

/// Neon surfaces matching `tok` (for apps that need the extra row / header slots).
/// Falls back to deriving them from `tok` when a non-Titanium dark palette is active.
pub fn surfaces_for_tokens(tok: &ModernTokens) -> NeonSurfaces {
    let canon = surfaces(tok.is_light);
    if tok.canvas == canon.base && tok.card == canon.surface {
        return canon;
    }
    NeonSurfaces {
        base: tok.canvas,
        sidebar: tok.sidebar,
        surface: tok.card,
        header: tok.card2,
        hover: tok.hover,
        row_hover: tok.hover,
        row_alt: mix_rgb(tok.card, tok.canvas, 0.5),
        border: tok.border,
        border_strong: tok.border_strong,
        text: tok.text,
        muted: tok.muted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_titanium_neon_matches_spec() {
        let t = tokens_for(ModernPaletteId::TitaniumNeon, false, "#0078d7");
        assert_eq!(t.canvas, (0x0b, 0x10, 0x18));
        assert_eq!(t.card, (0x10, 0x18, 0x26));
        assert_eq!(t.card2, (0x14, 0x1f, 0x30));
        assert_eq!(t.hover, (0x16, 0x22, 0x35));
        assert_eq!(t.border, (0x24, 0x35, 0x4d));
        assert_eq!(t.text, (0xee, 0xf4, 0xff));
        assert_eq!(t.muted, (0x8e, 0xa3, 0xc2));
        assert!(!t.is_light);
    }

    #[test]
    fn light_titanium_neon_matches_spec() {
        let t = tokens_for(ModernPaletteId::TitaniumNeon, true, "#0078d7");
        assert_eq!(t.canvas, (0xf2, 0xf6, 0xfc));
        assert_eq!(t.card, (0xff, 0xff, 0xff));
        assert_eq!(t.hover, (0xe5, 0xed, 0xf8));
        assert_eq!(t.border, (0xc5, 0xd4, 0xe8));
        assert!(t.is_light);
    }

    #[test]
    fn no_flat_warm_grey_in_modern() {
        for light in [false, true] {
            let s = surfaces(light);
            for c in [s.base, s.sidebar, s.surface, s.header, s.hover, s.row_hover, s.border] {
                if c == (0xff, 0xff, 0xff) {
                    continue; // Light elevated card is pure white by design.
                }
                // Titanium Neon surfaces are blue-tinted: blue channel above red.
                assert!(c.2 > c.0, "surface {c:?} is a neutral grey");
            }
        }
    }

    #[test]
    fn other_dark_palettes_pass_through() {
        let ours = tokens_for(ModernPaletteId::OledObsidian, false, "#0078d7");
        let theirs = ModernTokens::for_palette(ModernPaletteId::OledObsidian, false, "#0078d7");
        assert_eq!(ours, theirs);
    }

    #[test]
    fn text_and_accent_are_legible() {
        for light in [false, true] {
            for acc in ["#0078d7", "#000000", "#ffffff", "#ffd400"] {
                let t = tokens_for(ModernPaletteId::TitaniumNeon, light, acc);
                assert!(theme::contrast_ratio_rgb(t.text, t.card) >= 7.0);
                assert!(theme::contrast_ratio_rgb(t.muted, t.card) >= 4.5);
                assert!(theme::contrast_ratio_rgb(t.accent, t.card) >= 3.4, "{acc} light={light}");
                assert!(theme::contrast_ratio_rgb(t.accent_ink, t.accent) >= 3.0);
            }
        }
    }

    #[test]
    fn surfaces_for_tokens_round_trips() {
        let t = tokens_for(ModernPaletteId::TitaniumNeon, false, "#0078d7");
        assert_eq!(surfaces_for_tokens(&t), DARK);
        let o = tokens_for(ModernPaletteId::CarbonPitch, false, "#0078d7");
        let s = surfaces_for_tokens(&o);
        assert_eq!(s.base, o.canvas);
        assert_eq!(s.surface, o.card);
    }

    #[test]
    fn light_custom_theme_overrides_and_polarity_guard() {
        let warm = nfua_common_rs::themes_gallery::find_theme("warm-cream").unwrap();
        let ov = warm.modern_colors_map();

        let mut light = tokens_for(ModernPaletteId::TitaniumNeon, true, warm.accent_hex);
        light.apply_overrides(&ov);
        assert_eq!(light.canvas, warm.surface_bg);
        assert_eq!(light.card, warm.card_bg);
        assert_eq!(light.text, warm.text_fg);
        assert!(theme::contrast_ratio_rgb(light.text, light.key_num) >= 4.5);
        assert!(theme::contrast_ratio_rgb(light.text, light.key_op) >= 4.5);

        let dark_base = tokens_for(ModernPaletteId::TitaniumNeon, false, warm.accent_hex);
        let mut dark = dark_base;
        dark.apply_overrides(&ov);
        assert_eq!(dark.canvas, dark_base.canvas);
        assert_eq!(dark.card, dark_base.card);
        assert_eq!(dark.text, dark_base.text);
        assert_eq!(dark.key_num, dark_base.key_num);
        assert_eq!(dark.key_op, dark_base.key_op);
    }
}
