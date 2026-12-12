//! Official NFUA OS Unified Modern Design System (**C6 — Titanium Neon**, Code C Shapes).
//!
//! Single source of truth for colors, radii, spacing, and anti-aliased `ShmSurface`
//! drawing primitives shared across all modernized NFUA OS apps and shell menus
//! (Calculator, Studio, Backup, Personalization, Sound, Services, Task Scheduler,
//! Disk Management, Store, Sharing, Computer Management, Search, Action Center,
//! Flyouts, Context Menus).
//!
//! Iron Rule #1: Any NFUA 3x3 square-grid logo MUST ALWAYS use strict 90-degree sharp
//! corners (`rx = 0`), regardless of `UiStyle::Modern`.

use crate::config::{self, FileSig};
use crate::shm_surface::ShmSurface;
use crate::theme::{self, ThemeMode, ThemeTarget};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Mutex;

/// Built-in high-contrast dark palettes for NFUA OS Modern Design Code (Code C Shapes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModernPaletteId {
    TitaniumNeon,    // C6 (Official Default)
    OledObsidian,    // C1
    MidnightCobalt,  // C2
    CarbonPitch,     // C3
    VelvetAbyss,     // C4
    HighSepGraphite, // C5
}

impl ModernPaletteId {
    pub const ALL: [Self; 6] = [
        Self::TitaniumNeon,
        Self::OledObsidian,
        Self::MidnightCobalt,
        Self::CarbonPitch,
        Self::VelvetAbyss,
        Self::HighSepGraphite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TitaniumNeon => "titanium_neon",
            Self::OledObsidian => "oled_obsidian",
            Self::MidnightCobalt => "midnight_cobalt",
            Self::CarbonPitch => "carbon_pitch",
            Self::VelvetAbyss => "velvet_abyss",
            Self::HighSepGraphite => "high_sep_graphite",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::TitaniumNeon => "Titanium Neon",
            Self::OledObsidian => "OLED Obsidian",
            Self::MidnightCobalt => "Midnight Cobalt",
            Self::CarbonPitch => "Carbon Pitch",
            Self::VelvetAbyss => "Velvet Abyss",
            Self::HighSepGraphite => "High-Sep Graphite",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "titanium_neon" | "c6" | "titanium" => Some(Self::TitaniumNeon),
            "oled_obsidian" | "c1" | "obsidian" => Some(Self::OledObsidian),
            "midnight_cobalt" | "c2" | "cobalt" => Some(Self::MidnightCobalt),
            "carbon_pitch" | "c3" | "carbon" => Some(Self::CarbonPitch),
            "velvet_abyss" | "c4" | "velvet" => Some(Self::VelvetAbyss),
            "high_sep_graphite" | "c5" | "graphite" => Some(Self::HighSepGraphite),
            _ => None,
        }
    }
}

#[derive(Clone)]
struct CachedThemeJson {
    path: PathBuf,
    sig: Option<FileSig>,
    env_theme: Option<String>,
    env_accent: Option<String>,
    palette: ModernPaletteId,
    overrides: serde_json::Map<String, Value>,
    apps_tokens: ModernTokens,
    shell_tokens: ModernTokens,
}

static THEME_JSON_CACHE: Mutex<Option<CachedThemeJson>> = Mutex::new(None);

fn load_cached_theme_json() -> CachedThemeJson {
    let path = theme::theme_file();
    let sig = config::signature(&path);
    let env_theme = std::env::var("NFUA_SHELL_THEME").ok().filter(|s| !s.is_empty());
    let env_accent = std::env::var("NFUA_SHELL_ACCENT").ok().filter(|s| !s.is_empty());

    if let Ok(guard) = THEME_JSON_CACHE.lock() {
        if let Some(ref c) = *guard {
            if c.path == path
                && c.sig == sig
                && c.env_theme == env_theme
                && c.env_accent == env_accent
            {
                return c.clone();
            }
        }
    }

    let map = config::read(&path);
    let mut apps_mode = map
        .get("apps")
        .and_then(Value::as_str)
        .and_then(ThemeMode::from_str_opt)
        .unwrap_or(ThemeMode::Dark);
    let mut shell_mode = map
        .get("shell")
        .and_then(Value::as_str)
        .and_then(ThemeMode::from_str_opt)
        .unwrap_or(ThemeMode::Dark);
    let mut accent = map
        .get("accent")
        .and_then(Value::as_str)
        .and_then(theme::parse_hex)
        .unwrap_or_else(|| theme::DEFAULT_ACCENT.to_string());

    if let Some(ref pin) = env_theme {
        let (a, s) = match pin.split_once(':') {
            Some((a, s)) => (a, s),
            None => (pin.as_str(), pin.as_str()),
        };
        apps_mode = ThemeMode::from_str_opt(a).unwrap_or(ThemeMode::Dark);
        shell_mode = ThemeMode::from_str_opt(s).unwrap_or(ThemeMode::Dark);
    }
    if let Some(ref pin) = env_accent {
        if let Some(valid) = theme::parse_hex(pin) {
            accent = valid;
        }
    }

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

    let mut apps_tokens =
        ModernTokens::for_palette(palette, apps_mode == ThemeMode::Light, &accent);
    if !overrides.is_empty() {
        apps_tokens.apply_overrides(&overrides);
    }
    let mut shell_tokens =
        ModernTokens::for_palette(palette, shell_mode == ThemeMode::Light, &accent);
    if !overrides.is_empty() {
        shell_tokens.apply_overrides(&overrides);
    }

    let fresh = CachedThemeJson {
        path,
        sig,
        env_theme,
        env_accent,
        palette,
        overrides,
        apps_tokens,
        shell_tokens,
    };
    if let Ok(mut guard) = THEME_JSON_CACHE.lock() {
        *guard = Some(fresh.clone());
    }
    fresh
}

/// Read the active `modern_palette` id from `theme.json` (default: `TitaniumNeon`).
pub fn current_palette_id() -> ModernPaletteId {
    load_cached_theme_json().palette
}

/// Read custom per-slot `#rrggbb` color overrides (`modern_colors`) from `theme.json`.
pub fn current_custom_colors() -> serde_json::Map<String, Value> {
    load_cached_theme_json().overrides
}

/// Unified design tokens for **Code C — Soft Fluent**.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModernTokens {
    pub is_light: bool,
    // Surface ladder
    pub canvas: (u8, u8, u8),
    pub sidebar: (u8, u8, u8),
    pub card: (u8, u8, u8),
    pub card2: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub border: (u8, u8, u8),
    pub border_strong: (u8, u8, u8),
    // Ink
    pub text: (u8, u8, u8),
    pub muted: (u8, u8, u8),
    // Keypad / segmented tile surfaces
    pub key_num: (u8, u8, u8),
    pub key_op: (u8, u8, u8),
    // Accent (auto-lifted for dark legibility) & semantics
    pub accent: (u8, u8, u8),
    pub accent_ink: (u8, u8, u8),
    pub accent_soft: (u8, u8, u8),
    pub success: (u8, u8, u8),
    pub warning: (u8, u8, u8),
    pub danger: (u8, u8, u8),
    // Radii in logical px (Code C — Soft Fluent)
    pub r_window: i32,
    pub r_card: i32,
    pub r_input: i32,
    pub r_tile: i32,
    pub r_pill: i32,
    pub accent_bar_w: i32,
}

