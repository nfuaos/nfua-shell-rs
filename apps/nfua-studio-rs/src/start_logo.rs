//! Interactive **3×3 Start Button Designer** model, curated presets, live 1:1 taskbar
//! strip renderer (`100%` & `200%`), and atomic writer for NFUA Taskbar contracts:
//! - `~/.config/nfua/taskbar/config.json` (`start.*`)
//! - `~/.config/nfua/taskbar/logo-patterns.json` (`version: 1` `patterns` & `rules`)
//!
//! **NFUA 3×3 LOGO RULE #1:** Every square of the 3×3 grid is rendered with STRICT 90° SHARP
//! CORNERS (`rx = 0`, `ry = 0`, exact integer `fill_rect` — NEVER rounded!).

use crate::apply;
use crate::draw;
use crate::gate;
use crate::theme::{draw_txt, hex, rgb_to_hex, Palette, Rgb};
use nfua_common_rs::{config, i18n};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::{ShmSurface, NFUA_LOGO_BLUE, NFUA_LOGO_YELLOW};
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme::{self as shell_theme};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const LOGO_PATTERNS_VERSION: i64 = 1;
pub const STUDIO_PATTERN_ID: &str = "studio-custom";
pub const STUDIO_PATTERN_NAME: &str = "Studio Custom";

/// Color specification for one cell of the 3×3 Start button grid.
/// Matches `nfua-taskbar-rs/src/logo_patterns.rs::SquareSpec`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartSquareSpec {
    Base,
    Ink,
    Accent,
    Off,
    Color(Rgb),
}

impl StartSquareSpec {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let low = raw.trim().to_ascii_lowercase();
        match low.as_str() {
            "base" => Ok(Self::Base),
            "ink" => Ok(Self::Ink),
            "accent" => Ok(Self::Accent),
            "off" => Ok(Self::Off),
            "red" => Ok(Self::Color((0xe8, 0x11, 0x23))),
            "green" => Ok(Self::Color((0x16, 0xc6, 0x0c))),
            "blue" => Ok(Self::Color(NFUA_LOGO_BLUE)),
            "yellow" => Ok(Self::Color(NFUA_LOGO_YELLOW)),
            _ => shell_theme::hex_to_rgb(&low)
                .map(Self::Color)
                .ok_or_else(|| format!("'{raw}' is not #rrggbb / ink / accent / off / base")),
        }
    }

    pub fn to_json_str(self) -> String {
        match self {
            Self::Base => "base".into(),
            Self::Ink => "ink".into(),
            Self::Accent => "accent".into(),
            Self::Off => "off".into(),
            Self::Color(c) => rgb_to_hex(c),
        }
    }

    #[allow(dead_code)]
    pub fn short_tag(self) -> &'static str {
        match self {
            Self::Base => "BASE",
            Self::Ink => "INK",
            Self::Accent => "ACC",
            Self::Off => "OFF",
            Self::Color(_) => "",
        }
    }

    pub fn resolve_rgb(
        self,
        ink: Rgb,
        accent: Rgb,
        base_rgb: Option<Rgb>,
        off_dark: bool,
        dark_bar: bool,
    ) -> Option<Rgb> {
        let off_col: Rgb = if dark_bar {
            (0x44, 0x44, 0x44)
        } else {
            (0x90, 0x90, 0x90)
        };
        match self {
            Self::Base => base_rgb,
            Self::Ink => Some(ink),
            Self::Accent => Some(accent),
            Self::Off => {
                if off_dark {
                    Some(off_col)
                } else {
                    None
                }
            }
            Self::Color(c) => Some(c),
        }
    }
}

/// Active brush tool for left-click cell painting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartBrush {
    Color(Rgb),
    Accent,
    Ink,
    Base,
    Off,
}

impl StartBrush {
    pub fn as_square(self) -> StartSquareSpec {
        match self {
            Self::Color(c) => StartSquareSpec::Color(c),
            Self::Accent => StartSquareSpec::Accent,
            Self::Ink => StartSquareSpec::Ink,
            Self::Base => StartSquareSpec::Base,
            Self::Off => StartSquareSpec::Off,
        }
    }

    pub fn describe(self) -> String {
        match self {
            Self::Color(c) => {
                if let Some(&(name, _)) = QUICK_SWATCHES.iter().find(|&&(_, sw)| sw == c) {
                    i18n::tr(name).to_string()
                } else {
                    rgb_to_hex(c).to_ascii_uppercase()
                }
            }
            Self::Accent => i18n::tr("System Accent").into(),
            Self::Ink => i18n::tr("Auto Ink").into(),
            Self::Base => i18n::tr("Default").into(),
            Self::Off => i18n::tr("Erase").into(),
        }
    }
}

/// Hover / Pattern glow color specifier (`"accent"` or `"#rrggbb"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartGlowColour {
    Accent,
    Fixed(Rgb),
}

impl StartGlowColour {
    pub fn parse(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("accent") {
            Self::Accent
        } else if let Some(rgb) = shell_theme::hex_to_rgb(raw.trim()) {
            Self::Fixed(rgb)
        } else {
            Self::Accent
        }
    }

    pub fn to_json_str(self) -> String {
        match self {
            Self::Accent => "accent".into(),
            Self::Fixed(c) => rgb_to_hex(c),
        }
    }

    pub fn resolve_rgb(self, accent: Rgb) -> Rgb {
        match self {
            Self::Accent => accent,
            Self::Fixed(c) => c,
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::Accent => i18n::tr("Auto Accent").into(),
            Self::Fixed((0x38, 0xbd, 0xf8)) => i18n::tr("Sky Blue").into(),
            Self::Fixed((0xff, 0xd7, 0x00)) => i18n::tr("Gold").into(),
            Self::Fixed((0xff, 0xd5, 0x00)) => i18n::tr("Wheat Gold").into(),
            Self::Fixed((0xff, 0x2a, 0x3c)) => i18n::tr("Crimson").into(),
            Self::Fixed((0x16, 0xc6, 0x0c)) => i18n::tr("Emerald").into(),
            Self::Fixed((0xa8, 0x55, 0xf7)) => i18n::tr("Violet").into(),
            Self::Fixed((0xf4, 0x72, 0xb6)) => i18n::tr("Sakura").into(),
            Self::Fixed((0xff, 0x7a, 0x00)) => i18n::tr("Amber").into(),
            Self::Fixed((0xe7, 0x6f, 0x51)) => i18n::tr("Terracotta").into(),
            Self::Fixed((0xff, 0x2e, 0x93)) => i18n::tr("Synth Pink").into(),
            Self::Fixed((0xe2, 0xe8, 0xf0)) => i18n::tr("Frost").into(),
            Self::Fixed(c) => rgb_to_hex(c).to_ascii_uppercase(),
        }
    }
}

/// Pattern animation mode supported by `logo-patterns.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartLogoAnim {
    None,
    Pulse,
    Breathe,
}

impl StartLogoAnim {
    pub const ALL: [Self; 3] = [Self::None, Self::Pulse, Self::Breathe];

    pub fn from_str(s: &str) -> Self {
        match s.trim() {
            "pulse" => Self::Pulse,
            "breathe" => Self::Breathe,
            _ => Self::None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Pulse => "pulse",
            Self::Breathe => "breathe",
        }
    }

    pub fn label(self) -> &'static str {
        i18n::tr(match self {
            Self::None => "Off",
            Self::Pulse => "Pulse",
            Self::Breathe => "Breathe",
        })
    }
}

/// Interactive state simulated inside the 1:1 Taskbar Preview Strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewOverlay {
    Idle,
    Hover,
    Clock,
    Game,
    Mic,
    Cam,
    CpuLoad,
}

impl PreviewOverlay {
    #[allow(dead_code)]
    pub const ALL: [Self; 7] = [
        Self::Idle,
        Self::Hover,
        Self::Clock,
        Self::Game,
        Self::Mic,
        Self::Cam,
        Self::CpuLoad,
    ];

    pub const FRIENDLY: [Self; 5] = [
        Self::Idle,
        Self::Hover,
        Self::Clock,
        Self::Mic,
        Self::Game,
    ];

