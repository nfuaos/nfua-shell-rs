//! Official NFUA OS Modern Design Code (**C6 — Titanium Neon**, Code C Plush Shapes)
//! color palette for `nfua-cleanup-rs`, powered by
//! `nfua_common_rs::modern_ui::{ModernTokens, mix_rgb}` for Dark & Light modes.

use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::theme::{ThemeMode, ThemeSnapshot};

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
pub struct Palette {
    pub light: bool,
    pub tok: ModernTokens,
    pub dialog: Rgb,
    pub card: Rgb,
    pub card2: Rgb,
    pub card_hover: Rgb,
    pub card_disabled: Rgb,
    pub border: Rgb,
    pub border_strong: Rgb,
    pub text: Rgb,
    pub text_muted: Rgb,
    pub text_disabled: Rgb,
    pub accent: Rgb,
    pub accent_ink: Rgb,
    pub accent_hover: Rgb,
    pub accent_pressed: Rgb,
    pub accent_soft: Rgb,
    pub success: Rgb,
    pub success_soft: Rgb,
    pub warning: Rgb,
    pub warning_soft: Rgb,
    pub danger: Rgb,
    pub danger_hover: Rgb,
    pub danger_pressed: Rgb,
    pub danger_soft: Rgb,
    pub warn_text: Rgb,
    pub btn_bg: Rgb,
    pub btn_hover: Rgb,
    pub btn_pressed: Rgb,
    pub field: Rgb,
    pub scroll_track: Rgb,
    pub scroll_thumb: Rgb,
    pub scroll_thumb_hover: Rgb,
}

impl Palette {
    pub fn for_mode(light: bool, accent_hex: &str) -> Self {
        let tok = ModernTokens::from_mode_accent(light, accent_hex);
        let accent = tok.accent;
        let accent_ink = tok.accent_ink;

        let (accent_hover, accent_pressed) = if light {
            (
                mix_rgb(accent, (0, 0, 0), 0.12),
                mix_rgb(accent, (0, 0, 0), 0.22),
            )
        } else {
            (
                mix_rgb(accent, (255, 255, 255), 0.14),
                mix_rgb(accent, (0, 0, 0), 0.18),
            )
        };

        let (success, warning, danger, warn_text) = if light {
            (
                mix_rgb(tok.success, (0, 0, 0), 0.26),
                mix_rgb(tok.warning, (0, 0, 0), 0.34),
                mix_rgb(tok.danger, (0, 0, 0), 0.12),
                mix_rgb(tok.danger, (0, 0, 0), 0.20),
            )
        } else {
            (
                tok.success,
                tok.warning,
                tok.danger,
                mix_rgb(tok.danger, (255, 255, 255), 0.26),
            )
        };

        let (danger_hover, danger_pressed) = if light {
            (
                mix_rgb(danger, (0, 0, 0), 0.12),
                mix_rgb(danger, (0, 0, 0), 0.22),
            )
        } else {
            (
                mix_rgb(danger, (255, 255, 255), 0.14),
                mix_rgb(danger, (0, 0, 0), 0.18),
            )
        };

        let soft_t = if light { 0.13 } else { 0.20 };
        let success_soft = mix_rgb(tok.card, tok.success, soft_t);
        let warning_soft = mix_rgb(tok.card, tok.warning, soft_t);
        let danger_soft = mix_rgb(tok.card, tok.danger, if light { 0.11 } else { 0.22 });

        let text_disabled = mix_rgb(tok.muted, tok.card, if light { 0.42 } else { 0.38 });
        let btn_pressed = if light {
            mix_rgb(tok.hover, tok.border_strong, 0.45)
        } else {
            mix_rgb(tok.hover, tok.canvas, 0.28)
        };
        let scroll_thumb_hover = mix_rgb(tok.border_strong, tok.text, 0.28);

        Self {
            light,
            tok,
            dialog: tok.canvas,
            card: tok.card,
            card2: tok.card2,
            card_hover: tok.hover,
            card_disabled: tok.sidebar,
            border: tok.border,
            border_strong: tok.border_strong,
            text: tok.text,
            text_muted: tok.muted,
            text_disabled,
            accent,
            accent_ink,
            accent_hover,
            accent_pressed,
            accent_soft: tok.accent_soft,
            success,
            success_soft,
            warning,
            warning_soft,
            danger,
            danger_hover,
            danger_pressed,
            danger_soft,
            warn_text,
            btn_bg: tok.card2,
            btn_hover: tok.hover,
            btn_pressed,
            field: if light { tok.card } else { tok.card2 },
            scroll_track: tok.sidebar,
            scroll_thumb: tok.border_strong,
            scroll_thumb_hover,
        }
    }

    pub fn from_snapshot(snap: &ThemeSnapshot, override_mode: Option<&str>) -> Self {
        let light = match override_mode.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("light") => true,
            Some("dark") => false,
            _ => snap.apps_mode == ThemeMode::Light,
        };
        Self::for_mode(light, &snap.accent)
    }

    /// Harmonious semantic tint per cleanup category for icon wells and breakdown bar.
    pub fn category_color(&self, cid: &str) -> Rgb {
        match cid {
            "trash" => self.danger,
            s if s.starts_with("browser-") => self.accent,
            "apt" | "snaps" | "flatpak" | "kernels" => {
                if self.light {
                    (124, 58, 237)
                } else {
                    (168, 85, 247)
                }
            }
            "devcaches" | "shadercache" => {
                if self.light {
                    (13, 148, 136)
                } else {
                    (45, 212, 191)
                }
            }
            "thumbnails" => self.warning,
            "crash-user" | "crash-system" | "coredumps" => {
                if self.light {
                    (225, 29, 72)
                } else {
                    (251, 113, 133)
                }
            }
            _ => self.success,
        }
    }
}