fn min_contrast_on(fg: (u8, u8, u8), bgs: &[(u8, u8, u8)]) -> f64 {
    bgs.iter()
        .map(|&bg| theme::contrast_ratio_rgb(fg, bg))
        .fold(f64::INFINITY, f64::min)
}

fn ensure_ink_on_surfaces(
    fg: (u8, u8, u8),
    bgs: &[(u8, u8, u8)],
    is_light: bool,
    min_ratio: f64,
    anchor: Option<(u8, u8, u8)>,
) -> (u8, u8, u8) {
    if min_contrast_on(fg, bgs) >= min_ratio {
        return fg;
    }
    if let Some(target) = anchor {
        for step in 1..=20 {
            let cand = mix_rgb(fg, target, step as f32 / 20.0);
            if min_contrast_on(cand, bgs) >= min_ratio {
                return cand;
            }
        }
        if min_contrast_on(target, bgs) >= min_contrast_on(fg, bgs) {
            return target;
        }
    }
    let primary = if is_light { (16, 18, 24) } else { (248, 250, 255) };
    for step in 1..=20 {
        let cand = mix_rgb(fg, primary, step as f32 / 20.0);
        if min_contrast_on(cand, bgs) >= min_ratio {
            return cand;
        }
    }
    if min_contrast_on(primary, bgs) >= min_ratio {
        return primary;
    }
    let white = (255, 255, 255);
    let black = (0, 0, 0);
    let best_ext = if min_contrast_on(white, bgs) >= min_contrast_on(black, bgs) {
        white
    } else {
        black
    };
    if min_contrast_on(best_ext, bgs) >= min_ratio {
        return best_ext;
    }
    (0u8..=255)
        .map(|v| (v, v, v))
        .max_by(|a, b| {
            min_contrast_on(*a, bgs)
                .partial_cmp(&min_contrast_on(*b, bgs))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(best_ext)
}

fn ensure_accent_on_surfaces(
    raw_acc: (u8, u8, u8),
    card: (u8, u8, u8),
    canvas: (u8, u8, u8),
    min_ratio: f64,
) -> (u8, u8, u8) {
    let mut acc = theme::ensure_visible_on_bg(raw_acc, card, min_ratio);
    if theme::contrast_ratio_rgb(acc, canvas) < min_ratio {
        acc = theme::ensure_visible_on_bg(acc, canvas, min_ratio);
    }
    if theme::contrast_ratio_rgb(acc, card) < min_ratio {
        let w_min = theme::contrast_ratio_rgb((255, 255, 255), card)
            .min(theme::contrast_ratio_rgb((255, 255, 255), canvas));
        let k_min = theme::contrast_ratio_rgb((0, 0, 0), card)
            .min(theme::contrast_ratio_rgb((0, 0, 0), canvas));
        acc = if w_min >= k_min {
            (255, 255, 255)
        } else {
            (0, 0, 0)
        };
    }
    acc
}

impl ModernTokens {
    /// Build tokens for a specific `ModernPaletteId`, light/dark mode, and `#rrggbb` accent
    /// (without reading `theme.json` custom overrides — ideal for Studio live previews & tests).
    pub fn for_palette(palette: ModernPaletteId, is_light: bool, accent_hex: &str) -> Self {
        let raw_acc = theme::hex_to_rgb(accent_hex).unwrap_or((56, 152, 255));

        if is_light {
            let canvas = (0xf5, 0xf6, 0xf9); // #f5f6f9
            let card = (0xff, 0xff, 0xff); // #ffffff
            let accent = ensure_accent_on_surfaces(raw_acc, card, canvas, 3.5);
            let accent_ink = theme::contrast_ink(accent);
            Self {
                is_light: true,
                canvas,
                sidebar: (0xef, 0xf1, 0xf6),       // #eff1f6
                card,
                card2: (0xf4, 0xf6, 0xfa),         // #f4f6fa
                hover: (0xeb, 0xef, 0xf5),         // #ebeff5
                border: (0xdf, 0xe3, 0xec),        // #dfe3ec
                border_strong: (0xc3, 0xca, 0xd8), // #c3cad8
                text: (0x17, 0x19, 0x23),          // #171923
                muted: (0x60, 0x67, 0x7a),         // #60677a
                key_num: (0xff, 0xff, 0xff),       // #ffffff
                key_op: (0xf1, 0xf3, 0xf8),        // #f1f3f8
                accent,
                accent_ink,
                accent_soft: mix_rgb(card, accent, 0.14),
                success: (22, 163, 74),
                warning: (217, 119, 6),
                danger: (220, 38, 38),
                r_window: 14,
                r_card: 12,
                r_input: 10,
                r_tile: 10,
                r_pill: 999,
                accent_bar_w: 4,
            }
        } else {
            let (canvas, sidebar, card, card2, hover, border, border_strong, text, muted, key_num, key_op) =
                match palette {
                    ModernPaletteId::TitaniumNeon => (
                        (0x06, 0x07, 0x09), (0x0c, 0x0e, 0x13), (0x12, 0x15, 0x1c), (0x1b, 0x20, 0x2b),
                        (0x24, 0x2b, 0x3a), (0x2c, 0x34, 0x45), (0x4a, 0x57, 0x72),
                        (0xff, 0xff, 0xff), (0x8f, 0x9b, 0xb0), (0x19, 0x1e, 0x28), (0x10, 0x13, 0x1a),
                    ),
                    ModernPaletteId::OledObsidian => (
                        (0x0b, 0x0c, 0x0f), (0x10, 0x12, 0x17), (0x15, 0x18, 0x1f), (0x1d, 0x21, 0x2b),
                        (0x25, 0x2a, 0x36), (0x27, 0x2c, 0x38), (0x3e, 0x46, 0x58),
                        (0xff, 0xff, 0xff), (0x8e, 0x96, 0xa8), (0x1c, 0x20, 0x2a), (0x13, 0x16, 0x1e),
                    ),
                    ModernPaletteId::MidnightCobalt => (
                        (0x08, 0x0b, 0x12), (0x0d, 0x12, 0x1d), (0x12, 0x18, 0x26), (0x1a, 0x22, 0x35),
                        (0x23, 0x2e, 0x46), (0x24, 0x30, 0x4a), (0x3b, 0x4e, 0x74),
                        (0xf8, 0xfa, 0xff), (0x88, 0x99, 0xb8), (0x19, 0x21, 0x33), (0x10, 0x16, 0x24),
                    ),
                    ModernPaletteId::CarbonPitch => (
                        (0x0a, 0x0a, 0x0c), (0x11, 0x11, 0x14), (0x17, 0x17, 0x1b), (0x20, 0x20, 0x26),
                        (0x2a, 0x2a, 0x32), (0x2b, 0x2b, 0x34), (0x44, 0x44, 0x52),
                        (0xff, 0xff, 0xff), (0x94, 0x94, 0xa3), (0x1f, 0x1f, 0x25), (0x15, 0x15, 0x19),
                    ),
                    ModernPaletteId::VelvetAbyss => (
                        (0x0c, 0x0a, 0x12), (0x12, 0x10, 0x1c), (0x18, 0x15, 0x25), (0x22, 0x1e, 0x33),
                        (0x2c, 0x27, 0x42), (0x2d, 0x28, 0x44), (0x49, 0x41, 0x6b),
                        (0xfb, 0xfa, 0xff), (0x98, 0x90, 0xb3), (0x20, 0x1c, 0x30), (0x15, 0x12, 0x21),
                    ),
                    ModernPaletteId::HighSepGraphite => (
                        (0x10, 0x12, 0x16), (0x15, 0x18, 0x1e), (0x1c, 0x20, 0x28), (0x25, 0x2b, 0x36),
                        (0x2f, 0x37, 0x45), (0x31, 0x39, 0x48), (0x4b, 0x57, 0x6d),
                        (0xff, 0xff, 0xff), (0x99, 0xa3, 0xb8), (0x24, 0x29, 0x34), (0x18, 0x1c, 0x24),
                    ),
                };
            let accent = ensure_accent_on_surfaces(raw_acc, card, canvas, 3.5);
            let accent_ink = theme::contrast_ink(accent);
            Self {
                is_light: false,
                canvas,
                sidebar,
                card,
                card2,
                hover,
                border,
                border_strong,
                text,
                muted,
                key_num,
                key_op,
                accent,
                accent_ink,
                accent_soft: mix_rgb(card, accent, 0.24),
                success: (34, 197, 94),
                warning: (245, 158, 11),
                danger: (239, 68, 68),
                r_window: 14,
                r_card: 12,
                r_input: 10,
                r_tile: 10,
                r_pill: 999,
                accent_bar_w: 4,
            }
        }
    }

    /// Apply optional per-slot `#rrggbb` overrides (`modern_colors` map in `theme.json`).
    ///
    /// Enforces light/dark polarity so Light theme overrides (e.g. Warm Cream, Sakura Pastel)
    /// apply cleanly in Light mode without bleeding onto per-app Dark mode (or vice versa),
    /// auto-derives missing secondary surface/key slots (`key_num`, `key_op`, `card2`, `hover`,
    /// `sidebar`, `border`, `border_strong`), and upholds WCAG contrast invariants.
    pub fn apply_overrides(&mut self, overrides: &serde_json::Map<String, Value>) {
        if overrides.is_empty() {
            return;
        }
        let get = |k: &str| {
            overrides
                .get(k)
                .and_then(Value::as_str)
                .and_then(theme::hex_to_rgb)
        };
        let is_light_rgb = |c: (u8, u8, u8)| theme::relative_luminance_rgb(c) >= 0.45;

        let bg = get("canvas")
            .or_else(|| get("card"))
            .or_else(|| get("sidebar"));
        let polarity_ok = bg
            .map(is_light_rgb)
            .is_none_or(|ov_light| ov_light == self.is_light);

        if polarity_ok {
            let ov_canvas = get("canvas").filter(|&c| is_light_rgb(c) == self.is_light);
            let ov_card = get("card").filter(|&c| is_light_rgb(c) == self.is_light);
            let ov_sidebar = get("sidebar").filter(|&c| is_light_rgb(c) == self.is_light);
            let ov_card2 = get("card2").filter(|&c| is_light_rgb(c) == self.is_light);
            let ov_hover = get("hover").filter(|&c| is_light_rgb(c) == self.is_light);
            let ov_key_num = get("key_num").filter(|&c| is_light_rgb(c) == self.is_light);
            let ov_key_op = get("key_op").filter(|&c| is_light_rgb(c) == self.is_light);

            if let Some(c) = ov_canvas {
                self.canvas = c;
            }
            if let Some(c) = ov_card {
                self.card = c;
            }
            if let Some(c) = get("text") {
                self.text = c;
            }
            if let Some(c) = get("muted") {
                self.muted = c;
            }

            let primary_surface_changed = ov_canvas.is_some() || ov_card.is_some();

            if let Some(c) = ov_sidebar {
                self.sidebar = c;
            } else if primary_surface_changed {
                self.sidebar = if self.is_light {
                    mix_rgb(self.canvas, self.text, 0.04)
                } else {
                    mix_rgb(self.canvas, (0, 0, 0), 0.16)
                };
            }

            if let Some(c) = ov_card2 {
                self.card2 = c;
            } else if primary_surface_changed {
                self.card2 = if self.is_light {
                    mix_rgb(self.card, self.canvas, 0.55)
                } else {
                    mix_rgb(self.card, (255, 255, 255), 0.06)
                };
            }

            if let Some(c) = ov_hover {
                self.hover = c;
            } else if primary_surface_changed {
                self.hover = if self.is_light {
                    mix_rgb(self.canvas, self.text, 0.08)
                } else {
                    mix_rgb(self.card, (255, 255, 255), 0.12)
                };
            }

            let border_ok = |c: (u8, u8, u8)| {
                theme::contrast_ratio_rgb(c, self.card) >= 1.12
                    && if self.is_light {
                        theme::relative_luminance_rgb(c) >= 0.12
                    } else {
                        theme::relative_luminance_rgb(c) <= 0.35
                    }
            };
            let ov_border = get("border").filter(|&c| border_ok(c));
            let ov_border_strong = get("border_strong").filter(|&c| border_ok(c));
            let rejected_border = overrides.contains_key("border") && ov_border.is_none();
            if let Some(c) = ov_border {
                self.border = c;
            } else if primary_surface_changed || rejected_border {
                self.border = if self.is_light {
                    mix_rgb(self.canvas, self.text, 0.14)
                } else {
                    mix_rgb(self.card, self.text, 0.16)
                };
            }

            let rejected_border_strong =
                overrides.contains_key("border_strong") && ov_border_strong.is_none();
            if let Some(c) = ov_border_strong {
                self.border_strong = c;
            } else if primary_surface_changed || rejected_border_strong {
                self.border_strong = if self.is_light {
                    mix_rgb(self.canvas, self.text, 0.26)
                } else {
                    mix_rgb(self.card, self.text, 0.28)
                };
            }

            let rejected_key_num = overrides.contains_key("key_num") && ov_key_num.is_none();
            if let Some(c) = ov_key_num {
                self.key_num = c;
            } else if primary_surface_changed || rejected_key_num {
                self.key_num = if self.is_light {
                    self.card
                } else {
                    mix_rgb(self.card, (255, 255, 255), 0.06)
                };
            }

            let rejected_key_op = overrides.contains_key("key_op") && ov_key_op.is_none();
            if let Some(c) = ov_key_op {
                self.key_op = c;
            } else if primary_surface_changed || rejected_key_op {
                self.key_op = if self.is_light {
                    mix_rgb(self.canvas, self.text, 0.05)
                } else {
                    mix_rgb(self.canvas, self.card, 0.65)
                };
            }
        }

        if let Some(c) = get("success") {
            if polarity_ok || theme::contrast_ratio_rgb(c, self.card) >= 3.0 {
                self.success = c;
            }
        }
        if let Some(c) = get("warning") {
            if polarity_ok || theme::contrast_ratio_rgb(c, self.card) >= 3.0 {
                self.warning = c;
            }
        }
        if let Some(c) = get("danger") {
            if polarity_ok || theme::contrast_ratio_rgb(c, self.card) >= 3.0 {
                self.danger = c;
            }
        }

        self.text = ensure_ink_on_surfaces(
            self.text,
            &[self.card, self.canvas],
            self.is_light,
            4.5,
            None,
        );
        if theme::contrast_ratio_rgb(self.text, self.key_num) < 4.5 {
            self.key_num = self.card;
        }
        if theme::contrast_ratio_rgb(self.text, self.key_op) < 4.5 {
            self.key_op = if theme::contrast_ratio_rgb(self.text, self.card2) >= 4.5 {
                self.card2
            } else {
                self.card
            };
        }
        self.text = ensure_ink_on_surfaces(
            self.text,
            &[self.card, self.canvas, self.key_num, self.key_op],
            self.is_light,
            4.5,
            None,
        );
        self.muted = ensure_ink_on_surfaces(
            self.muted,
            &[self.card, self.canvas],
            self.is_light,
            3.2,
            Some(self.text),
        );

        self.accent = ensure_accent_on_surfaces(self.accent, self.card, self.canvas, 3.5);
        self.accent_ink = theme::contrast_ink(self.accent);
        self.accent_soft = mix_rgb(self.card, self.accent, if self.is_light { 0.14 } else { 0.24 });

        self.success = theme::ensure_visible_on_bg(self.success, self.card, 3.0);
        self.warning = theme::ensure_visible_on_bg(self.warning, self.card, 3.0);
        self.danger = theme::ensure_visible_on_bg(self.danger, self.card, 3.0);
    }

    /// Build tokens for an explicit light/dark flag and `#rrggbb` accent, automatically
    /// honouring the user's chosen `modern_palette` & `modern_colors` in `theme.json`.
    pub fn from_mode_accent(is_light: bool, accent_hex: &str) -> Self {
        let st = load_cached_theme_json();
        let mut tok = Self::for_palette(st.palette, is_light, accent_hex);
        if !st.overrides.is_empty() {
            tok.apply_overrides(&st.overrides);
        }
        tok
    }

    /// Build Code C tokens from the current live `theme.json` for `target` (`Apps` or `Shell`),
    /// cached by `theme.json` metadata signature (1 parse across mtime changes).
    pub fn current(target: ThemeTarget) -> Self {
        let st = load_cached_theme_json();
        match target {
            ThemeTarget::Apps => st.apps_tokens,
            ThemeTarget::Shell => st.shell_tokens,
        }
    }

    /// Scale a logical radius cleanly to physical pixels, clamped to half the rect's short side.
    pub fn radius_px(r_lpx: i32, w: i32, h: i32, scale: f32) -> i32 {
        let max_r = (w.min(h) / 2).max(0);
        if r_lpx >= 900 {
            max_r
        } else {
            (((r_lpx as f32) * scale).round() as i32).clamp(0, max_r)
        }
    }
}

/// Linearly blend two RGB triples (`t` in `0.0..=1.0`).
#[inline]
pub fn mix_rgb(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 {
        ((x as f32) * (1.0 - t) + (y as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

#[inline]
fn blend_px(buf: &mut [u8], idx: usize, col: (u8, u8, u8), alpha: f32) {
    if alpha <= 0.001 {
        return;
    }
    if alpha >= 0.999 {
        buf[idx] = col.2;
        buf[idx + 1] = col.1;
        buf[idx + 2] = col.0;
        buf[idx + 3] = 255;
        return;
    }
    let inv = 1.0 - alpha;
    buf[idx] = ((buf[idx] as f32) * inv + (col.2 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 1] = ((buf[idx + 1] as f32) * inv + (col.1 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 2] = ((buf[idx + 2] as f32) * inv + (col.0 as f32) * alpha)
        .round()
        .clamp(0.0, 255.0) as u8;
    buf[idx + 3] = 255;
}

/// Anti-aliased filled rounded rectangle on `ShmSurface`.
pub fn fill_rounded_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    col: (u8, u8, u8),
) {
    fill_rounded_rect_alpha(surf, x, y, w, h, radius, col, 1.0);
}

/// Fill (or alpha-blend) the horizontal pixel span `[xa, xb)` of one row with `col`.
#[inline]
fn fill_span(buf: &mut [u8], row_off: usize, xa: i32, xb: i32, col: (u8, u8, u8), alpha: f32) {
    if xa >= xb || alpha <= 0.001 {
        return;
    }
    let start = row_off + (xa as usize) * 4;
    let end = row_off + (xb as usize) * 4;
    // Runtime-dispatched AVX2 / scalar span kernels (bit-identical to `blend_px`).
    if alpha >= 0.999 {
        crate::simd::fill_bgra(&mut buf[start..end], [col.2, col.1, col.0, 255]);
    } else {
        crate::simd::blend_const_f32(&mut buf[start..end], col, alpha);
    }
}

/// Anti-aliased filled rounded rectangle with alpha blending (`0.0..=1.0`).
///
/// Only the four `r × r` corner quadrants evaluate the per-pixel distance field; the
/// straight bands (every row between the corners, and the middle span of corner rows)
/// are written with flat span fills. Output is bit-identical to the full per-pixel SDF.
#[allow(clippy::too_many_arguments)]
pub fn fill_rounded_rect_alpha(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    col: (u8, u8, u8),
    alpha: f32,
) {
    if w <= 0 || h <= 0 || alpha <= 0.001 {
        return;
    }
    let r = radius.clamp(0, (w.min(h) / 2).max(0));
    if r == 0 && alpha >= 0.999 {
        surf.fill_rect(x, y, w, h, col);
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(sw);
    let y1 = (y + h).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let rf = r as f32;
    let cx_l = x as f32 + rf;
    let cx_r = (x + w) as f32 - rf;
    let cy_t = y as f32 + rf;
    let cy_b = (y + h) as f32 - rf;
    // Corner columns: `px + 0.5 < x + r` (left) and `px + 0.5 > x + w - r` (right).
    let mid_a = (x + r).clamp(x0, x1);
    let mid_b = (x + w - r).clamp(mid_a, x1);

    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        let dy = if fy < cy_t {
            cy_t - fy
        } else if fy > cy_b {
            fy - cy_b
        } else {
            0.0
        };
        let row_off = (py as usize) * (sw as usize) * 4;
        if dy == 0.0 {
            fill_span(buf, row_off, x0, x1, col, alpha);
            continue;
        }
        let corner_px = |buf: &mut [u8], px: i32| {
            let fx = px as f32 + 0.5;
            let dx = if fx < cx_l { cx_l - fx } else { fx - cx_r };
            let d = (dx * dx + dy * dy).sqrt();
            let cov = (rf + 0.5 - d).clamp(0.0, 1.0);
            if cov > 0.001 {
                blend_px(buf, row_off + (px as usize) * 4, col, cov * alpha);
            }
        };
        for px in x0..mid_a {
            corner_px(buf, px);
        }
        fill_span(buf, row_off, mid_a, mid_b, col, alpha);
        for px in mid_b..x1 {
            corner_px(buf, px);
        }
    }
}

/// Anti-aliased stroked rounded rectangle border on `ShmSurface`.
///
/// Skips the untouched interior entirely: corner rows evaluate the SDF only in the corner
/// quadrants (the middle span has a row-constant coverage), straight rows only within
/// `max(r, thickness + 1)` px of the left / right edges. Bit-identical to the full SDF loop.
#[allow(clippy::too_many_arguments)]
pub fn stroke_rounded_rect(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    radius: i32,
    thickness: i32,
    col: (u8, u8, u8),
) {
    if w <= 0 || h <= 0 || thickness <= 0 {
        return;
    }
    let r = radius.clamp(0, (w.min(h) / 2).max(0));
    if r == 0 {
        surf.stroke_rect(x, y, w, h, thickness, col);
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let x0 = x.max(0);
    let y0 = y.max(0);
    let x1 = (x + w).min(sw);
    let y1 = (y + h).min(sh);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let t = thickness as f32;
    let rf = r as f32;
    let cx = x as f32 + (w as f32) * 0.5;
    let cy = y as f32 + (h as f32) * 0.5;
    let hx = (w as f32) * 0.5 - rf;
    let hy = (h as f32) * 0.5 - rf;
    // Band width: beyond it (and outside the corner quadrants) coverage is provably zero.
    let band = r.max(thickness + 1);
    let corner_a = (x + r).clamp(x0, x1);
    let corner_b = (x + w - r).clamp(corner_a, x1);
    let band_a = (x + band).clamp(x0, x1);
    let band_b = (x + w - band).clamp(band_a, x1);
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let fy = (py as f32 + 0.5 - cy).abs();
        let qy = (fy - hy).max(0.0);
        let row_off = (py as usize) * (sw as usize) * 4;
        let sdf_px = |buf: &mut [u8], px: i32| {
            let fx = (px as f32 + 0.5 - cx).abs();
            let qx = (fx - hx).max(0.0);
            let sd = (qx * qx + qy * qy).sqrt() + (fx - hx).max(fy - hy).min(0.0) - rf;
            // Inside outer edge (sd <= 0) and outside inner edge (sd >= -t)
            let outer = (0.5 - sd).clamp(0.0, 1.0);
            let inner = (sd + t + 0.5).clamp(0.0, 1.0);
            let cov = outer.min(inner);
            if cov > 0.001 {
                blend_px(buf, row_off + (px as usize) * 4, col, cov);
            }
        };
        if qy > 0.0 {
            // Corner row: middle span (qx == 0) has sd = qy - r, constant along the row.
            for px in x0..corner_a {
                sdf_px(buf, px);
            }
            let sd = qy - rf;
            let cov = (0.5 - sd).clamp(0.0, 1.0).min((sd + t + 0.5).clamp(0.0, 1.0));
            fill_span(buf, row_off, corner_a, corner_b, col, cov);
            for px in corner_b..x1 {
                sdf_px(buf, px);
            }
        } else if py < y + band || py >= y + h - band {
            // Rows close to the top / bottom edge (thick strokes on small radii).
            for px in x0..x1 {
                sdf_px(buf, px);
            }
        } else {
            for px in x0..band_a {
                sdf_px(buf, px);
            }
            for px in band_b..x1 {
                sdf_px(buf, px);
            }
        }
    }
}

/// Draw a Code C — Soft Fluent elevated card.
#[allow(clippy::too_many_arguments)]
pub fn draw_card(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
    tok: &ModernTokens,
) {
    let r = ModernTokens::radius_px(tok.r_card, w, h, scale);
    let bw = (1.0 * scale).round().max(1.0) as i32;
    fill_rounded_rect(surf, x, y, w, h, r, tok.card);
    stroke_rounded_rect(surf, x, y, w, h, r, bw, tok.border);
}

/// Draw a Code C — Soft Fluent full-pill toggle switch.
pub fn draw_toggle_switch(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    on: bool,
    tok: &ModernTokens,
) {
    let r = h / 2;
    let track = if on { tok.accent } else { tok.border_strong };
    fill_rounded_rect(surf, x, y, w, h, r, track);
    let pad = (h / 8).max(2);
    let knob = (h - pad * 2).max(4);
    let kx = if on { x + w - pad - knob } else { x + pad };
    let knob_col = if on {
        tok.accent_ink
    } else {
        toggle_off_knob(tok)
    };
    fill_rounded_rect(surf, kx, y + pad, knob, knob, knob / 2, knob_col);
}

/// Off-state toggle knob colour: crisp neutral grey (`muted`, lifted to >= 3:1 against the
/// off-track) in Light theme instead of harsh pure black; high-contrast ink in Dark theme.
pub fn toggle_off_knob(tok: &ModernTokens) -> (u8, u8, u8) {
    if tok.is_light {
        theme::ensure_visible_on_bg(tok.muted, tok.border_strong, 3.0)
    } else {
        theme::contrast_ink(tok.border_strong)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_modern_tokens_code_c_soft_fluent() {
        let dark = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#3898ff");
        assert_eq!(dark.canvas, (0x06, 0x07, 0x09));
        assert_eq!(dark.card, (0x12, 0x15, 0x1c));
        assert_eq!(dark.border_strong, (0x4a, 0x57, 0x72));
        assert_eq!(dark.r_window, 14);
        assert_eq!(dark.r_card, 12);
        assert_eq!(dark.r_input, 10);
        assert_eq!(dark.r_pill, 999);

        // Near-black accent auto-lifts on dark surfaces
        let lifted = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#0a0a0a");
        assert_eq!(lifted.accent, (76, 194, 255));

        let light = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, true, "#0078d7");
        assert_eq!(light.canvas, (0xf5, 0xf6, 0xf9));
        assert_eq!(light.card, (0xff, 0xff, 0xff));

        // Accent must meet >= 3.5:1 against BOTH card and canvas across extreme accents
        for is_light in [false, true] {
            for hex in ["#000000", "#ffffff", "#00b7c3", "#ffd700", "#0078d7"] {
                let tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, is_light, hex);
                assert!(
                    theme::contrast_ratio_rgb(tok.accent, tok.card) >= 3.5,
                    "accent {hex} (light={is_light}) failed card contrast"
                );
                assert!(
                    theme::contrast_ratio_rgb(tok.accent, tok.canvas) >= 3.5,
                    "accent {hex} (light={is_light}) failed canvas contrast"
                );
                assert_eq!(tok.accent_ink, theme::contrast_ink(tok.accent));
            }
        }

        // Toggle switch active knob must use accent_ink (dark on bright teal/yellow)
        let teal_tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#00b7c3");
        assert_eq!(teal_tok.accent_ink, (16, 16, 16));
        let mut surf = ShmSurface::new_offscreen(60, 30);
        surf.clear(teal_tok.card);
        draw_toggle_switch(&mut surf, 4, 4, 44, 22, true, &teal_tok);
        let kx = (4 + 44 - 2 - 18 + 9) as usize;
        let ky = (4 + 2 + 9) as usize;
        let idx = (ky * surf.width() as usize + kx) * 4;
        let buf = surf.pixels();
        assert_eq!((buf[idx + 2], buf[idx + 1], buf[idx]), teal_tok.accent_ink);
    }

    #[test]
    fn test_radius_px_and_mix_rgb() {
        assert_eq!(ModernTokens::radius_px(999, 100, 32, 2.0), 16);
        assert_eq!(ModernTokens::radius_px(12, 200, 100, 2.0), 24);
        assert_eq!(mix_rgb((0, 0, 0), (100, 200, 50), 0.5), (50, 100, 25));
    }

    #[test]
    fn test_stroke_rounded_rect_all_four_edges_card_and_pill() {
        let bg = (0x06, 0x07, 0x09);
        let border = (0x38, 0x98, 0xff);
        let px_rgb = |surf: &ShmSurface, x: usize, y: usize| -> (u8, u8, u8, u8) {
            let idx = (y * surf.width() as usize + x) * 4;
            let buf = surf.pixels();
            (buf[idx + 2], buf[idx + 1], buf[idx], buf[idx + 3])
        };

        for (label, radius) in [("card (r=12)", 12), ("full pill (r=30)", 30)] {
            for thickness in [1, 2] {
                let mut surf = ShmSurface::new_offscreen(200, 60);
                surf.clear(bg);
                stroke_rounded_rect(&mut surf, 0, 0, 200, 60, radius, thickness, border);

                let checks = [
                    ("top-center", 100usize, 0usize),
                    ("bottom-center", 100, 59),
                    ("left-center", 0, 30),
                    ("right-center", 199, 30),
                ];
                for (edge, x, y) in checks {
                    let (r, g, b, a) = px_rgb(&surf, x, y);
                    assert_eq!(a, 255, "{label} t={thickness} {edge} ({x},{y}) alpha must be opaque");
                    assert!(
                        r.abs_diff(border.0) <= 2
                            && g.abs_diff(border.1) <= 2
                            && b.abs_diff(border.2) <= 2,
                        "{label} t={thickness} {edge} ({x},{y}) expected border {border:?}, got ({r},{g},{b})"
                    );
                }

                // Interior center must remain untouched background
                let (cr, cg, cb, ca) = px_rgb(&surf, 100, 30);
                assert_eq!(
                    (cr, cg, cb, ca),
                    (bg.0, bg.1, bg.2, 255),
                    "{label} t={thickness} interior center must remain background"
                );
            }
        }
    }

    // ---- Reference (pre-optimisation) full-rect per-pixel SDF implementations ----
    #[allow(clippy::too_many_arguments)]
    fn ref_fill(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, radius: i32, col: (u8, u8, u8), alpha: f32) {
        if w <= 0 || h <= 0 || alpha <= 0.001 {
            return;
        }
        let r = radius.clamp(0, (w.min(h) / 2).max(0));
        if r == 0 && alpha >= 0.999 {
            surf.fill_rect(x, y, w, h, col);
            return;
        }
        let sw = surf.width() as i32;
        let sh = surf.height() as i32;
        let (x0, y0, x1, y1) = (x.max(0), y.max(0), (x + w).min(sw), (y + h).min(sh));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let rf = r as f32;
        let (cx_l, cx_r) = (x as f32 + rf, (x + w) as f32 - rf);
        let (cy_t, cy_b) = (y as f32 + rf, (y + h) as f32 - rf);
        let buf = surf.pixels_mut();
        for py in y0..y1 {
            let fy = py as f32 + 0.5;
            let dy = if fy < cy_t { cy_t - fy } else if fy > cy_b { fy - cy_b } else { 0.0 };
            let row_off = (py as usize) * (sw as usize) * 4;
            for px in x0..x1 {
                let fx = px as f32 + 0.5;
                let dx = if fx < cx_l { cx_l - fx } else if fx > cx_r { fx - cx_r } else { 0.0 };
                let cov = if dx == 0.0 || dy == 0.0 {
                    1.0
                } else {
                    let d = (dx * dx + dy * dy).sqrt();
                    (rf + 0.5 - d).clamp(0.0, 1.0)
                };
                if cov > 0.001 {
                    blend_px(buf, row_off + (px as usize) * 4, col, cov * alpha);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ref_stroke(surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, radius: i32, thickness: i32, col: (u8, u8, u8)) {
        if w <= 0 || h <= 0 || thickness <= 0 {
            return;
        }
        let r = radius.clamp(0, (w.min(h) / 2).max(0));
        if r == 0 {
            surf.stroke_rect(x, y, w, h, thickness, col);
            return;
        }
        let sw = surf.width() as i32;
        let sh = surf.height() as i32;
        let (x0, y0, x1, y1) = (x.max(0), y.max(0), (x + w).min(sw), (y + h).min(sh));
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let t = thickness as f32;
        let rf = r as f32;
        let cx = x as f32 + (w as f32) * 0.5;
        let cy = y as f32 + (h as f32) * 0.5;
        let hx = (w as f32) * 0.5 - rf;
        let hy = (h as f32) * 0.5 - rf;
        let buf = surf.pixels_mut();
        for py in y0..y1 {
            let fy = (py as f32 + 0.5 - cy).abs();
            let qy = (fy - hy).max(0.0);
            let row_off = (py as usize) * (sw as usize) * 4;
            for px in x0..x1 {
                let fx = (px as f32 + 0.5 - cx).abs();
                let qx = (fx - hx).max(0.0);
                let sd = (qx * qx + qy * qy).sqrt() + (fx - hx).max(fy - hy).min(0.0) - rf;
                let cov = (0.5 - sd).clamp(0.0, 1.0).min((sd + t + 0.5).clamp(0.0, 1.0));
                if cov > 0.001 {
                    blend_px(buf, row_off + (px as usize) * 4, col, cov);
                }
            }
        }
    }

    fn rect_cases() -> Vec<(i32, i32, i32, i32, i32)> {
        // (x, y, w, h, r) incl. r=0, w<2r, h<2r, odd sizes, partial / full clipping
        vec![
            (4, 4, 80, 40, 12),
            (3, 5, 81, 39, 24),
            (0, 0, 120, 70, 0),
            (10, 10, 20, 60, 30),
            (10, 10, 60, 15, 30),
            (7, 9, 1, 1, 5),
            (7, 9, 2, 3, 1),
            (-15, -9, 70, 50, 14),
            (90, 50, 60, 40, 999),
            (20, 20, 33, 33, 16),
            (200, 200, 10, 10, 3),
        ]
    }

    fn noisy_surface() -> ShmSurface {
        let mut s = ShmSurface::new_offscreen(130, 80);
        let buf = s.pixels_mut();
        for (i, b) in buf.iter_mut().enumerate() {
            *b = if i % 4 == 3 { 255 } else { (i * 37 % 251) as u8 };
        }
        s
    }

    #[test]
    fn test_fast_fill_rounded_rect_matches_reference_bit_for_bit() {
        let col = (0x38, 0x98, 0xff);
        for (x, y, w, h, r) in rect_cases() {
            for alpha in [1.0f32, 0.999_5, 0.6, 0.25, 0.0005] {
                let mut fast = noisy_surface();
                let mut reference = noisy_surface();
                fill_rounded_rect_alpha(&mut fast, x, y, w, h, r, col, alpha);
                ref_fill(&mut reference, x, y, w, h, r, col, alpha);
                assert!(
                    fast.pixels() == reference.pixels(),
                    "fill mismatch for rect ({x},{y},{w},{h}) r={r} alpha={alpha}"
                );
            }
        }
    }

    #[test]
    fn test_fast_stroke_rounded_rect_matches_reference_bit_for_bit() {
        let col = (0xc3, 0xca, 0xd8);
        for (x, y, w, h, r) in rect_cases() {
            for t in [1, 2, 3, 7, 40] {
                let mut fast = noisy_surface();
                let mut reference = noisy_surface();
                stroke_rounded_rect(&mut fast, x, y, w, h, r, t, col);
                ref_stroke(&mut reference, x, y, w, h, r, t, col);
                assert!(
                    fast.pixels() == reference.pixels(),
                    "stroke mismatch for rect ({x},{y},{w},{h}) r={r} t={t}"
                );
            }
        }
    }

    #[test]
    fn test_fill_rounded_rect_corner_and_interior_pixels() {
        let bg = (0, 0, 0);
        let col = (200, 100, 50);
        let px = |s: &ShmSurface, x: usize, y: usize| {
            let i = (y * s.width() as usize + x) * 4;
            let b = s.pixels();
            (b[i + 2], b[i + 1], b[i])
        };
        let mut s = ShmSurface::new_offscreen(100, 60);
        s.clear(bg);
        fill_rounded_rect(&mut s, 10, 10, 80, 40, 12, col);
        assert_eq!(px(&s, 50, 30), col, "interior solid");
        assert_eq!(px(&s, 50, 10), col, "top edge middle solid");
        assert_eq!(px(&s, 10, 30), col, "left edge middle solid");
        assert_eq!(px(&s, 10, 10), bg, "outer corner pixel stays background");
        assert_eq!(px(&s, 89, 49), bg, "bottom-right corner pixel stays background");
        let (r, _, _) = px(&s, 13, 13);
        assert!(r > 0 && r <= 200, "corner arc pixel is anti-aliased / covered");

        // Half-transparent interior blends 50/50
        let mut s2 = ShmSurface::new_offscreen(100, 60);
        s2.clear(bg);
        fill_rounded_rect_alpha(&mut s2, 10, 10, 80, 40, 12, col, 0.5);
        assert_eq!(px(&s2, 50, 30), (100, 50, 25));
    }

    #[test]
    fn test_toggle_off_knob_light_and_dark() {
        for is_light in [true, false] {
            let tok = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, is_light, "#0078d7");
            let knob = toggle_off_knob(&tok);
            let ratio = theme::contrast_ratio_rgb(knob, tok.border_strong);
            assert!(ratio >= 3.0, "light={is_light}: off knob vs track contrast {ratio:.2} < 3");
            if is_light {
                assert_ne!(knob, (0, 0, 0));
                assert_ne!(knob, (16, 16, 16), "light off knob must not be harsh black ink");
                assert_ne!(knob, tok.accent_ink, "off knob distinguishable from on knob");
                let lum = |c: (u8, u8, u8)| c.0 as u32 + c.1 as u32 + c.2 as u32;
                assert!(lum(knob) > 3 * 48, "light off knob is a neutral grey, not black");
            } else {
                assert_eq!(knob, (255, 255, 255));
            }

            // Rendered knob center uses that colour on the off-track
            let mut surf = ShmSurface::new_offscreen(60, 30);
            surf.clear(tok.card);
            draw_toggle_switch(&mut surf, 4, 4, 44, 22, false, &tok);
            let (kx, ky) = ((4 + 2 + 9) as usize, (4 + 2 + 9) as usize);
            let idx = (ky * surf.width() as usize + kx) * 4;
            let b = surf.pixels();
            assert_eq!((b[idx + 2], b[idx + 1], b[idx]), knob);
            // Track pixel between knob and right end is the off-track colour
            let tx = (4 + 44 - 8) as usize;
            let tidx = (ky * surf.width() as usize + tx) * 4;
            assert_eq!((b[tidx + 2], b[tidx + 1], b[tidx]), tok.border_strong);
        }
    }

    #[test]
    fn test_apply_overrides_all_builtin_themes_polarity_and_wcag() {
        use crate::themes_gallery::{all_themes, find_theme};

        let px = |s: &ShmSurface, x: i32, y: i32| {
            let i = ((y as usize) * (s.width() as usize) + x as usize) * 4;
            let b = s.pixels();
            (b[i + 2], b[i + 1], b[i])
        };

        for preset in all_themes() {
            let full_map = preset.modern_colors_map();
            assert!(full_map.contains_key("key_num"), "{} missing key_num", preset.id);
            assert!(full_map.contains_key("key_op"), "{} missing key_op", preset.id);

            let mut legacy_map = full_map.clone();
            legacy_map.remove("key_num");
            legacy_map.remove("key_op");

            let native_light = !preset.dark_mode;
            for (kind, map) in [("full", &full_map), ("legacy9", &legacy_map)] {
                let mut tok =
                    ModernTokens::for_palette(preset.modern_palette_id(), native_light, preset.accent_hex);
                tok.apply_overrides(map);

                assert_eq!(tok.canvas, preset.surface_bg, "{} {kind} canvas", preset.id);
                assert_eq!(tok.card, preset.card_bg, "{} {kind} card", preset.id);
                assert_eq!(tok.text, preset.text_fg, "{} {kind} text", preset.id);
                assert!(
                    theme::contrast_ratio_rgb(tok.text, tok.card) >= 4.5,
                    "{} {kind} text/card",
                    preset.id
                );
                assert!(
                    theme::contrast_ratio_rgb(tok.text, tok.canvas) >= 4.5,
                    "{} {kind} text/canvas",
                    preset.id
                );
                assert!(
                    theme::contrast_ratio_rgb(tok.text, tok.key_num) >= 4.5,
                    "{} {kind} text/key_num",
                    preset.id
                );
                assert!(
                    theme::contrast_ratio_rgb(tok.text, tok.key_op) >= 4.5,
                    "{} {kind} text/key_op",
                    preset.id
                );
                assert!(
                    theme::contrast_ratio_rgb(tok.muted, tok.card) >= 3.2,
                    "{} {kind} muted/card",
                    preset.id
                );
                assert!(
                    theme::contrast_ratio_rgb(tok.accent, tok.card) >= 3.5,
                    "{} {kind} accent/card",
                    preset.id
                );
                assert!(
                    theme::contrast_ratio_rgb(tok.accent, tok.canvas) >= 3.5,
                    "{} {kind} accent/canvas",
                    preset.id
                );

                // Flip polarity (per-app Light/Dark toggle overriding theme.json) must NEVER hybridize!
                let base_flipped =
                    ModernTokens::for_palette(preset.modern_palette_id(), !native_light, preset.accent_hex);
                let mut flipped = base_flipped;
                flipped.apply_overrides(map);
                assert_eq!(flipped.canvas, base_flipped.canvas, "{} flipped canvas", preset.id);
                assert_eq!(flipped.card, base_flipped.card, "{} flipped card", preset.id);
                assert_eq!(flipped.text, base_flipped.text, "{} flipped text", preset.id);
                assert_eq!(flipped.key_num, base_flipped.key_num, "{} flipped key_num", preset.id);
                assert_eq!(flipped.key_op, base_flipped.key_op, "{} flipped key_op", preset.id);
            }
        }

        // Partial light override (only canvas + text, no key_num/key_op/card2) must auto-derive cleanly
        let mut partial_light = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, true, "#c85a32");
        let mut part = serde_json::Map::new();
        part.insert("canvas".into(), serde_json::json!("#faf5eb"));
        part.insert("card".into(), serde_json::json!("#fffdf8"));
        part.insert("text".into(), serde_json::json!("#2c241e"));
        part.insert("key_num".into(), serde_json::json!("#101218")); // opposite polarity must be rejected!
        partial_light.apply_overrides(&part);
        assert_eq!(partial_light.canvas, (0xfa, 0xf5, 0xeb));
        assert_eq!(partial_light.key_num, partial_light.card);
        assert!(theme::relative_luminance_rgb(partial_light.key_op) >= 0.45);
        assert!(theme::contrast_ratio_rgb(partial_light.text, partial_light.key_num) >= 4.5);
        assert!(theme::contrast_ratio_rgb(partial_light.text, partial_light.key_op) >= 4.5);

        // Warm Cream Calculator scenario regression: Dark button polarity stays pure dark
        let warm = find_theme("warm-cream").unwrap();
        let warm_map = warm.modern_colors_map();
        let mut dark_calc = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, warm.accent_hex);
        dark_calc.apply_overrides(&warm_map);
        assert!(theme::relative_luminance_rgb(dark_calc.card) < 0.2);
        assert!(theme::relative_luminance_rgb(dark_calc.key_num) < 0.2);
        assert!(theme::contrast_ratio_rgb(dark_calc.text, dark_calc.key_num) >= 12.0);

        // 200% HiDPI draw_card must NOT emit a flat top grey specular shelf at y + bw
        let tok_dark = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#3898ff");
        let mut s = ShmSurface::new_offscreen(240, 120);
        s.clear(tok_dark.canvas);
        draw_card(&mut s, 10, 10, 220, 100, 2.0, &tok_dark);
        let bw = 2;
        assert_eq!(px(&s, 120, 10), tok_dark.border, "top edge is border");
        assert_eq!(px(&s, 120, 10 + bw), tok_dark.card, "no top specular shelf inside dark card");
        assert_eq!(px(&s, 120, 10 + bw + 2), tok_dark.card);

        // Border contrast & polarity guard rejects invisible/wrong-polarity border overrides
        let mut bad_dark = ModernTokens::for_palette(ModernPaletteId::TitaniumNeon, false, "#3898ff");
        let mut bmap = serde_json::Map::new();
        bmap.insert("border".into(), serde_json::json!("#ffffff")); // wrong polarity on dark
        bmap.insert("border_strong".into(), serde_json::json!("#12151c")); // identical to card
        bad_dark.apply_overrides(&bmap);
        assert_ne!(bad_dark.border, (255, 255, 255));
        assert_eq!(bad_dark.border, mix_rgb(bad_dark.card, bad_dark.text, 0.16));
        assert_eq!(bad_dark.border_strong, mix_rgb(bad_dark.card, bad_dark.text, 0.28));

        // ModernTokens::current reads cached theme.json across repeated calls and invalidates on write
        let _env_guard = crate::theme::lock_theme_env_for_test();
        let tmp_dir = std::env::temp_dir().join(format!("nfua-modern-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let theme_p = tmp_dir.join("theme.json");
        std::fs::write(
            &theme_p,
            r##"{"apps":"dark","shell":"dark","accent":"#3898ff","modern_palette":"oled_obsidian"}"##,
        )
        .unwrap();
        let prev_f = std::env::var_os("NFUA_SHELL_THEME_FILE");
        unsafe {
            std::env::set_var("NFUA_SHELL_THEME_FILE", &theme_p);
        }
        let t1 = ModernTokens::current(ThemeTarget::Apps);
        let t2 = ModernTokens::current(ThemeTarget::Apps);
        assert_eq!(t1, t2);
        assert_eq!(t1.canvas, (0x0b, 0x0c, 0x0f));
        std::fs::write(
            &theme_p,
            r##"{"apps":"light","shell":"dark","accent":"#ff6600","modern_palette":"titanium_neon","modern_colors":{"border_strong":"#000000"}}"##,
        )
        .unwrap();
        let t3 = ModernTokens::current(ThemeTarget::Apps);
        assert!(t3.is_light);
        assert_ne!(t3.border_strong, (0, 0, 0), "pitch-black border rejected in light mode");
        match prev_f {
            Some(v) => unsafe { std::env::set_var("NFUA_SHELL_THEME_FILE", v) },
            None => unsafe { std::env::remove_var("NFUA_SHELL_THEME_FILE") },
        }
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