    pub fn label(self) -> &'static str {
        i18n::tr(match self {
            Self::Idle => "Normal",
            Self::Hover => "Hover",
            Self::Clock => "Timer",
            Self::Game => "Game",
            Self::Mic => "Recording",
            Self::Cam => "Camera",
            Self::CpuLoad => "CPU",
        })
    }

    pub fn preview_caption(
        self,
        logo_effects: bool,
        anim: StartLogoAnim,
        hover_glow: bool,
    ) -> &'static str {
        i18n::tr(match self {
            Self::Idle => match anim {
                StartLogoAnim::Pulse => "Default appearance with a gentle pulse",
                StartLogoAnim::Breathe => "Default appearance with a soft breathing glow",
                StartLogoAnim::None => "Default taskbar appearance",
            },
            Self::Hover => {
                if !logo_effects {
                    "Hovering over Start (turn on Live Reactions to show glow)"
                } else if hover_glow {
                    "Pointer hovering over Start with soft glow"
                } else {
                    "Pointer hovering over Start"
                }
            }
            Self::Clock => {
                if logo_effects {
                    "Active timer progress ring around the center square"
                } else {
                    "Turn on Live Reactions to preview timer progress"
                }
            }
            Self::Mic => {
                if logo_effects {
                    "Red center indicator while mic or recording is active"
                } else {
                    "Turn on Live Reactions to preview recording indicator"
                }
            }
            Self::Game => {
                if logo_effects {
                    "Green highlight while a game is running"
                } else {
                    "Turn on Live Reactions to preview gaming indicator"
                }
            }
            Self::Cam => "Camera active indicator",
            Self::CpuLoad => "System activity meter",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartRuleBy {
    Process,
    Exe,
    WmClass,
}

impl StartRuleBy {
    pub const ALL: [Self; 3] = [Self::Process, Self::Exe, Self::WmClass];

    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "exe" => Self::Exe,
            "wm_class" => Self::WmClass,
            _ => Self::Process,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Process => "process",
            Self::Exe => "exe",
            Self::WmClass => "wm_class",
        }
    }

    pub fn label(self) -> &'static str {
        i18n::tr(match self {
            Self::Process => "App Name",
            Self::Exe => "Command",
            Self::WmClass => "Window",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartRuleWhen {
    Running,
    Front,
}

impl StartRuleWhen {
    pub fn parse(s: &str) -> Self {
        if s.trim() == "front" {
            Self::Front
        } else {
            Self::Running
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Front => "front",
        }
    }

    pub fn label(self) -> &'static str {
        i18n::tr(match self {
            Self::Running => "When app is running",
            Self::Front => "When window is active",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartLogoRule {
    pub by: StartRuleBy,
    pub value: String,
    pub when: StartRuleWhen,
    pub pattern: String,
    pub enabled: bool,
}

/// Curated 12 quick color swatches arranged right beside the 3×3 painter grid.
pub const QUICK_SWATCHES: &[(&str, Rgb)] = &[
    ("White", (0xff, 0xff, 0xff)),
    ("Sky", NFUA_LOGO_BLUE),
    ("Azure", (0x00, 0x78, 0xd7)),
    ("Gold", NFUA_LOGO_YELLOW),
    ("UA Blue", (0x00, 0x5b, 0xbb)),
    ("Crimson", (0xff, 0x2a, 0x3c)),
    ("Amber", (0xd9, 0x6b, 0x43)),
    ("Emerald", (0x16, 0xc6, 0x0c)),
    ("Teal", (0x00, 0x80, 0x80)),
    ("Violet", (0x9b, 0x5d, 0xe5)),
    ("Sakura", (0xf4, 0x72, 0xb6)),
    ("Ink", (0x18, 0x18, 0x18)),
];

pub const HOVER_GLOW_CYCLE: &[StartGlowColour] = &[
    StartGlowColour::Accent,
    StartGlowColour::Fixed((0xff, 0x2a, 0x3c)),
    StartGlowColour::Fixed(NFUA_LOGO_BLUE),
    StartGlowColour::Fixed(NFUA_LOGO_YELLOW),
    StartGlowColour::Fixed((0x16, 0xc6, 0x0c)),
    StartGlowColour::Fixed((0xa8, 0x55, 0xf7)),
    StartGlowColour::Fixed((0xf4, 0x72, 0xb6)),
    StartGlowColour::Fixed((0xff, 0x7a, 0x00)),
];

#[derive(Debug, Clone, Copy)]
pub struct StartRuleExample {
    pub label: &'static str,
    pub by: StartRuleBy,
    pub value: &'static str,
    pub preset_idx: usize,
}

pub const RULE_EXAMPLES: &[StartRuleExample] = &[
    StartRuleExample {
        label: "OBS → Crimson",
        by: StartRuleBy::Process,
        value: "obs",
        preset_idx: 3, // Crimson Esports
    },
    StartRuleExample {
        label: "Steam → Emerald",
        by: StartRuleBy::Process,
        value: "steam",
        preset_idx: 4, // Emerald Matrix
    },
    StartRuleExample {
        label: "Discord → Neon",
        by: StartRuleBy::WmClass,
        value: "discord",
        preset_idx: 6, // Neon Cyberpunk
    },
];

#[derive(Debug, Clone)]
pub struct StartLogoPreset {
    #[allow(dead_code)]
    pub id: &'static str,
    pub name: &'static str,
    pub tagline: &'static str,
    pub squares: [StartSquareSpec; 9],
    pub off_dark: bool,
    pub hover_glow: bool,
    pub glow_colour: StartGlowColour,
    pub glow_strength: u8,
    pub glow_pulse: bool,
    pub anim: StartLogoAnim,
    pub period_ms: u32,
    pub config_pattern: &'static str,
    pub config_colours: &'static str,
}

const fn c(r: u8, g: u8, b: u8) -> StartSquareSpec {
    StartSquareSpec::Color((r, g, b))
}

pub const START_LOGO_PRESETS: &[StartLogoPreset] = &[
    StartLogoPreset {
        id: "classic-crisp-white",
        name: "Classic Crisp White",
        tagline: "Adapts to bar theme",
        squares: [StartSquareSpec::Ink; 9],
        off_dark: false,
        hover_glow: false,
        glow_colour: StartGlowColour::Accent,
        glow_strength: 60,
        glow_pulse: false,
        anim: StartLogoAnim::None,
        period_ms: 2400,
        config_pattern: "all",
        config_colours: "mono",
    },
    StartLogoPreset {
        id: "nfua-sky-gold",
        name: "NFUA Sky & Gold",
        tagline: "Signature sky & gold",
        squares: [
            c(0x38, 0xbd, 0xf8),
            c(0x38, 0xbd, 0xf8),
            c(0x38, 0xbd, 0xf8),
            c(0x38, 0xbd, 0xf8),
            c(0xff, 0xd7, 0x00),
            c(0x38, 0xbd, 0xf8),
            c(0x38, 0xbd, 0xf8),
            c(0x38, 0xbd, 0xf8),
            c(0x38, 0xbd, 0xf8),
        ],
        off_dark: false,
        hover_glow: true,
        glow_colour: StartGlowColour::Fixed(NFUA_LOGO_BLUE),
        glow_strength: 75,
        glow_pulse: false,
        anim: StartLogoAnim::None,
        period_ms: 2400,
        config_pattern: "all",
        config_colours: "nfua",
    },
    StartLogoPreset {
        id: "ukrainian-flag",
        name: "Ukrainian Flag",
        tagline: "Azure & wheat gold",
        squares: [
            c(0x00, 0x78, 0xff),
            c(0x00, 0x78, 0xff),
            c(0x00, 0x78, 0xff),
            c(0x00, 0x78, 0xff),
            c(0x00, 0x78, 0xff),
            c(0x00, 0x78, 0xff),
            c(0xff, 0xd5, 0x00),
            c(0xff, 0xd5, 0x00),
            c(0xff, 0xd5, 0x00),
        ],
        off_dark: false,
        hover_glow: true,
        glow_colour: StartGlowColour::Fixed((0xff, 0xd5, 0x00)),
        glow_strength: 72,
        glow_pulse: false,
        anim: StartLogoAnim::None,
        period_ms: 2400,
        config_pattern: "all",
        config_colours: "ua-dual",
    },
    StartLogoPreset {
        id: "crimson-esports",
        name: "Crimson Esports",
        tagline: "Competitive red aura",
        squares: [
            c(0xff, 0x2a, 0x3c),
            c(0xff, 0x5e, 0x3a),
            c(0xff, 0x2a, 0x3c),
            c(0xff, 0x5e, 0x3a),
            c(0xff, 0xff, 0xff),
            c(0xff, 0x5e, 0x3a),
            c(0xff, 0x2a, 0x3c),
            c(0xff, 0x5e, 0x3a),
            c(0xff, 0x2a, 0x3c),
        ],
        off_dark: false,
        hover_glow: true,
        glow_colour: StartGlowColour::Fixed((0xff, 0x2a, 0x3c)),
        glow_strength: 92,
        glow_pulse: true,
        anim: StartLogoAnim::Pulse,
        period_ms: 1400,
        config_pattern: "all",
        config_colours: "esports",
    },
    StartLogoPreset {
        id: "emerald-matrix",
        name: "Emerald Matrix",
        tagline: "Pulsing emerald grid",
        squares: [
            c(0x06, 0x5f, 0x46),
            c(0x16, 0xc6, 0x0c),
            c(0x06, 0x5f, 0x46),
            c(0x16, 0xc6, 0x0c),
            c(0x6e, 0xe7, 0xb7),
            c(0x16, 0xc6, 0x0c),
            c(0x06, 0x5f, 0x46),
            c(0x16, 0xc6, 0x0c),
            c(0x06, 0x5f, 0x46),
        ],
        off_dark: true,
        hover_glow: true,
        glow_colour: StartGlowColour::Fixed((0x16, 0xc6, 0x0c)),
        glow_strength: 80,
        glow_pulse: true,
        anim: StartLogoAnim::Pulse,
        period_ms: 1600,
        config_pattern: "plus",
        config_colours: "mono",
    },
    StartLogoPreset {
        id: "warm-terracotta",
        name: "Warm Terracotta",
        tagline: "Cozy clay & cream",
        squares: [
            c(0xd9, 0x6b, 0x43),
            c(0xe7, 0x6f, 0x51),
            c(0xd9, 0x6b, 0x43),
            c(0xe7, 0x6f, 0x51),
            c(0xf7, 0xed, 0xe2),
            c(0xe7, 0x6f, 0x51),
            c(0xd9, 0x6b, 0x43),
            c(0xf4, 0xa2, 0x61),
            c(0xd9, 0x6b, 0x43),
        ],
        off_dark: false,
        hover_glow: true,
        glow_colour: StartGlowColour::Fixed((0xe7, 0x6f, 0x51)),
        glow_strength: 68,
        glow_pulse: false,
        anim: StartLogoAnim::Breathe,
        period_ms: 2800,
        config_pattern: "all",
        config_colours: "nfua",
    },
    StartLogoPreset {
        id: "neon-cyberpunk",
        name: "Neon Cyberpunk",
        tagline: "Cyan & synth magenta",
        squares: [
            c(0x00, 0xf5, 0xd4),
            c(0xff, 0x2e, 0x93),
            c(0x00, 0xf5, 0xd4),
            c(0xff, 0x2e, 0x93),
            c(0x9b, 0x5d, 0xe5),
            c(0xff, 0x2e, 0x93),
            c(0x00, 0xf5, 0xd4),
            c(0xff, 0x2e, 0x93),
            c(0x00, 0xf5, 0xd4),
        ],
        off_dark: false,
        hover_glow: true,
        glow_colour: StartGlowColour::Fixed((0xff, 0x2e, 0x93)),
        glow_strength: 92,
        glow_pulse: true,
        anim: StartLogoAnim::Breathe,
        period_ms: 1600,
        config_pattern: "all",
        config_colours: "esports",
    },
    StartLogoPreset {
        id: "sakura-rose",
        name: "Sakura Rose",
        tagline: "Pastel blossom tones",
        squares: [
            c(0xfb, 0xcf, 0xe8),
            c(0xf4, 0x72, 0xb6),
            c(0xfb, 0xcf, 0xe8),
            c(0xf4, 0x72, 0xb6),
            c(0xff, 0xf1, 0xf2),
            c(0xf4, 0x72, 0xb6),
            c(0xfb, 0xcf, 0xe8),
            c(0xfb, 0x71, 0x85),
            c(0xfb, 0xcf, 0xe8),
        ],
        off_dark: false,
        hover_glow: true,
        glow_colour: StartGlowColour::Fixed((0xf4, 0x72, 0xb6)),
        glow_strength: 70,
        glow_pulse: false,
        anim: StartLogoAnim::Breathe,
        period_ms: 3000,
        config_pattern: "all",
        config_colours: "mono",
    },
    StartLogoPreset {
        id: "monochrome-frost",
        name: "Monochrome Frost",
        tagline: "Frosted silver slate",
        squares: [
            c(0xf8, 0xfa, 0xfc),
            c(0xe2, 0xe8, 0xf0),
            c(0xf8, 0xfa, 0xfc),
            c(0xcb, 0xd5, 0xe1),
            c(0xff, 0xff, 0xff),
            c(0xcb, 0xd5, 0xe1),
            c(0x94, 0xa3, 0xb8),
            c(0xcb, 0xd5, 0xe1),
            c(0x94, 0xa3, 0xb8),
        ],
        off_dark: false,
        hover_glow: true,
        glow_colour: StartGlowColour::Fixed((0xe2, 0xe8, 0xf0)),
        glow_strength: 58,
        glow_pulse: false,
        anim: StartLogoAnim::None,
        period_ms: 2400,
        config_pattern: "all",
        config_colours: "mono",
    },
];

/// Returns true when the resolved 3×3 grid matches a white top row, blue middle row,
/// and red bottom row.
pub fn is_prohibited_tricolor_grid(resolved: &[Option<Rgb>; 9]) -> bool {
    let is_white_top = |c: Option<Rgb>| -> bool {
        let Some((r, g, b)) = c else {
            return false;
        };
        let (r, g, b) = (u16::from(r), u16::from(g), u16::from(b));
        let max_c = r.max(g).max(b);
        let min_c = r.min(g).min(b);
        r >= 195 && g >= 195 && b >= 195 && (max_c - min_c) <= 45
    };
    let is_blue_mid = |c: Option<Rgb>| -> bool {
        let Some((r, g, b)) = c else {
            return false;
        };
        let (r, g, b) = (u16::from(r), u16::from(g), u16::from(b));
        (b >= 110 && b >= r + 35 && b >= g + 10) || (b >= 140 && b > r + 45)
    };
    let is_red_bot = |c: Option<Rgb>| -> bool {
        let Some((r, g, b)) = c else {
            return false;
        };
        let (r, g, b) = (u16::from(r), u16::from(g), u16::from(b));
        r >= 140 && r >= g + 45 && r >= b + 45
    };

    resolved[0..3].iter().copied().all(is_white_top)
        && resolved[3..6].iter().copied().all(is_blue_mid)
        && resolved[6..9].iter().copied().all(is_red_bot)
}

/// Resolves every cell of a 3×3 pattern against `(dark_bar, accent)` and, if
/// `is_prohibited_tricolor_grid` matches, immediately inverts every cell's RGB
/// (`(255 - r, 255 - g, 255 - b)`, floored away from `#000000` so top cells stay visible)
/// into explicit `StartSquareSpec::Color` values. Returns `true` when inversion occurred.
pub fn sanitize_logo_tricolor_inversion(
    squares: &mut [StartSquareSpec; 9],
    off_dark: bool,
    dark_bar: bool,
    accent: Rgb,
) -> bool {
    let ink: Rgb = if dark_bar {
        (0xff, 0xff, 0xff)
    } else {
        (0x18, 0x18, 0x18)
    };
    let resolved: [Option<Rgb>; 9] = std::array::from_fn(|i| {
        squares[i].resolve_rgb(ink, accent, Some(ink), off_dark, dark_bar)
    });
    if !is_prohibited_tricolor_grid(&resolved) {
        return false;
    }
    for (sq, col_opt) in squares.iter_mut().zip(resolved.iter()) {
        if let Some((r, g, b)) = *col_opt {
            let (mut ir, mut ig, mut ib) = (255 - r, 255 - g, 255 - b);
            // White (255,255,255) inverts to #000000 which would be invisible on dark panels;
            // lift near-black inverted cells to visible slate grey (#282828+).
            if ir < 0x24 && ig < 0x24 && ib < 0x24 {
                ir = ir.max(0x28);
                ig = ig.max(0x28);
                ib = ib.max(0x28);
            }
            *sq = StartSquareSpec::Color((ir, ig, ib));
        }
    }
    true
}

fn sanitize_pattern_json_value(pval: &Value, dark_bar: bool, accent: Rgb) -> Value {
    let Some(po) = pval.as_object() else {
        return pval.clone();
    };
    let Some(arr) = po.get("squares").and_then(Value::as_array) else {
        return pval.clone();
    };
    if arr.len() != 9 {
        return pval.clone();
    }
    let mut parsed = [StartSquareSpec::Base; 9];
    for (i, v) in arr.iter().enumerate() {
        let Some(spec) = v.as_str().and_then(|s| StartSquareSpec::parse(s).ok()) else {
            return pval.clone();
        };
        parsed[i] = spec;
    }
    let off_dark = po.get("off").and_then(Value::as_str) == Some("dark");
    if !sanitize_logo_tricolor_inversion(&mut parsed, off_dark, dark_bar, accent) {
        return pval.clone();
    }
    let mut out = po.clone();
    let sq_json: Vec<Value> = parsed.iter().map(|s| json!(s.to_json_str())).collect();
    out.insert("squares".into(), Value::Array(sq_json));
    Value::Object(out)
}

/// Full editable state for the Start Button Designer page.
#[derive(Debug, Clone)]
pub struct StartLogoState {
    pub squares: [StartSquareSpec; 9],
    pub brush: StartBrush,
    pub custom_hex: String,
    pub selected_preset: Option<usize>,
    pub pattern_id: String,
    pub pattern_name: String,
    pub off_dark: bool,
    // Hover & base taskbar settings (`taskbar/config.json`)
    pub hover_glow: bool,
    pub hover_glow_colour: StartGlowColour,
    pub hover_glow_strength: u8,
    pub hover_glow_pulse: bool,
    pub preset_glow: bool,
    pub logo_effects: bool,
    pub logo_size_px: i32,
    pub bar_is_modern: bool,
    // Dynamic pattern glow & animation (`logo-patterns.json`)
    pub pattern_glow_on: bool,
    pub pattern_glow_size: u8,
    pub anim: StartLogoAnim,
    pub period_ms: u32,
    // Rule binding inside `logo-patterns.json`
    pub bind_rule_enabled: bool,
    pub rule_by: StartRuleBy,
    pub rule_value: String,
    pub rule_when: StartRuleWhen,
    // Preserved file entries so applying never clobbers unrelated patterns/rules
    pub existing_patterns: BTreeMap<String, Value>,
    pub existing_rules: Vec<StartLogoRule>,
    // Preview controls
    pub preview_overlay: PreviewOverlay,
    pub preview_phase: f32,
    pub preview_bar_dark: Option<bool>,
    pub dirty: bool,
    pub status: String,
}

impl Default for StartLogoState {
    fn default() -> Self {
        let p = &START_LOGO_PRESETS[1]; // NFUA Sky & Gold canonical default
        Self {
            squares: p.squares,
            brush: StartBrush::Color(NFUA_LOGO_BLUE),
            custom_hex: rgb_to_hex(NFUA_LOGO_BLUE),
            selected_preset: Some(1),
            pattern_id: STUDIO_PATTERN_ID.into(),
            pattern_name: STUDIO_PATTERN_NAME.into(),
            off_dark: p.off_dark,
            hover_glow: p.hover_glow,
            hover_glow_colour: p.glow_colour,
            hover_glow_strength: p.glow_strength,
            hover_glow_pulse: p.glow_pulse,
            preset_glow: true,
            logo_effects: true,
            logo_size_px: 24,
            bar_is_modern: false,
            pattern_glow_on: true,
            pattern_glow_size: 85,
            anim: p.anim,
            period_ms: p.period_ms,
            bind_rule_enabled: false,
            rule_by: StartRuleBy::Process,
            rule_value: "steam".into(),
            rule_when: StartRuleWhen::Running,
            existing_patterns: BTreeMap::new(),
            existing_rules: Vec::new(),
            preview_overlay: PreviewOverlay::Idle,
            preview_phase: 0.65,
            preview_bar_dark: None,
            dirty: false,
            status: String::new(),
        }
    }
}

impl StartLogoState {
    pub fn load() -> Self {
        Self::load_from_paths(&taskbar_config_path(), &logo_patterns_path())
    }

    pub fn load_from_paths(cfg_path: &Path, patterns_path: &Path) -> Self {
        let mut st = Self::default();

        // 1. Read `taskbar/config.json` `start.*` settings
        let cfg = config::read(cfg_path);
        if let Some(style_s) = cfg.get("style").and_then(Value::as_str) {
            st.bar_is_modern = style_s == "modern";
        }
        let start_obj = cfg.get("start").and_then(Value::as_object);
        let base_pat = start_obj
            .and_then(|o| o.get("logo_pattern").and_then(Value::as_str))
            .unwrap_or("all");
        let base_col = start_obj
            .and_then(|o| o.get("logo_colours").and_then(Value::as_str))
            .unwrap_or("nfua");
        st.squares = squares_from_base_config(base_pat, base_col);
        if let Some(o) = start_obj {
            if let Some(he) = o.get("hover_effect").and_then(Value::as_str) {
                st.hover_glow = he == "glow";
            }
            if let Some(gc) = o.get("glow_colour").and_then(Value::as_str) {
                st.hover_glow_colour = StartGlowColour::parse(gc);
            }
            if let Some(gs) = o.get("glow_strength").and_then(Value::as_i64) {
                st.hover_glow_strength = gs.clamp(0, 100) as u8;
            }
            if let Some(gp) = o.get("glow_pulse").and_then(Value::as_bool) {
                st.hover_glow_pulse = gp;
            }
            if let Some(pg) = o.get("preset_glow").and_then(Value::as_bool) {
                st.preset_glow = pg;
            }
            if let Some(le) = o.get("logo_effects").and_then(Value::as_bool) {
                st.logo_effects = le;
            }
            if let Some(sz) = o.get("logo").and_then(Value::as_i64) {
                st.logo_size_px = sz.clamp(12, 36) as i32;
            }
        }

        // 2. Read `taskbar/logo-patterns.json`
        if let Ok(raw) = fs::read_to_string(patterns_path) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(pmap) = val.get("patterns").and_then(Value::as_object) {
                    for (pid, pval) in pmap {
                        st.existing_patterns.insert(pid.clone(), pval.clone());
                    }
                    // Load studio-custom if present, or fall back to first custom pattern only if
                    // user explicitly had one saved as active/studio-custom.
                    if let Some(custom_val) = pmap.get(STUDIO_PATTERN_ID).and_then(Value::as_object) {
                        st.load_pattern_obj(STUDIO_PATTERN_ID, custom_val);
                    }
                }
                if let Some(rarr) = val.get("rules").and_then(Value::as_array) {
                    for rv in rarr {
                        if let Some(rule) = parse_rule(rv) {
                            if rule.pattern == st.pattern_id {
                                st.bind_rule_enabled = rule.enabled;
                                st.rule_by = rule.by;
                                st.rule_value = rule.value.clone();
                                st.rule_when = rule.when;
                            }
                            st.existing_rules.push(rule);
                        }
                    }
                }
            }
        }
        let (dark_bar, accent) = st.effective_bar_theme();
        let snap = shell_theme::current_theme();
        let shell_dark = snap.shell_mode == shell_theme::ThemeMode::Dark;
        sanitize_logo_tricolor_inversion(&mut st.squares, st.off_dark, dark_bar, accent);
        sanitize_logo_tricolor_inversion(&mut st.squares, st.off_dark, shell_dark, accent);
        for pval in st.existing_patterns.values_mut() {
            let s1 = sanitize_pattern_json_value(pval, dark_bar, accent);
            *pval = sanitize_pattern_json_value(&s1, shell_dark, accent);
        }
        st.sync_selected_preset();
        st
    }

    fn load_pattern_obj(&mut self, pid: &str, po: &Map<String, Value>) {
        self.pattern_id = pid.to_string();
        if let Some(n) = po.get("name").and_then(Value::as_str) {
            if !n.trim().is_empty() {
                self.pattern_name = n.trim().to_string();
            }
        }
        if let Some(arr) = po.get("squares").and_then(Value::as_array) {
            if arr.len() == 9 {
                let mut parsed = self.squares;
                let mut ok = true;
                for (i, v) in arr.iter().enumerate() {
                    if let Some(spec) = v.as_str().and_then(|s| StartSquareSpec::parse(s).ok()) {
                        parsed[i] = spec;
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    self.squares = parsed;
                }
            }
        }
        self.off_dark = po.get("off").and_then(Value::as_str) == Some("dark");
        if let Some(go) = po.get("glow").and_then(Value::as_object) {
            self.pattern_glow_on = true;
            if let Some(c) = go.get("colour").and_then(Value::as_str) {
                self.hover_glow_colour = StartGlowColour::parse(c);
            }
            if let Some(s) = go.get("strength").and_then(Value::as_u64) {
                self.hover_glow_strength = s.min(100) as u8;
            }
            if let Some(sz) = go.get("size").and_then(Value::as_u64) {
                self.pattern_glow_size = sz.clamp(40, 100) as u8;
            }
        } else {
            self.pattern_glow_on = false;
        }
        self.anim = po
            .get("anim")
            .and_then(Value::as_str)
            .map(StartLogoAnim::from_str)
            .unwrap_or(StartLogoAnim::None);
        if let Some(ms) = po.get("period_ms").and_then(Value::as_u64) {
            self.period_ms = ms.clamp(600, 10_000) as u32;
        }
    }

    fn effective_bar_theme(&self) -> (bool, Rgb) {
        let snap = shell_theme::current_theme();
        let dark_bar = self
            .preview_bar_dark
            .unwrap_or(snap.shell_mode == shell_theme::ThemeMode::Dark);
        let accent = shell_theme::hex_to_rgb(&snap.accent).unwrap_or((0x00, 0x78, 0xd7));
        (dark_bar, accent)
    }

    fn sanitize_squares_for_apply(&self) -> [StartSquareSpec; 9] {
        let mut out = self.squares;
        let (_, accent) = self.effective_bar_theme();
        sanitize_logo_tricolor_inversion(&mut out, self.off_dark, true, accent);
        sanitize_logo_tricolor_inversion(&mut out, self.off_dark, false, accent);
        for sq in &mut out {
            if *sq == StartSquareSpec::Color((0x00, 0x00, 0x00)) {
                *sq = StartSquareSpec::Color((0x28, 0x28, 0x28));
            }
        }
        out
    }

    pub fn sync_selected_preset(&mut self) {
        self.selected_preset = START_LOGO_PRESETS
            .iter()
            .position(|p| p.squares == self.squares);
    }

    pub fn paint_cell(&mut self, idx: usize) {
        if idx < 9 {
            self.squares[idx] = self.brush.as_square();
            let (dark_bar, accent) = self.effective_bar_theme();
            if sanitize_logo_tricolor_inversion(&mut self.squares, self.off_dark, dark_bar, accent) {
                self.status = i18n::tr_dyn("Auto-inverted pattern colors.").into_owned();
            }
            self.dirty = true;
            self.sync_selected_preset();
        }
    }

    pub fn dim_or_off_cell(&mut self, idx: usize) {
        if idx < 9 {
            self.squares[idx] = if self.squares[idx] == StartSquareSpec::Off {
                StartSquareSpec::Base
            } else {
                StartSquareSpec::Off
            };
            let (dark_bar, accent) = self.effective_bar_theme();
            if sanitize_logo_tricolor_inversion(&mut self.squares, self.off_dark, dark_bar, accent) {
                self.status = i18n::tr_dyn("Auto-inverted pattern colors.").into_owned();
            }
            self.dirty = true;
            self.sync_selected_preset();
        }
    }

    pub fn fill_all(&mut self) {
        let sq = self.brush.as_square();
        self.squares = [sq; 9];
        let (dark_bar, accent) = self.effective_bar_theme();
        sanitize_logo_tricolor_inversion(&mut self.squares, self.off_dark, dark_bar, accent);
        self.dirty = true;
        self.sync_selected_preset();
    }

    pub fn mirror_horizontal(&mut self) {
        self.squares.swap(0, 2);
        self.squares.swap(3, 5);
        self.squares.swap(6, 8);
        let (dark_bar, accent) = self.effective_bar_theme();
        if sanitize_logo_tricolor_inversion(&mut self.squares, self.off_dark, dark_bar, accent) {
            self.status = i18n::tr_dyn("Auto-inverted pattern colors.").into_owned();
        }
        self.dirty = true;
        self.sync_selected_preset();
    }

    pub fn reset_to_default(&mut self) {
        self.apply_preset_index(1); // NFUA Sky & Gold
        self.preset_glow = true;
        self.logo_effects = true;
        self.off_dark = false;
        self.pattern_glow_on = START_LOGO_PRESETS[1].hover_glow;
        self.hover_glow_pulse = START_LOGO_PRESETS[1].glow_pulse;
        self.anim = StartLogoAnim::None;
        self.period_ms = 2400;
        self.preview_overlay = PreviewOverlay::Idle;
    }

    pub fn cycle_hover_color(&mut self) -> StartGlowColour {
        let idx = HOVER_GLOW_CYCLE
            .iter()
            .position(|c| *c == self.hover_glow_colour)
            .map(|i| (i + 1) % HOVER_GLOW_CYCLE.len())
            .unwrap_or(0);
        let next = HOVER_GLOW_CYCLE[idx];
        self.hover_glow_colour = next;
        self.hover_glow = true;
        self.pattern_glow_on = true;
        self.dirty = true;
        next
    }

    pub fn apply_preset_index(&mut self, idx: usize) {
        let Some(p) = START_LOGO_PRESETS.get(idx) else {
            return;
        };
        self.squares = p.squares;
        self.off_dark = p.off_dark;
        self.hover_glow = p.hover_glow;
        self.hover_glow_colour = p.glow_colour;
        self.hover_glow_strength = p.glow_strength;
        self.hover_glow_pulse = p.glow_pulse;
        self.pattern_glow_on = p.hover_glow;
        self.anim = p.anim;
        self.period_ms = p.period_ms;
        self.selected_preset = Some(idx);
        self.pattern_name = p.name.to_string();
        // Set brush to match the center highlight square so immediate cell edits feel harmonious
        match p.squares[4] {
            StartSquareSpec::Color(rgb) => {
                self.brush = StartBrush::Color(rgb);
                self.custom_hex = rgb_to_hex(rgb);
            }
            StartSquareSpec::Accent => self.brush = StartBrush::Accent,
            StartSquareSpec::Ink => self.brush = StartBrush::Ink,
            StartSquareSpec::Base => self.brush = StartBrush::Base,
            StartSquareSpec::Off => self.brush = StartBrush::Off,
        }
        self.dirty = true;
    }

    /// Derive the closest `taskbar/config.json` (`start.logo_pattern`, `start.logo_colours`) pair.
    pub fn infer_base_pattern_and_colours(&self) -> (&'static str, &'static str) {
        let mask: String = self
            .squares
            .iter()
            .map(|s| if *s == StartSquareSpec::Off { '0' } else { '1' })
            .collect();
        let pat = match mask.as_str() {
            "010111010" => "plus",
            "010101010" => "crosshair",
            "101010101" => "x",
            "101000101" => "corners",
            "111101111" => "ring",
            "000010000" => "centre",
            _ => "all",
        };
        if let Some(idx) = self.selected_preset {
            if let Some(p) = START_LOGO_PRESETS.get(idx) {
                return (p.config_pattern, p.config_colours);
            }
        }
        if self
            .squares
            .iter()
            .all(|s| matches!(s, StartSquareSpec::Ink | StartSquareSpec::Base | StartSquareSpec::Off))
        {
            return (pat, "mono");
        }
        let non_off_eq = |i: usize, rgb: Rgb| self.squares[i] == StartSquareSpec::Color(rgb);
        if non_off_eq(4, NFUA_LOGO_YELLOW) && non_off_eq(0, NFUA_LOGO_BLUE) {
            return (pat, "nfua");
        }
        if self.squares[0] == StartSquareSpec::Color((0x00, 0x78, 0xff))
            && self.squares[6] == StartSquareSpec::Color((0xff, 0xd5, 0x00))
        {
            return (pat, "ua-dual");
        }
        (pat, "nfua")
    }

    /// Build the exact `logo-patterns.json` contract v1 document, preserving unrelated entries.
    pub fn build_logo_patterns_doc(&self) -> Value {
        let (dark_bar, accent) = self.effective_bar_theme();
        let snap = shell_theme::current_theme();
        let shell_dark = snap.shell_mode == shell_theme::ThemeMode::Dark;
        let mut patterns_map = BTreeMap::new();
        for (k, v) in &self.existing_patterns {
            let s1 = sanitize_pattern_json_value(v, dark_bar, accent);
            patterns_map.insert(k.clone(), sanitize_pattern_json_value(&s1, shell_dark, accent));
        }
        let pid = if id_ok(&self.pattern_id) && !self.pattern_id.starts_with("builtin:") {
            self.pattern_id.clone()
        } else {
            STUDIO_PATTERN_ID.to_string()
        };
        let name_clean: String = if self.pattern_name.trim().is_empty() {
            STUDIO_PATTERN_NAME.into()
        } else {
            self.pattern_name.trim().chars().take(60).collect()
        };
        let safe_squares = self.sanitize_squares_for_apply();
        let sq_json: Vec<Value> = safe_squares
            .iter()
            .map(|s| json!(s.to_json_str()))
            .collect();
        let glow_val = if self.pattern_glow_on {
            json!({
                "colour": self.hover_glow_colour.to_json_str(),
                "strength": self.hover_glow_strength.min(100),
                "size": self.pattern_glow_size.clamp(40, 100),
            })
        } else {
            Value::Null
        };
        patterns_map.insert(
            pid.clone(),
            json!({
                "name": name_clean,
                "squares": sq_json,
                "off": if self.off_dark { "dark" } else { "hidden" },
                "glow": glow_val,
                "anim": self.anim.as_str(),
                "period_ms": self.period_ms.clamp(600, 10_000),
            }),
        );

        // Preserve unrelated rules and update/append our optional studio rule binding.
        let mut rules_out = Vec::new();
        let mut inserted_studio_rule = false;
        let clean_rule_val = self.rule_value.trim().to_lowercase();
        for r in &self.existing_rules {
            if r.pattern == pid {
                if !clean_rule_val.is_empty() {
                    let updated = StartLogoRule {
                        by: self.rule_by,
                        value: clean_rule_val.clone(),
                        when: self.rule_when,
                        pattern: pid.clone(),
                        enabled: self.bind_rule_enabled,
                    };
                    rules_out.push(rule_to_json(&updated));
                    inserted_studio_rule = true;
                }
            } else {
                rules_out.push(rule_to_json(r));
            }
        }
        if !inserted_studio_rule && self.bind_rule_enabled && !clean_rule_val.is_empty() {
            let added = StartLogoRule {
                by: self.rule_by,
                value: clean_rule_val,
                when: self.rule_when,
                pattern: pid,
                enabled: true,
            };
            rules_out.push(rule_to_json(&added));
        }

        json!({
            "version": LOGO_PATTERNS_VERSION,
            "patterns": patterns_map,
            "rules": rules_out,
        })
    }

    /// Build the dotted updates map for `taskbar/config.json`, preserving all sibling keys.
    pub fn build_taskbar_config_patch(&self) -> Map<String, Value> {
        let safe_squares = self.sanitize_squares_for_apply();
        let (logo_pattern, logo_colours) = if safe_squares == self.squares {
            self.infer_base_pattern_and_colours()
        } else {
            let mut tmp = self.clone();
            tmp.squares = safe_squares;
            tmp.sync_selected_preset();
            tmp.infer_base_pattern_and_colours()
        };
        let mut ch = Map::new();
        ch.insert("start.logo_pattern".into(), json!(logo_pattern));
        ch.insert("start.logo_colours".into(), json!(logo_colours));
        ch.insert(
            "start.hover_effect".into(),
            json!(if self.hover_glow { "glow" } else { "none" }),
        );
        ch.insert(
            "start.glow_colour".into(),
            json!(self.hover_glow_colour.to_json_str()),
        );
        ch.insert(
            "start.glow_strength".into(),
            json!(self.hover_glow_strength.min(100)),
        );
        ch.insert("start.glow_pulse".into(), json!(self.hover_glow_pulse));
        ch.insert("start.preset_glow".into(), json!(self.preset_glow));
        ch.insert("start.logo_effects".into(), json!(self.logo_effects));
        ch
    }

    /// Atomically write validated `logo-patterns.json` and merge-write `taskbar/config.json`.
    pub fn apply_to_paths(&self, cfg_path: &Path, patterns_path: &Path) -> Result<(), String> {
        let doc = self.build_logo_patterns_doc();
        validate_logo_patterns_doc(&doc).map_err(|errs| errs.join("; "))?;
        let Some(doc_obj) = doc.as_object() else {
            return Err("internal error: pattern doc is not an object".into());
        };
        if let Some(parent) = patterns_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", patterns_path.display()))?;
        }
        config::atomic_write_json(patterns_path, doc_obj)
            .map_err(|e| format!("{}: {e}", patterns_path.display()))?;

        let patch = self.build_taskbar_config_patch();
        config::merge_write(cfg_path, &patch, &[], true)
            .map_err(|e| format!("{}: {e}", cfg_path.display()))?;
        Ok(())
    }

    /// Gated live apply to real user config + best-effort `nfua-taskbar --reload`.
    pub fn apply_to_taskbar(&mut self) -> Result<String, String> {
        gate::check().map_err(|r| r.to_string())?;
        self.squares = self.sanitize_squares_for_apply();
        self.sync_selected_preset();
        let cfg_p = taskbar_config_path();
        let pat_p = logo_patterns_path();
        self.apply_to_paths(&cfg_p, &pat_p)?;
        // Refresh cached existing_patterns / rules after save
        let saved_doc = self.build_logo_patterns_doc();
        if let Some(pm) = saved_doc.get("patterns").and_then(Value::as_object) {
            self.existing_patterns = pm.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        }
        self.dirty = false;
        notify_taskbar_reload();
        let (pat, col) = self.infer_base_pattern_and_colours();
        Ok(format!(
            "Applied Start button ({pat}/{col}) to taskbar config & logo-patterns.json."
        ))
    }
}

pub fn taskbar_config_path() -> PathBuf {
    if let Ok(d) = env::var("NFUA_TASKBAR_CONFIG_DIR") {
        let t = d.trim();
        if !t.is_empty() {
            return PathBuf::from(t).join("config.json");
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("taskbar")
        .join("config.json")
}

pub fn logo_patterns_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_LOGO_PATTERNS") {
        let t = p.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    if let Ok(d) = env::var("NFUA_TASKBAR_CONFIG_DIR") {
        let t = d.trim();
        if !t.is_empty() {
            return PathBuf::from(t).join("logo-patterns.json");
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("taskbar")
        .join("logo-patterns.json")
}

fn is_daemon_notify_sandboxed() -> bool {
    if gate::check().is_err() {
        return true;
    }
    if env::var("NFUA_HARNESS")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return true;
    }
    paths::xdg_base(XdgKind::Config).starts_with("/tmp")
        || taskbar_config_path().starts_with("/tmp")
        || logo_patterns_path().starts_with("/tmp")
}

fn notify_taskbar_reload() {
    if is_daemon_notify_sandboxed() {
        return;
    }
    if let Some(cmd) = apply::find_command("nfua-taskbar") {
        std::thread::spawn(move || {
            let _ = Command::new(cmd)
                .arg("--reload")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
    }
}

fn id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn parse_rule(v: &Value) -> Option<StartLogoRule> {
    let o = v.as_object()?;
    let po = o.get("program")?.as_object()?;
    let by = po.get("by").and_then(Value::as_str).map(StartRuleBy::parse)?;
    let value = po.get("value").and_then(Value::as_str)?.trim().to_string();
    if value.is_empty() || value.len() > 260 {
        return None;
    }
    let when = o
        .get("when")
        .and_then(Value::as_str)
        .map(StartRuleWhen::parse)
        .unwrap_or(StartRuleWhen::Running);
    let pattern = o.get("pattern").and_then(Value::as_str)?.to_string();
    let enabled = o.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    Some(StartLogoRule {
        by,
        value,
        when,
        pattern,
        enabled,
    })
}

fn rule_to_json(r: &StartLogoRule) -> Value {
    json!({
        "program": {
            "by": r.by.as_str(),
            "value": r.value,
        },
        "when": r.when.as_str(),
        "pattern": r.pattern,
        "enabled": r.enabled,
    })
}

/// Validates a `logo-patterns.json` document identically to `nfua-taskbar-rs/src/logo_patterns.rs`.
pub fn validate_logo_patterns_doc(val: &Value) -> Result<(), Vec<String>> {
    let Some(obj) = val.as_object() else {
        return Err(vec!["top-level document must be an object".into()]);
    };
    let mut bad = Vec::new();
    if obj.get("version").and_then(Value::as_i64) != Some(LOGO_PATTERNS_VERSION) {
        bad.push(format!("version must be {LOGO_PATTERNS_VERSION}"));
    }
    let mut custom_ids = Vec::new();
    match obj.get("patterns") {
        None => {}
        Some(Value::Object(pmap)) => {
            for (pid, pval) in pmap {
                if !id_ok(pid) || pid.starts_with("builtin:") {
                    bad.push(format!("invalid pattern id '{pid}'"));
                    continue;
                }
                custom_ids.push(pid.clone());
                let Some(po) = pval.as_object() else {
                    bad.push(format!("pattern '{pid}' must be an object"));
                    continue;
                };
                if let Some(n) = po.get("name") {
                    if !matches!(n.as_str(), Some(s) if s.len() <= 60) {
                        bad.push(format!("pattern '{pid}': name > 60 chars"));
                    }
                }
                match po.get("squares").and_then(Value::as_array) {
                    Some(arr) if arr.len() == 9 => {
                        for (i, sv) in arr.iter().enumerate() {
                            if !sv
                                .as_str()
                                .map(|s| StartSquareSpec::parse(s).is_ok())
                                .unwrap_or(false)
                            {
                                bad.push(format!("pattern '{pid}': squares[{i}] invalid"));
                            }
                        }
                    }
                    _ => bad.push(format!("pattern '{pid}': squares must have 9 items")),
                }
                if let Some(off_v) = po.get("off") {
                    if !matches!(off_v.as_str(), Some("hidden" | "dark")) {
                        bad.push(format!("pattern '{pid}': off must be hidden or dark"));
                    }
                }
                match po.get("glow") {
                    None | Some(Value::Null) => {}
                    Some(Value::Object(go)) => {
                        let c_ok = go
                            .get("colour")
                            .and_then(Value::as_str)
                            .map(|s| s == "accent" || shell_theme::hex_to_rgb(s).is_some())
                            .unwrap_or(false);
                        if !c_ok {
                            bad.push(format!("pattern '{pid}': glow.colour invalid"));
                        }
                        if let Some(s) = go.get("strength") {
                            if !s.as_f64().map(|n| (0.0..=100.0).contains(&n)).unwrap_or(false) {
                                bad.push(format!("pattern '{pid}': glow.strength must be 0..=100"));
                            }
                        }
                        if let Some(sz) = go.get("size") {
                            if !sz.as_f64().map(|n| (40.0..=100.0).contains(&n)).unwrap_or(false) {
                                bad.push(format!("pattern '{pid}': glow.size must be 40..=100"));
                            }
                        }
                    }
                    _ => bad.push(format!("pattern '{pid}': glow must be null or object")),
                }
                if let Some(a) = po.get("anim") {
                    if !matches!(a.as_str(), Some("none" | "pulse" | "breathe")) {
                        bad.push(format!("pattern '{pid}': invalid anim"));
                    }
                }
                if let Some(ms) = po.get("period_ms") {
                    if !ms.as_i64().map(|n| (600..=10_000).contains(&n)).unwrap_or(false) {
                        bad.push(format!("pattern '{pid}': period_ms must be 600..=10000"));
                    }
                }
            }
        }
        _ => bad.push("patterns must be an object".into()),
    }
    const BUILTINS: &[&str] = &[
        "builtin:base",
        "builtin:clock",
        "builtin:preset-max-fps",
        "builtin:preset-max-smoothness",
        "builtin:preset-max-beauty",
        "builtin:game",
        "builtin:mic",
        "builtin:camera",
        "builtin:clock-ringing",
    ];
    match obj.get("rules") {
        None => {}
        Some(Value::Array(rarr)) => {
            for (idx, rv) in rarr.iter().enumerate() {
                let Some(rule) = parse_rule(rv) else {
                    bad.push(format!("rule {} has invalid fields", idx + 1));
                    continue;
                };
                if !custom_ids.contains(&rule.pattern)
                    && !BUILTINS.contains(&rule.pattern.as_str())
                {
                    bad.push(format!(
                        "rule {} references unknown pattern '{}'",
                        idx + 1,
                        rule.pattern
                    ));
                }
            }
        }
        _ => bad.push("rules must be an array".into()),
    }
    if bad.is_empty() {
        Ok(())
    } else {
        Err(bad)
    }
}

pub fn squares_from_base_config(pattern: &str, colours: &str) -> [StartSquareSpec; 9] {
    let mask = match pattern {
        "plus" => [false, true, false, true, true, true, false, true, false],
        "crosshair" => [false, true, false, true, false, true, false, true, false],
        "x" => [true, false, true, false, true, false, true, false, true],
        "corners" => [true, false, true, false, false, false, true, false, true],
        "ring" => [true, true, true, true, false, true, true, true, true],
        "centre" => [false, false, false, false, true, false, false, false, false],
        _ => [true; 9],
    };
    std::array::from_fn(|i| {
        if !mask[i] {
            return StartSquareSpec::Off;
        }
        match colours {
            "nfua" => {
                if i == 4 {
                    StartSquareSpec::Color(NFUA_LOGO_YELLOW)
                } else {
                    StartSquareSpec::Color(NFUA_LOGO_BLUE)
                }
            }
            "esports" => {
                if i == 4 {
                    StartSquareSpec::Color(NFUA_LOGO_BLUE)
                } else {
                    StartSquareSpec::Color((0x00, 0x78, 0xd7))
                }
            }
            "ua-dual" => {
                if i < 6 {
                    StartSquareSpec::Color((0x00, 0x78, 0xff))
                } else {
                    StartSquareSpec::Color((0xff, 0xd5, 0x00))
                }
            }
            "ua-left-flag" => match i {
                3 => StartSquareSpec::Color((0x00, 0x78, 0xff)),
                6 => StartSquareSpec::Color((0xff, 0xd5, 0x00)),
                _ => StartSquareSpec::Ink,
            },
            _ => StartSquareSpec::Ink,
        }
    })
}

/// Exact 1:4:1 grid geometry matching `nfua-taskbar-rs/src/glyphs.rs::logo_grid_geometry`.
pub fn logo_grid_geometry(n: i32) -> (i32, i32, i32) {
    let n = n.max(8);
    let u = n as f64 / 16.0;
    let mut best_err = f64::MAX;
    let mut best = (1, (n - 4) / 3, 1);
    for s in 1..=(n / 3) {
        for g in 1..n {
            let rest = n - 3 * s - 2 * g;
            if rest < 0 {
                break;
            }
            let m = rest / 2;
            let extra = rest % 2;
            let err = (s as f64 - 4.0 * u).abs() / 2.0
                + (g as f64 - u).abs()
                + (m as f64 + extra as f64 / 2.0 - u).abs()
                + 0.3 * extra as f64;
            if err < best_err - 1e-6 {
                best_err = err;
                best = (m, s, g);
            }
        }
    }
    best
}

/// Exact radial glow formula matching `nfua-taskbar-rs/src/glyphs.rs::draw_start_glow`.
pub fn draw_start_radial_glow(
    surf: &mut ShmSurface,
    bounds: [i32; 4],
    color: Rgb,
    strength: u8,
) {
    let peak = (strength.min(100) as f32) / 100.0;
    if peak <= 0.005 {
        return;
    }
    let [bx, by, bw, bh] = bounds;
    if bw < 4 || bh < 4 {
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let dst = surf.pixels_mut();
    let cx = bx as f32 + bw as f32 * 0.5;
    let cy = by as f32 + bh as f32 * 0.5;
    let rx = (bw as f32 * 0.5).max(1.0);
    let ry = (bh as f32 * 0.5).max(1.0);
    let y0 = by.max(0);
    let y1 = (by + bh).min(sh);
    let x0 = bx.max(0);
    let x1 = (bx + bw).min(sw);
    for py in y0..y1 {
        let dy = (py as f32 + 0.5 - cy) / ry;
        let dy2 = dy * dy;
        if dy2 >= 1.0 {
            continue;
        }
        for px in x0..x1 {
            let dx = (px as f32 + 0.5 - cx) / rx;
            let r2 = dx * dx + dy2;
            if r2 >= 1.0 {
                continue;
            }
            let f = (-2.6 * r2).exp() * (1.0 - r2).powf(1.5);
            let a = (peak * f * 255.0).round().clamp(0.0, 255.0) as u32;
            if a == 0 {
                continue;
            }
            let inv = 255 - a;
            let off = ((py * sw + px) as usize) * 4;
            dst[off] = ((color.2 as u32 * a + dst[off] as u32 * inv + 127) / 255) as u8;
            dst[off + 1] = ((color.1 as u32 * a + dst[off + 1] as u32 * inv + 127) / 255) as u8;
            dst[off + 2] = ((color.0 as u32 * a + dst[off + 2] as u32 * inv + 127) / 255) as u8;
            dst[off + 3] = 255;
        }
    }
}

/// Compute effective 9-cell RGBA colors and optional radial glow `(color, strength)` for the
/// current design under a given `PreviewOverlay`, bar theme polarity, accent, and animation phase.
pub fn resolve_effective_preview(
    st: &StartLogoState,
    dark_bar: bool,
    accent: Rgb,
) -> ([Option<Rgb>; 9], Option<(Rgb, u8)>) {
    let ink: Rgb = if dark_bar {
        (0xff, 0xff, 0xff)
    } else {
        (0x18, 0x18, 0x18)
    };
    let bar_bg: Rgb = if dark_bar {
        (0x10, 0x10, 0x10)
    } else {
        (0xee, 0xee, 0xee)
    };
    let safe_accent = shell_theme::ensure_visible_on_bg(accent, bar_bg, 3.5);
    let phase = st.preview_phase.clamp(0.0, 1.0);
    let anim_mul = match st.anim {
        StartLogoAnim::None => 1.0_f32,
        StartLogoAnim::Pulse => {
            let s = (phase * std::f32::consts::TAU).sin();
            0.35 + 0.65 * (0.5 + 0.5 * s)
        }
        StartLogoAnim::Breathe => {
            let s = (phase * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2).sin();
            0.45 + 0.55 * (0.5 + 0.5 * s)
        }
    };

    let mut cols: [Option<Rgb>; 9] = std::array::from_fn(|i| {
        st.squares[i].resolve_rgb(
            ink,
            safe_accent,
            Some(ink),
            st.off_dark,
            dark_bar,
        )
    });

    let mut glow: Option<(Rgb, u8)> = None;

    match st.preview_overlay {
        PreviewOverlay::Idle => {
            if st.logo_effects && st.pattern_glow_on {
                let raw_c = st.hover_glow_colour.resolve_rgb(safe_accent);
                let vis = shell_theme::ensure_visible_on_bg(raw_c, bar_bg, 3.0);
                let base_str = (st.hover_glow_strength as f32 * anim_mul).round() as u8;
                let adj_str = if dark_bar {
                    base_str
                } else {
                    ((u32::from(base_str) * 45) / 100) as u8
                };
                glow = Some((vis, adj_str));
            }
        }
        PreviewOverlay::Hover => {
            if st.logo_effects && st.hover_glow {
                let raw_c = st.hover_glow_colour.resolve_rgb(safe_accent);
                let vis = shell_theme::ensure_visible_on_bg(raw_c, bar_bg, 3.0);
                let pulse_mul = if st.hover_glow_pulse || st.anim != StartLogoAnim::None {
                    anim_mul
                } else {
                    1.0
                };
                let str_val = (st.hover_glow_strength as f32 * pulse_mul).round() as u8;
                let adj_str = if dark_bar {
                    str_val
                } else {
                    ((u32::from(str_val) * 45) / 100) as u8
                };
                glow = Some((vis, adj_str));
            }
        }
        PreviewOverlay::Clock => {
            if st.logo_effects {
                if phase >= 0.96 {
                    // `builtin:clock-ringing` alert
                    cols = [Some(safe_accent); 9];
                    glow = Some((safe_accent, if dark_bar { 85 } else { 42 }));
                } else {
                    // Perimeter progress clockwise `[0,1,2,5,8,7,6,3]` + gold center `#ffd400`
                    const RING: [usize; 8] = [0, 1, 2, 5, 8, 7, 6, 3];
                    let lit = ((phase * 8.0).ceil() as usize).clamp(1, 8);
                    cols[4] = Some((0xff, 0xd4, 0x00));
                    for (step, &idx) in RING.iter().enumerate() {
                        if step < lit {
                            cols[idx] = Some(safe_accent);
                        } else if st.off_dark {
                            cols[idx] = Some(if dark_bar { (0x44, 0x44, 0x44) } else { (0x90, 0x90, 0x90) });
                        } else {
                            cols[idx] = None;
                        }
                    }
                    glow = Some((safe_accent, if dark_bar { 55 } else { 28 }));
                }
            }
        }
        PreviewOverlay::Game => {
            if st.logo_effects {
                let g = (0x2b, 0xd9, 0x4a);
                cols = [
                    None,
                    Some(g),
                    None,
                    Some(g),
                    None,
                    Some(g),
                    None,
                    Some(g),
                    None,
                ];
                glow = Some((g, if dark_bar { 65 } else { 32 }));
            }
        }
        PreviewOverlay::Mic => {
            if st.logo_effects {
                cols[4] = Some((0xe8, 0x22, 0x2b));
                glow = Some(((0xe8, 0x22, 0x2b), if dark_bar { 60 } else { 30 }));
            }
        }
        PreviewOverlay::Cam => {
            if st.logo_effects {
                cols[3] = Some((0x00, 0x80, 0x80));
                cols[5] = Some((0x00, 0x80, 0x80));
                glow = Some(((0x00, 0x80, 0x80), if dark_bar { 60 } else { 30 }));
            }
        }
        PreviewOverlay::CpuLoad => {
            if st.logo_effects {
                let (c_bar, peak) = if phase < 0.4 {
                    ((0x16, 0xc6, 0x0c), 45)
                } else if phase < 0.75 {
                    ((0xf5, 0x9e, 0x0b), 68)
                } else {
                    ((0xff, 0x37, 0x4b), 88)
                };
                // Fill bottom-to-top bar columns according to load phase
                let rows_lit = if phase < 0.34 { 1 } else if phase < 0.67 { 2 } else { 3 };
                for r in 0..3 {
                    let row_from_bottom = 2 - r;
                    for col_i in 0..3 {
                        let idx = r * 3 + col_i;
                        if row_from_bottom < rows_lit {
                            cols[idx] = Some(c_bar);
                        } else {
                            cols[idx] = if st.off_dark {
                                Some(if dark_bar { (0x44, 0x44, 0x44) } else { (0x90, 0x90, 0x90) })
                            } else {
                                None
                            };
                        }
                    }
                }
                glow = Some((c_bar, if dark_bar { peak } else { peak / 2 }));
            }
        }
    }

    (cols, glow)
}

/// Draw a strict 90°-sharp-corner 3×3 Start emblem centered in `(cx, cy)` with pixel edge `size_px`.
/// Guarantees `rx = 0` (`fill_rect` only) for every single one of the 9 squares.
pub fn draw_sharp_3x3_logo(
    surf: &mut ShmSurface,
    cx: i32,
    cy: i32,
    size_px: i32,
    squares: &[Option<Rgb>; 9],
) {
    let n = size_px.max(8);
    let (m, sq, gap) = logo_grid_geometry(n);
    let x0 = cx - n / 2;
    let y0 = cy - n / 2;
    for r in 0..3 {
        for c in 0..3 {
            if let Some(col) = squares[r * 3 + c] {
                let rx = x0 + m + c as i32 * (sq + gap);
                let ry = y0 + m + r as i32 * (sq + gap);
                surf.fill_rect(rx, ry, sq, sq, col);
            }
        }
    }
}

/// Compute the interactive Start button bounds `[x, y, w, h]` inside a taskbar preview strip.
pub fn live_taskbar_start_bounds(strip_r: (i32, i32, i32, i32), mult: i32) -> [i32; 4] {
    let (sx, sy, _sw, sh) = strip_r;
    let mult = mult.clamp(1, 2);
    let btn_w = (sh + 8 * mult).clamp(28, 112);
    [sx + 2 * mult, sy + mult, btn_w, (sh - 2 * mult).max(8)]
}

/// Draw a generous desktop-edge showcase containing ONE crisp live taskbar preview strip.
/// Returns the physical `[x, y, w, h]` Start button rect for direct click-to-preview interaction.
#[allow(clippy::too_many_arguments)]
pub fn render_live_taskbar_showcase(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    box_r: (i32, i32, i32, i32),
    box_rad: i32,
    st: &StartLogoState,
    dark_bar: bool,
    studio_scale: f32,
) -> [i32; 4] {
    let (bx, by, bw, bh) = box_r;
    let mult = (studio_scale.round() as i32).clamp(1, 2);
    let sky_min = (14.0 * studio_scale).round() as i32;
    let bar_h = ((50.0 * studio_scale).round() as i32).min((bh - sky_min).max(32));
    let bg_h = (bh - bar_h).max(0);

    // 1. Subtle slim desktop sky peek above the taskbar (just enough for ambient glow)
    let top_col: Rgb = if dark_bar {
        (0x18, 0x24, 0x3a)
    } else {
        (0xc6, 0xda, 0xf2)
    };
    let bot_col: Rgb = if dark_bar {
        (0x10, 0x16, 0x24)
    } else {
        (0xe2, 0xec, 0xf7)
    };
    draw::fill_rounded_rect(surf, bx, by, bw, bh, box_rad, top_col);
    if bg_h > 4 {
        let strips = (bg_h / 2).clamp(4, 24);
        let top_guard_rows = box_rad.min(bg_h);
        for i in 0..strips {
            let t = i as f32 / (strips - 1).max(1) as f32;
            let row_col = draw::mix_rgb(top_col, bot_col, t);
            let ry0 = by + (i * bg_h) / strips;
            let ry1 = by + ((i + 1) * bg_h) / strips;
            if ry0 < by + top_guard_rows {
                let ins = box_rad.min(bw / 4);
                surf.fill_rect(bx + ins, ry0, (bw - ins * 2).max(1), (ry1 - ry0).max(1), row_col);
            } else {
                surf.fill_rect(bx, ry0, bw, (ry1 - ry0).max(1), row_col);
            }
        }
        // Soft ambient glow rising cleanly above the Start button
        let (_, eff_glow) = resolve_effective_preview(st, dark_bar, pal.accent);
        if let Some((gc, gstr)) = eff_glow {
            let ambient_str = ((u32::from(gstr) * 32) / 100) as u8;
            if ambient_str > 2 {
                let gw = (bar_h * 2 + 16 * mult).min(bw / 2);
                let gh = (bg_h * 2 + 6 * mult).min(bar_h);
                draw_start_radial_glow(
                    surf,
                    [bx + 2 * mult, by + bg_h - gh / 2, gw, gh],
                    gc,
                    ambient_str,
                );
            }
        }
    }

    // 2. Crisp 1:1 taskbar preview strip anchored cleanly at the bottom
    let strip_r = (bx + 1, by + bg_h, (bw - 2).max(40), (bar_h - 1).max(16));
    render_live_taskbar_strip(surf, text, pal, strip_r, st, mult, dark_bar, studio_scale, false);
    // Clip the bottom two outer corners to match `box_rad` cleanly before stroking the border
    let r = box_rad.max(0).min(bw / 2).min(bh / 2);
    if r > 0 {
        let sw = surf.width() as i32;
        let sh = surf.height() as i32;
        let pixels = surf.pixels_mut();
        let rf = r as f32;
        for dy in 0..r {
            let py = by + bh - r + dy;
            if py < 0 || py >= sh {
                continue;
            }
            let fy = dy as f32 + 0.5;
            for dx in 0..r {
                let fx = (r - 1 - dx) as f32 + 0.5;
                if fx * fx + fy * fy > rf * rf {
                    for px in [bx + dx, bx + bw - 1 - dx] {
                        if px >= 0 && px < sw {
                            let off = ((py * sw + px) as usize) * 4;
                            pixels[off] = pal.panel.2;
                            pixels[off + 1] = pal.panel.1;
                            pixels[off + 2] = pal.panel.0;
                            pixels[off + 3] = 255;
                        }
                    }
                }
            }
        }
    }
    draw::stroke_rounded_rect(
        surf,
        bx,
        by,
        bw,
        bh,
        box_rad,
        (1.0 * studio_scale).round().max(1.0) as i32,
        pal.border,
    );
    live_taskbar_start_bounds(strip_r, mult)
}

/// Draw a miniature taskbar strip inside `strip_r` at exact `bar_scale` (`1` = 100%, `2` = 200%).
#[allow(clippy::too_many_arguments)]
pub fn render_live_taskbar_strip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    pal: &Palette,
    strip_r: (i32, i32, i32, i32),
    st: &StartLogoState,
    mult: i32,
    dark_bar: bool,
    studio_scale: f32,
    draw_outer_border: bool,
) {
    let (sx, sy, sw, sh) = strip_r;
    if sw < 40 || sh < 12 {
        return;
    }
    let mult = mult.clamp(1, 2);
    let bar_bg: Rgb = if dark_bar {
        (0x10, 0x10, 0x10)
    } else {
        (0xee, 0xee, 0xee)
    };
    let bar_edge: Rgb = if dark_bar {
        (0x3a, 0x3e, 0x45)
    } else {
        (0xc6, 0xca, 0xd2)
    };
    let hover_bg: Rgb = if dark_bar {
        (0x26, 0x26, 0x26)
    } else {
        (0xd8, 0xd8, 0xd8)
    };
    let ink: Rgb = if dark_bar {
        (0xff, 0xff, 0xff)
    } else {
        (0x18, 0x18, 0x18)
    };
    let muted_ink: Rgb = if dark_bar {
        (0xa8, 0xb0, 0xc0)
    } else {
        (0x4c, 0x52, 0x60)
    };
    let active_plate: Rgb = if dark_bar {
        (0x24, 0x38, 0x4d)
    } else {
        (0xcf, 0xdf, 0xf2)
    };
    let run_plate: Rgb = if dark_bar {
        (0x22, 0x25, 0x2b)
    } else {
        (0xe1, 0xe4, 0xea)
    };

    // Taskbar strip container frame
    surf.fill_rect(sx, sy, sw, sh, bar_bg);
    surf.fill_rect(sx, sy, sw, mult.max(1), bar_edge);
    if draw_outer_border {
        surf.stroke_rect(sx, sy, sw, sh, 1, pal.border);
    }

    // Exact taskbar Start button width/height & 3x3 icon pixels
    let max_bar_logo = (sh - 8 * mult).max(10);
    let target_logo = if mult == 2 {
        (st.logo_size_px * 2).min(max_bar_logo)
    } else {
        st.logo_size_px.min(max_bar_logo)
    };
    let btn_r = live_taskbar_start_bounds(strip_r, mult);

    let (eff_squares, eff_glow) = resolve_effective_preview(st, dark_bar, pal.accent);

    // Paint hover plate when hovering without glow (just like `nfua-taskbar-rs/src/lib.rs:3390`)
    if st.preview_overlay == PreviewOverlay::Hover && eff_glow.is_none() {
        surf.fill_rect(btn_r[0], btn_r[1], btn_r[2], btn_r[3], hover_bg);
    }
    if let Some((gc, gstr)) = eff_glow {
        draw_start_radial_glow(surf, btn_r, gc, gstr);
    }

    // Strict 90° sharp-corner 3x3 NFUA Start Logo centered in the Start button
    let logo_cx = btn_r[0] + btn_r[2] / 2;
    let logo_cy = btn_r[1] + btn_r[3] / 2;
    draw_sharp_3x3_logo(surf, logo_cx, logo_cy, target_logo, &eff_squares);

    // Search magnifier button right next to Start (R13: 0px gap!)
    let mut cur_x = btn_r[0] + btn_r[2];
    let search_w = (btn_r[2] - 4 * mult).max(18);
    let sr_cx = cur_x + search_w / 2;
    let sr_cy = sy + sh / 2;
    let sr_rad = (4.5 * mult as f32).max(3.0);
    draw::stroke_circle(
        surf,
        sr_cx as f32 - mult as f32,
        sr_cy as f32 - mult as f32,
        sr_rad,
        (1.4 * mult as f32).max(1.2),
        muted_ink,
    );
    let h_len = (4 * mult).max(3);
    for i in 0..h_len {
        surf.fill_rect(
            sr_cx + (2 * mult) + i,
            sr_cy + (2 * mult) + i,
            mult.max(1),
            mult.max(1),
            muted_ink,
        );
    }
    cur_x += search_w + 4 * mult;

    // Right-side clock + UA badge + tray glyphs reserve space
    let clock_str = "03:28";
    let clock_px = if mult == 2 { 10.5 } else { 8.5 };
    let clock_w = text.measure_width(clock_str, clock_px, 1.0 + (mult - 1) as f32, FontRole::UiRegular);
    let tray_reserve = clock_w + 54 * mult;
    let right_limit = (sx + sw - tray_reserve).max(cur_x + 20);

    // Pinned / running app tiles beside Start (Explorer, Browser, Studio, Terminal)
    let tile_w = (26 * mult).max(20);
    let tile_h = (sh - 6 * mult).max(12);
    let tile_y = sy + (sh - tile_h) / 2;
    let icon_sz = (12 * mult).clamp(10, (tile_h - 4).max(8));
    let app_defs: [(&str, Rgb, bool, bool); 4] = [
        ("exp", (0xf2, 0xc3, 0x4b), false, true),
        ("web", (0x38, 0xbd, 0xf8), false, true),
        ("studio", pal.accent, true, true),
        ("term", (0x2b, 0xd9, 0x4a), false, false),
    ];
    let safe_acc = shell_theme::ensure_visible_on_bg(pal.accent, bar_bg, 3.0);
    for (idx, (_, glyph_col, is_active, is_running)) in app_defs.iter().enumerate() {
        if cur_x + tile_w > right_limit {
            break;
        }
        let tile_bg = if *is_active {
            active_plate
        } else if *is_running {
            run_plate
        } else {
            bar_bg
        };
        if st.bar_is_modern {
            draw::fill_rounded_rect(surf, cur_x, tile_y, tile_w, tile_h, 3 * mult, tile_bg);
        } else {
            surf.fill_rect(cur_x, tile_y, tile_w, tile_h, tile_bg);
        }
        // App icon miniature inside tile
        let ix = cur_x + (tile_w - icon_sz) / 2;
        let iy = tile_y + (tile_h - icon_sz) / 2;
        match idx {
            0 => {
                // Explorer folder icon
                surf.fill_rect(ix, iy + 2 * mult, icon_sz * 5 / 10, 2 * mult, (0xd8, 0xa2, 0x26));
                surf.fill_rect(ix, iy + 3 * mult, icon_sz, (icon_sz - 3 * mult).max(3), *glyph_col);
            }
            2 => {
                // Studio 3×3 NFUA sharp mini emblem
                let cols = [Some(*glyph_col); 9];
                draw_sharp_3x3_logo(surf, ix + icon_sz / 2, iy + icon_sz / 2, icon_sz, &cols);
            }
            _ => {
                draw::fill_rounded_rect(surf, ix, iy, icon_sz, icon_sz, 2 * mult, *glyph_col);
                let ins = (icon_sz / 4).max(2);
                surf.fill_rect(ix + ins, iy + ins, (icon_sz - ins * 2).max(2), (icon_sz - ins * 2).max(2), bar_bg);
            }
        }
        // Running/Active bottom indicator line
        if *is_active || *is_running {
            let ind_h = (2 * mult).max(1);
            let ind_w = if *is_active { tile_w - 2 * mult } else { tile_w * 55 / 100 };
            let ind_x = cur_x + (tile_w - ind_w) / 2;
            let ind_col = if *is_active { safe_acc } else { muted_ink };
            surf.fill_rect(ind_x, sy + sh - ind_h, ind_w, ind_h, ind_col);
        }
        cur_x += tile_w + 3 * mult;
    }

    // Tray area on the right: UA label + clock + Show desktop sliver
    let peek_w = (4 * mult).max(2);
    let peek_x = sx + sw - peek_w - 1;
    surf.fill_rect(peek_x - mult, sy + 2 * mult, mult.max(1), (sh - 4 * mult).max(4), bar_edge);

    let clock_scale = if mult == 2 {
        studio_scale.clamp(1.5, 2.0)
    } else {
        1.0
    };
    let cw_eff = text.measure_width(clock_str, 9.5, clock_scale, FontRole::UiRegular);
    let (_, _, clh) = text.line_metrics(9.5, clock_scale, FontRole::UiRegular);
    let cx = peek_x - cw_eff - 8 * mult;
    draw_txt(
        surf,
        text,
        cx,
        sy + (sh - clh) / 2,
        clock_str,
        9.5,
        clock_scale,
        FontRole::UiRegular,
        ink,
    );
    let ua_lbl = "UA";
    let uw = text.measure_width(ua_lbl, 8.5, clock_scale, FontRole::UiBold);
    let (_, _, ulh) = text.line_metrics(8.5, clock_scale, FontRole::UiBold);
    let ux = cx - uw - 8 * mult;
    if ux > cur_x + 8 {
        draw_txt(
            surf,
            text,
            ux,
            sy + (sh - ulh) / 2,
            ua_lbl,
            8.5,
            clock_scale,
            FontRole::UiBold,
            muted_ink,
        );
        // Tiny network/volume glyph bars to the left of UA
        let gx = ux - 14 * mult;
        if gx > cur_x + 8 {
            for b in 0..3 {
                let bh = (b + 1) * 2 * mult;
                surf.fill_rect(
                    gx + b * 3 * mult,
                    sy + sh / 2 + 4 * mult - bh,
                    2 * mult,
                    bh,
                    muted_ink,
                );
            }
        }
    }
}

/// Draw a miniature sharp 90° 3×3 preset preview inside `box_r`, honoring strict `rx = 0`.
pub fn draw_preset_tile_emblem(
    surf: &mut ShmSurface,
    box_r: (i32, i32, i32, i32),
    preset: &StartLogoPreset,
    dark_bar: bool,
    accent: Rgb,
) {
    let (x, y, w, h) = box_r;
    let bg: Rgb = if dark_bar {
        (0x10, 0x12, 0x16)
    } else {
        (0xe8, 0xeb, 0xf0)
    };
    let ink: Rgb = if dark_bar {
        (0xff, 0xff, 0xff)
    } else {
        (0x18, 0x18, 0x18)
    };
    // Backdrop plate for the taskbar button preview
    surf.fill_rect(x, y, w, h, bg);
    if preset.hover_glow {
        let gc = preset.glow_colour.resolve_rgb(accent);
        let vis = shell_theme::ensure_visible_on_bg(gc, bg, 2.8);
        let eff_str = if dark_bar {
            (u32::from(preset.glow_strength) * 70 / 100) as u8
        } else {
            (u32::from(preset.glow_strength) * 35 / 100) as u8
        };
        draw_start_radial_glow(surf, [x, y, w, h], vis, eff_str);
    }
    let logo_sz = (w.min(h) * 68 / 100).max(12);
    let resolved: [Option<Rgb>; 9] = std::array::from_fn(|i| {
        preset.squares[i].resolve_rgb(ink, accent, Some(ink), preset.off_dark, dark_bar)
    });
    draw_sharp_3x3_logo(surf, x + w / 2, y + h / 2, logo_sz, &resolved);
}

#[cfg(test)]
pub fn preset_by_id(id: &str) -> Option<(usize, &'static StartLogoPreset)> {
    START_LOGO_PRESETS
        .iter()
        .enumerate()
        .find(|(_, p)| p.id == id)
}

#[allow(dead_code)]
pub fn apply_hex_brush(state: &mut StartLogoState, raw: &str) -> Result<Rgb, String> {
    let mut t = raw.trim().to_string();
    if !t.starts_with('#') {
        t.insert(0, '#');
    }
    let norm = shell_theme::parse_hex(&t)
        .ok_or_else(|| format!("Not a hex color: '{raw}'. Use #rrggbb."))?;
    let rgb = hex(&norm);
    state.brush = StartBrush::Color(rgb);
    state.custom_hex = norm;
    Ok(rgb)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;

    fn px(surf: &ShmSurface, x: i32, y: i32) -> Rgb {
        let off = ((y as usize) * surf.width() as usize + x as usize) * 4;
        let b = surf.pixels();
        (b[off + 2], b[off + 1], b[off])
    }

    #[test]
    fn test_9_cell_painting_and_quick_tools() {
        let mut st = StartLogoState::default();
        assert_eq!(st.selected_preset, Some(1));
        assert!(preset_by_id("nfua-sky-gold").is_some());

        // Left-click painting with selected hex swatch
        let coral = (0xd9, 0x6b, 0x43);
        st.brush = StartBrush::Color(coral);
        st.paint_cell(0);
        assert_eq!(st.squares[0], StartSquareSpec::Color(coral));
        assert!(st.dirty);
        assert!(st.selected_preset.is_none());

        // Right-click turns off, then second right-click restores Base
        st.dim_or_off_cell(0);
        assert_eq!(st.squares[0], StartSquareSpec::Off);
        st.dim_or_off_cell(0);
        assert_eq!(st.squares[0], StartSquareSpec::Base);

        // Mirror horizontal flips column 0 <-> column 2 across all 3 rows
        st.brush = StartBrush::Accent;
        st.paint_cell(0);
        st.brush = StartBrush::Color((0x16, 0xc6, 0x0c));
        st.paint_cell(6);
        let right_top_before = st.squares[2];
        let right_bot_before = st.squares[8];
        st.mirror_horizontal();
        assert_eq!(st.squares[2], StartSquareSpec::Accent);
        assert_eq!(st.squares[0], right_top_before);
        assert_eq!(st.squares[8], StartSquareSpec::Color((0x16, 0xc6, 0x0c)));
        assert_eq!(st.squares[6], right_bot_before);

        // Fill All paints every cell identically
        let gold = (0xff, 0xd7, 0x00);
        assert!(apply_hex_brush(&mut st, "FFD700").is_ok());
        assert!(apply_hex_brush(&mut st, "not-hex").is_err());
        st.fill_all();
        assert!(st.squares.iter().all(|s| *s == StartSquareSpec::Color(gold)));

        // Cycle Hover Color rotates cleanly & enables glow
        st.hover_glow = false;
        let first_cycle = st.cycle_hover_color();
        assert!(st.hover_glow);
        let second_cycle = st.cycle_hover_color();
        assert_ne!(first_cycle, second_cycle);

        // Reset to Default restores canonical NFUA Sky & Gold
        st.reset_to_default();
        assert_eq!(st.selected_preset, Some(1));
        assert_eq!(st.squares[4], StartSquareSpec::Color(NFUA_LOGO_YELLOW));
        assert_eq!(st.squares[0], StartSquareSpec::Color(NFUA_LOGO_BLUE));
    }

    #[test]
    fn test_preset_apply_roundtrip_and_sibling_preservation() {
        let root = env::temp_dir().join(format!(
            "nfua-studio-startlogo-rt-{}-{}",
            std::process::id(),
            store::format_timestamp_now()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let cfg_path = root.join("config.json");
        let pat_path = root.join("logo-patterns.json");

        // Pre-populate realistic sibling keys & unrelated patterns/rules that MUST be preserved
        fs::write(
            &cfg_path,
            r##"{
  "alignment": "center",
  "size": "large",
  "items": ["start", "tasks", "clock"],
  "solarclock": {"lat": 49.84, "lon": 24.03},
  "start": {
    "logo": 24,
    "tooltip": "Start",
    "logo_states": {"game": {"off": "hidden", "priority": 50}}
  }
}"##,
        )
        .unwrap();
        fs::write(
            &pat_path,
            r##"{
  "version": 1,
  "patterns": {
    "user-kept": {
      "name": "Keep Me",
      "squares": ["#008080","base","base","base","base","base","base","base","base"],
      "off": "hidden",
      "glow": null,
      "anim": "none",
      "period_ms": 2400
    }
  },
  "rules": [
    {"program": {"by": "process", "value": "obs"}, "when": "running", "pattern": "user-kept", "enabled": true}
  ]
}"##,
        )
        .unwrap();

        // Test every curated 1-click preset validates cleanly and writes round-trip
        assert_eq!(START_LOGO_PRESETS.len(), 9);
        for (idx, preset) in START_LOGO_PRESETS.iter().enumerate() {
            let mut st = StartLogoState::load_from_paths(&cfg_path, &pat_path);
            st.apply_preset_index(idx);
            if idx == 3 {
                st.bind_rule_enabled = true;
                st.rule_by = StartRuleBy::Process;
                st.rule_value = "steam".into();
                st.rule_when = StartRuleWhen::Front;
            }
            st.apply_to_paths(&cfg_path, &pat_path).unwrap();

            // Validate written logo-patterns.json matches contract v1
            let pat_doc: Value = serde_json::from_str(&fs::read_to_string(&pat_path).unwrap()).unwrap();
            validate_logo_patterns_doc(&pat_doc).unwrap();
            assert!(
                pat_doc["patterns"].get("user-kept").is_some(),
                "unrelated user pattern must be preserved"
            );
            assert!(
                pat_doc["patterns"].get(STUDIO_PATTERN_ID).is_some(),
                "studio-custom pattern must exist"
            );

            // Check sibling taskbar/config.json keys survived intact
            let cfg_doc: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
            assert_eq!(cfg_doc["alignment"], "center");
            assert_eq!(cfg_doc["solarclock"]["lat"], 49.84);
            assert_eq!(cfg_doc["start"]["logo"], 24);
            assert_eq!(cfg_doc["start"]["tooltip"], "Start");
            assert!(cfg_doc["start"]["logo_states"]["game"].is_object());

            // Round-trip reload restores exact preset squares and settings
            let reloaded = StartLogoState::load_from_paths(&cfg_path, &pat_path);
            assert_eq!(reloaded.squares, preset.squares);
            assert_eq!(reloaded.anim, preset.anim);
            assert_eq!(reloaded.period_ms, preset.period_ms);
            assert_eq!(reloaded.hover_glow, preset.hover_glow);
            assert_eq!(reloaded.hover_glow_strength, preset.glow_strength);
            assert!(reloaded.existing_patterns.contains_key("user-kept"));
            if idx == 3 {
                assert!(reloaded.bind_rule_enabled);
                assert_eq!(reloaded.rule_value, "steam");
                assert_eq!(reloaded.rule_when, StartRuleWhen::Front);
                assert!(
                    reloaded.existing_rules.iter().any(|r| r.value == "obs"),
                    "unrelated existing rule must be preserved"
                );
            }
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_strict_90_degree_sharp_corners() {
        let sz = 64i32;
        let mut surf = ShmSurface::new_offscreen(sz as u32, sz as u32);
        let bg = (0x10, 0x10, 0x10);
        surf.clear(bg);
        let c0 = (0x38, 0xbd, 0xf8);
        let c4 = (0xff, 0xd7, 0x00);
        let mut grid = [Some(c0); 9];
        grid[4] = Some(c4);
        draw_sharp_3x3_logo(&mut surf, sz / 2, sz / 2, sz, &grid);

        let (m, sq, gap) = logo_grid_geometry(sz);
        for row in 0..3 {
            for col in 0..3 {
                let expected = if row == 1 && col == 1 { c4 } else { c0 };
                let x0 = m + col * (sq + gap);
                let y0 = m + row * (sq + gap);
                // All 4 extreme corners of EVERY cell must be exact sharp pixels (no rounded clipping!)
                for (cx, cy) in [
                    (x0, y0),
                    (x0 + sq - 1, y0),
                    (x0, y0 + sq - 1),
                    (x0 + sq - 1, y0 + sq - 1),
                ] {
                    assert_eq!(
                        px(&surf, cx, cy),
                        expected,
                        "cell ({row},{col}) corner ({cx},{cy}) must be strictly sharp 90°"
                    );
                }
            }
        }
        // Gap pixel between cell (0,0) and cell (0,1) remains pure background
        let gap_x = m + sq;
        let gap_y = m + sq / 2;
        assert_eq!(px(&surf, gap_x, gap_y), bg);
    }
}
