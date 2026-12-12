//! Titanium Neon & Classic 0px Dark & Light colour palettes for `nfua-power-rs`.

use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::theme::{self, ThemeMode, ThemeSnapshot, ThemeTarget, UiStyle};
use nfua_ui::palette as neon_palette;

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub style: UiStyle,
    pub tok: ModernTokens,
    pub cp_bg: Rgb,
    pub cp_bar: Rgb,
    pub cp_bar_text: Rgb,
    pub cp_field_border: Rgb,
    pub cp_field_hover: Rgb,
    pub cp_menu_line: Rgb,
    pub cp_menu_hover: Rgb,
    pub cp_heading: Rgb,
    pub cp_link: Rgb,
    pub cp_dim: Rgb,
    pub cp_rule: Rgb,
    pub cp_glyph: Rgb,
    pub cp_glyph_off: Rgb,
    pub cp_side: Rgb,
    pub cp_side_line: Rgb,
    pub cp_warn: Rgb,
    pub cp_ok: Rgb,
    pub cp_text: Rgb,
    pub cp_text_disabled: Rgb,
    pub card: Rgb,
    pub card_hover: Rgb,
    pub card_active: Rgb,
    pub border_strong: Rgb,
    pub accent: Rgb,
    pub accent_ink: Rgb,
    pub accent_soft: Rgb,
    pub field_bg: Rgb,
    pub field_text: Rgb,
    pub field_border: Rgb,
    pub btn_bg: Rgb,
    pub btn_hover: Rgb,
    pub btn_border: Rgb,
    pub btn_text: Rgb,
    pub btn_disabled_text: Rgb,
    pub scroll_track: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_handle_hover: Rgb,
    pub scroll_handle_active: Rgb,
    pub radio_border: Rgb,
    pub radio_disabled_bg: Rgb,
}

fn ensure_on_both(fg: Rgb, bg1: Rgb, bg2: Rgb, ratio: f64) -> Rgb {
    let c = theme::ensure_visible_on_bg(fg, bg1, ratio);
    theme::ensure_visible_on_bg(c, bg2, ratio)
}

impl Palette {
    pub fn for_mode_style(light: bool, accent_hex: &str, style: UiStyle) -> Self {
        let tok = neon_palette::tokens(light, accent_hex);
        let s = neon_palette::surfaces_for_tokens(&tok);
        let accent = tok.accent;
        let accent_ink = tok.accent_ink;
        let accent_soft = tok.accent_soft;

        let card = s.surface;
        let card_hover = s.hover;
        let card_active = mix_rgb(card, accent, if light { 0.08 } else { 0.14 });

        let cp_heading = ensure_on_both(
            if light {
                mix_rgb(s.text, (0x18, 0x3f, 0x99), 0.35)
            } else {
                s.text
            },
            s.base,
            card,
            7.0,
        );
        let cp_link_raw = if light {
            (0x0f, 0x56, 0xb3)
        } else {
            (0x5c, 0xc8, 0xff)
        };
        let cp_link = ensure_on_both(
            theme::ensure_visible_on_bg(cp_link_raw, s.sidebar, 4.5),
            s.base,
            card,
            4.5,
        );
        let cp_dim = ensure_on_both(s.muted, s.base, card, 4.5);
        let cp_warn = ensure_on_both(
            if light {
                (0xc5, 0x0f, 0x1f)
            } else {
                (0xff, 0x80, 0x80)
            },
            s.base,
            card,
            4.5,
        );
        let cp_ok = ensure_on_both(
            if light {
                (0x12, 0x76, 0x35)
            } else {
                (0x50, 0xe0, 0x84)
            },
            s.base,
            card,
            4.5,
        );
        let cp_text_disabled = ensure_on_both(
            mix_rgb(s.muted, s.base, 0.35),
            s.base,
            card,
            3.2,
        );
        let btn_bg = s.header;
        let btn_disabled_text =
            theme::ensure_visible_on_bg(mix_rgb(s.muted, btn_bg, 0.35), btn_bg, 3.2);

        Self {
            light,
            style,
            tok,
            cp_bg: s.base,
            cp_bar: s.header,
            cp_bar_text: s.text,
            cp_field_border: s.border,
            cp_field_hover: s.border_strong,
            cp_menu_line: s.border,
            cp_menu_hover: s.hover,
            cp_heading,
            cp_link,
            cp_dim,
            cp_rule: s.border,
            cp_glyph: s.text,
            cp_glyph_off: cp_text_disabled,
            cp_side: s.sidebar,
            cp_side_line: s.border,
            cp_warn,
            cp_ok,
            cp_text: s.text,
            cp_text_disabled,
            card,
            card_hover,
            card_active,
            border_strong: s.border_strong,
            accent,
            accent_ink,
            accent_soft,
            field_bg: if light { card } else { s.sidebar },
            field_text: s.text,
            field_border: s.border,
            btn_bg,
            btn_hover: s.hover,
            btn_border: s.border,
            btn_text: s.text,
            btn_disabled_text,
            scroll_track: s.base,
            scroll_handle: s.border,
            scroll_handle_hover: s.border_strong,
            scroll_handle_active: s.muted,
            radio_border: s.muted,
            radio_disabled_bg: s.sidebar,
        }
    }

