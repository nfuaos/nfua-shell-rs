//! Official NFUA OS **C6 — Titanium Neon** (Code C Shapes) palette bridge built directly
//! on `nfua_common_rs::modern_ui::{ModernTokens, mix_rgb}` for Dark & Light modes.

use nfua_common_rs::modern_ui::{mix_rgb, ModernTokens};
use nfua_common_rs::theme::{self, ThemeTarget};

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone)]
pub struct Palette {
    pub light: bool,
    pub tok: ModernTokens,
    pub accent: Rgb,
    pub tile_rec: Rgb,
    pub tile_rec_border: Rgb,
    pub tile_open: Rgb,
    pub mic_on_bg: Rgb,
    pub mic_on_border: Rgb,
    pub mic_off_bg: Rgb,
    pub mic_off_border: Rgb,
    pub rec_badge_fg: Rgb,
    pub heading: Rgb,
    pub text_disabled: Rgb,
    pub hint: Rgb,
    pub warn: Rgb,
    pub good: Rgb,
}

pub fn hex(s: &str) -> Rgb {
    theme::hex_to_rgb(s).unwrap_or((0, 0, 0))
}

impl Palette {
    pub fn load_now() -> Self {
        let tok = ModernTokens::current(ThemeTarget::Apps);
        Self::from_tokens(tok)
    }

    pub fn from_tokens(tok: ModernTokens) -> Self {
        let light = tok.is_light;
        let tile_rec = mix_rgb(tok.card, tok.danger, if light { 0.14 } else { 0.28 });
        let tile_open = mix_rgb(tok.card, tok.accent, if light { 0.10 } else { 0.18 });
        let mic_on_bg = mix_rgb(tok.card, tok.success, if light { 0.13 } else { 0.20 });
        let mic_off_bg = mix_rgb(tok.card, tok.danger, if light { 0.13 } else { 0.22 });
        let rec_badge_fg = if light {
            mix_rgb(tok.danger, (0, 0, 0), 0.35)
        } else {
            (255, 255, 255)
        };
        let text_disabled = mix_rgb(tok.card, tok.muted, if light { 0.50 } else { 0.45 });

        Self {
            light,
            tok,
            accent: tok.accent,
            tile_rec,
            tile_rec_border: tok.danger,
            tile_open,
            mic_on_bg,
            mic_on_border: tok.success,
            mic_off_bg,
            mic_off_border: tok.danger,
            rec_badge_fg,
            heading: tok.text,
            text_disabled,
            hint: tok.muted,
            warn: tok.danger,
            good: tok.success,
        }
    }

    pub fn tone_colour(&self, tone: &str) -> Rgb {
        match tone {
            "rec" => self.tile_rec_border,
            "good" => self.good,
            "warn" => self.warn,
            "muted" => self.hint,
            _ => self.accent,
        }
    }
}
