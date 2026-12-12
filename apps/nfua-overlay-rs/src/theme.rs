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

/// Ensure foreground `fg` meets WCAG AA (`>= 4.5:1`) against `bg`.
pub fn ensure_aa_fg(fg: Rgb, bg: Rgb) -> Rgb {
    theme::ensure_visible_on_bg(fg, bg, 4.5)
}

/// High-contrast secondary/muted label on `bg` (lifted above `>= 5.5:1` so thin strokes stay crisp).
#[cfg(test)]
pub fn muted_aa(tok: &ModernTokens, bg: Rgb) -> Rgb {
    let base = mix_rgb(tok.muted, tok.text, 0.35);
    theme::ensure_visible_on_bg(base, bg, 5.5)
}

/// Compute a solid pill `(bg, fg)` pair guaranteed to reach `>= 4.6:1` WCAG AA contrast.
pub fn solid_pill_pair(desired_bg: Rgb) -> (Rgb, Rgb) {
    let ink = theme::contrast_ink(desired_bg);
    if theme::contrast_ratio_rgb(ink, desired_bg) >= 4.6 {
        return (desired_bg, ink);
    }
    let toward = if ink == (255, 255, 255) {
        (0, 0, 0)
    } else {
        (255, 255, 255)
    };
    for step in 1..=20 {
        let cand = mix_rgb(desired_bg, toward, step as f32 / 20.0);
        if theme::contrast_ratio_rgb(ink, cand) >= 4.6 {
            return (cand, ink);
        }
    }
    (desired_bg, ink)
}