    pub fn resolve(pin: &str, cli_override: Option<bool>) -> Self {
        Self::resolve_with_style(pin, cli_override, None)
    }

    pub fn resolve_with_style(
        pin: &str,
        cli_override: Option<bool>,
        style_override: Option<UiStyle>,
    ) -> Self {
        let snap = theme::current_theme();
        Self::from_snapshot(pin, cli_override, style_override, &snap)
    }

    pub fn from_snapshot(
        pin: &str,
        cli_override: Option<bool>,
        style_override: Option<UiStyle>,
        snap: &ThemeSnapshot,
    ) -> Self {
        let light = if let Some(forced) = cli_override {
            forced
        } else {
            match pin {
                "light" => true,
                "dark" => false,
                _ => snap.mode(ThemeTarget::Apps) == ThemeMode::Light,
            }
        };
        let style = style_override.unwrap_or_else(|| theme::effective_ui_style("power"));
        Self::for_mode_style(light, &snap.accent, style)
    }

    /// Physical corner radius for a logical radius `lpx`: `0` in Classic (`0px` sharp),
    /// scaled and clamped in Modern.
    pub fn radius(&self, lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
        if self.style.is_modern() {
            ModernTokens::radius_px(lpx, w, h, scale)
        } else {
            0
        }
    }

    /// Physical corner radius for capsule pills: `0` in Classic, smooth pill in Modern.
    pub fn pill_radius(&self, w: i32, h: i32, scale: f32) -> i32 {
        self.radius(self.tok.r_pill, w, h, scale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nfua_common_rs::theme::contrast_ratio_rgb;

    #[test]
    fn text_roles_stay_legible_in_dark_and_light() {
        // Body text, links, headings, warnings and menu text: WCAG AA (4.5:1); disabled text
        // must still be readable (3:1) on its own background, in both themes and any accent.
        for light in [false, true] {
            for accent in ["#0078d7", "#ffff00", "#101010", "not-a-colour", ""] {
                let p = Palette::for_mode_style(light, accent, UiStyle::Modern);
                let aa = [
                    ("text", p.cp_text, p.cp_bg),
                    ("card text", p.cp_text, p.card),
                    ("bar", p.cp_bar_text, p.cp_bar),
                    ("heading", p.cp_heading, p.cp_bg),
                    ("link", p.cp_link, p.cp_bg),
                    ("dim", p.cp_dim, p.cp_bg),
                    ("card dim", p.cp_dim, p.card),
                    ("warn", p.cp_warn, p.cp_bg),
                    ("ok", p.cp_ok, p.cp_bg),
                    ("menu hover", p.cp_text, p.cp_menu_hover),
                    ("field", p.field_text, p.field_bg),
                    ("button", p.btn_text, p.btn_bg),
                    ("button hover", p.btn_text, p.btn_hover),
                    ("side link", p.cp_link, p.cp_side),
                ];
                for (role, fg, bg) in aa {
                    let r = contrast_ratio_rgb(fg, bg);
                    assert!(r >= 4.5, "light={light} accent={accent:?} {role}: {r:.2}");
                }
                for (role, fg, bg) in [
                    ("disabled", p.cp_text_disabled, p.cp_bg),
                    ("btn disabled", p.btn_disabled_text, p.btn_bg),
                    ("accent", p.accent, p.cp_bg),
                    ("accent on card", p.accent, p.card),
                    ("accent ink", p.accent_ink, p.accent),
                ] {
                    let r = contrast_ratio_rgb(fg, bg);
                    assert!(r >= 3.0, "light={light} accent={accent:?} {role}: {r:.2}");
                }
            }
        }
    }

    #[test]
    fn corner_style_returns_zero_for_classic_and_rounded_for_modern() {
        let c = Palette::for_mode_style(false, "#0078d7", UiStyle::Classic);
        let m = Palette::for_mode_style(false, "#0078d7", UiStyle::Modern);
        assert_eq!(c.radius(12, 300, 120, 2.0), 0);
        assert_eq!(c.pill_radius(120, 32, 2.0), 0);
        assert_eq!(m.radius(12, 300, 120, 2.0), 24);
        assert_eq!(m.pill_radius(120, 32, 2.0), 16);
    }
}
