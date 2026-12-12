//! Zero-dependency configuration loader, saver, presets, and themes for `nfua-hud`.
//!
//! Stored at `~/.config/nfua/hud/config.conf` in clean human-readable `key=value` format.
//! Shared directly by `libnfua_hud.so` (Vulkan layer), `nfua-hud-ctl`, and `nfua-hud-settings`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static CFG_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudPreset {
    Minimal,
    Minimalist,
    Horizontal,
    Compact,
    Esports,
    Full,
}

impl HudPreset {
    pub const ALL: [Self; 6] = [
        Self::Minimal,
        Self::Minimalist,
        Self::Horizontal,
        Self::Compact,
        Self::Esports,
        Self::Full,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Minimalist => "minimalist",
            Self::Horizontal => "horizontal",
            Self::Compact => "compact",
            Self::Esports => "esports",
            Self::Full => "full",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Minimal => "Minimal",
            Self::Minimalist => "Minimalist",
            Self::Horizontal => "Horizontal",
            Self::Compact => "Compact",
            Self::Esports => "Esports",
            Self::Full => "Full Monitor",
        }
    }

    pub fn parse_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "minimal" | "min" | "fps" => Some(Self::Minimal),
            "minimalist" | "floating" | "classic" | "transparent" => Some(Self::Minimalist),
            "horizontal" | "horiz" | "bar" => Some(Self::Horizontal),
            "compact" | "comp" => Some(Self::Compact),
            "esports" | "default" | "standard" => Some(Self::Esports),
            "full" | "all" | "monitor" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Minimal => Self::Minimalist,
            Self::Minimalist => Self::Horizontal,
            Self::Horizontal => Self::Compact,
            Self::Compact => Self::Esports,
            Self::Esports => Self::Full,
            Self::Full => Self::Minimal,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudPosition {
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl HudPosition {
    pub const ALL: [Self; 6] = [
        Self::TopLeft,
        Self::TopCenter,
        Self::TopRight,
        Self::BottomLeft,
        Self::BottomCenter,
        Self::BottomRight,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TopLeft => "top-left",
            Self::TopCenter => "top-center",
            Self::TopRight => "top-right",
            Self::BottomLeft => "bottom-left",
            Self::BottomCenter => "bottom-center",
            Self::BottomRight => "bottom-right",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::TopLeft => "TL",
            Self::TopCenter => "TC",
            Self::TopRight => "TR",
            Self::BottomLeft => "BL",
            Self::BottomCenter => "BC",
            Self::BottomRight => "BR",
        }
    }

    pub fn parse_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "top-left" | "tl" | "topleft" => Some(Self::TopLeft),
            "top-center" | "tc" | "topcenter" => Some(Self::TopCenter),
            "top-right" | "tr" | "topright" => Some(Self::TopRight),
            "bottom-left" | "bl" | "bottomleft" => Some(Self::BottomLeft),
            "bottom-center" | "bc" | "bottomcenter" => Some(Self::BottomCenter),
            "bottom-right" | "br" | "bottomright" => Some(Self::BottomRight),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudTheme {
    ObsidianCyan,
    EsportsMint,
    CrimsonPro,
    AmberMono,
    StealthGlass,
    /// The classic multi-colour overlay look (green GPU, cyan CPU, purple VRAM, pink RAM,
    /// amber FPS). Every other theme recolours the Minimalist preset in its own tones.
    ClassicMulti,
}

impl HudTheme {
    pub const ALL: [Self; 6] = [
        Self::ObsidianCyan,
        Self::EsportsMint,
        Self::CrimsonPro,
        Self::AmberMono,
        Self::StealthGlass,
        Self::ClassicMulti,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ObsidianCyan => "obsidian-cyan",
            Self::EsportsMint => "esports-mint",
            Self::CrimsonPro => "crimson-pro",
            Self::AmberMono => "amber-mono",
            Self::StealthGlass => "stealth-glass",
            Self::ClassicMulti => "classic-multi",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ObsidianCyan => "Obsidian Cyan",
            Self::EsportsMint => "Esports Mint",
            Self::CrimsonPro => "Crimson Pro",
            Self::AmberMono => "Amber Mono",
            Self::StealthGlass => "Stealth Glass",
            Self::ClassicMulti => "Classic Multi",
        }
    }

    pub fn parse_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "obsidian-cyan" | "obsidian" | "cyan" | "default" => Some(Self::ObsidianCyan),
            "esports-mint" | "mint" | "green" => Some(Self::EsportsMint),
            "crimson-pro" | "crimson" | "red" => Some(Self::CrimsonPro),
            "amber-mono" | "amber" | "gold" => Some(Self::AmberMono),
            "stealth-glass" | "stealth" | "glass" => Some(Self::StealthGlass),
            "classic-multi" | "classic" | "multi" | "multicolor" | "multi-color" => Some(Self::ClassicMulti),
            _ => None,
        }
    }

    pub fn palette(self, opacity_pct: u8) -> ThemePalette {
        let a = ((opacity_pct.min(100) as u32 * 255) / 100) as u8;
        match self {
            Self::ObsidianCyan => ThemePalette {
                bg: [8, 10, 15, a],
                edge: [255, 255, 255, 28],
                divider: [255, 255, 255, 20],
                rail: [0, 224, 255, 255],
                gpu: [0, 224, 255, 255],
                cpu: [168, 130, 255, 255],
                ram: [72, 232, 168, 255],
                sys: [120, 186, 255, 255],
                fps_good: [68, 242, 162, 255],
                fps_mid: [255, 196, 68, 255],
                fps_low: [255, 58, 82, 255],
                graph_ok: [0, 224, 255, 255],
                text: [244, 247, 252, 255],
                muted: [134, 148, 172, 255],
            },
            Self::EsportsMint => ThemePalette {
                bg: [7, 13, 11, a],
                edge: [80, 255, 180, 32],
                divider: [80, 255, 180, 22],
                rail: [46, 242, 156, 255],
                gpu: [46, 242, 156, 255],
                cpu: [86, 214, 255, 255],
                ram: [176, 244, 110, 255],
                sys: [124, 220, 186, 255],
                fps_good: [64, 250, 160, 255],
                fps_mid: [255, 204, 72, 255],
                fps_low: [255, 68, 84, 255],
                graph_ok: [46, 242, 156, 255],
                text: [240, 252, 246, 255],
                muted: [128, 156, 144, 255],
            },
            Self::CrimsonPro => ThemePalette {
                bg: [13, 9, 11, a],
                edge: [255, 92, 112, 34],
                divider: [255, 255, 255, 20],
                rail: [255, 62, 88, 255],
                gpu: [255, 96, 118, 255],
                cpu: [255, 188, 76, 255],
                ram: [152, 204, 255, 255],
                sys: [255, 144, 158, 255],
                fps_good: [248, 248, 252, 255],
                fps_mid: [255, 196, 68, 255],
                fps_low: [255, 52, 78, 255],
                graph_ok: [255, 86, 108, 255],
                text: [250, 244, 246, 255],
                muted: [158, 138, 144, 255],
            },
            Self::AmberMono => ThemePalette {
                bg: [12, 11, 8, a],
                edge: [255, 198, 74, 34],
                divider: [255, 198, 74, 22],
                rail: [255, 188, 48, 255],
                gpu: [255, 196, 68, 255],
                cpu: [255, 146, 72, 255],
                ram: [222, 214, 156, 255],
                sys: [242, 204, 120, 255],
                fps_good: [255, 212, 86, 255],
                fps_mid: [255, 152, 64, 255],
                fps_low: [255, 68, 68, 255],
                graph_ok: [255, 188, 48, 255],
                text: [252, 248, 236, 255],
                muted: [164, 154, 130, 255],
            },
            Self::StealthGlass => ThemePalette {
                bg: [6, 8, 12, (a / 2).max(if opacity_pct == 0 { 0 } else { 44 })],
                edge: [255, 255, 255, 20],
                divider: [255, 255, 255, 16],
                rail: [216, 232, 248, 220],
                gpu: [144, 222, 255, 255],
                cpu: [198, 174, 255, 255],
                ram: [132, 238, 194, 255],
                sys: [180, 202, 228, 255],
                fps_good: [248, 252, 255, 255],
                fps_mid: [255, 206, 92, 255],
                fps_low: [255, 76, 94, 255],
                graph_ok: [144, 222, 255, 255],
                text: [246, 250, 255, 255],
                muted: [164, 176, 196, 255],
            },
            Self::ClassicMulti => ThemePalette {
                bg: [8, 10, 15, a],
                edge: [255, 255, 255, 28],
                divider: [255, 255, 255, 20],
                rail: [245, 166, 35, 255],
                gpu: [46, 230, 107, 255],
                cpu: [56, 182, 255, 255],
                ram: [232, 93, 156, 255],
                sys: [155, 123, 255, 255],
                fps_good: [46, 230, 107, 255],
                fps_mid: [245, 166, 35, 255],
                fps_low: [255, 58, 82, 255],
                graph_ok: [46, 230, 107, 255],
                text: [244, 247, 252, 255],
                muted: [134, 148, 172, 255],
            },
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ThemePalette {
    pub bg: [u8; 4],
    pub edge: [u8; 4],
    pub divider: [u8; 4],
    pub rail: [u8; 4],
    pub gpu: [u8; 4],
    pub cpu: [u8; 4],
    pub ram: [u8; 4],
    pub sys: [u8; 4],
    pub fps_good: [u8; 4],
    pub fps_mid: [u8; 4],
    pub fps_low: [u8; 4],
    pub graph_ok: [u8; 4],
    pub text: [u8; 4],
    pub muted: [u8; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScaleMode {
    Auto,
    X1,
    X2,
}

impl ScaleMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::X1 => "1x",
            Self::X2 => "2x",
        }
    }
    pub fn parse_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "1" | "1x" => Some(Self::X1),
            "2" | "2x" => Some(Self::X2),
            _ => None,
        }
    }
}

/// Live Vulkan present-mode override applied in `vkCreateSwapchainKHR` (only if the surface supports it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VsyncMode {
    /// Keep whatever present mode the game asked for.
    Auto,
    /// `VK_PRESENT_MODE_IMMEDIATE_KHR` (tearing, lowest latency).
    Off,
    /// `VK_PRESENT_MODE_MAILBOX_KHR` (no tearing, newest frame wins).
    Mailbox,
    /// `VK_PRESENT_MODE_FIFO_KHR` (classic VSync).
    On,
    /// `VK_PRESENT_MODE_FIFO_RELAXED_KHR` (VSync, tears only when late).
    Adaptive,
}

impl VsyncMode {
    pub const ALL: [Self; 5] = [Self::Auto, Self::Off, Self::Mailbox, Self::On, Self::Adaptive];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
            Self::Mailbox => "mailbox",
            Self::On => "on",
            Self::Adaptive => "adaptive",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Off => "Off",
            Self::Mailbox => "Mailbox",
            Self::On => "On",
            Self::Adaptive => "Adaptive",
        }
    }

    pub fn parse_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "app" | "default" => Some(Self::Auto),
            "off" | "0" | "immediate" | "false" | "no" => Some(Self::Off),
            "mailbox" | "fast" => Some(Self::Mailbox),
            "on" | "1" | "fifo" | "true" | "yes" => Some(Self::On),
            "adaptive" | "relaxed" | "fifo-relaxed" | "fifo_relaxed" => Some(Self::Adaptive),
            _ => None,
        }
    }

    /// Hotkey cycle order: the three esports-relevant modes first, then back to the game's own.
    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::Off,
            Self::Off => Self::Mailbox,
            Self::Mailbox => Self::On,
            Self::On => Self::Adaptive,
            Self::Adaptive => Self::Auto,
        }
    }

    /// Short name of a raw `VkPresentModeKHR` (heartbeat `vsync_active=`).
    pub fn present_mode_name(mode: i32) -> &'static str {
        match mode {
            0 => "immediate",
            1 => "mailbox",
            2 => "fifo",
            3 => "fifo-relaxed",
            1000111000 => "shared-demand",
            1000111001 => "shared-continuous",
            _ => "other",
        }
    }

    /// Raw `VkPresentModeKHR` value, or `None` for `Auto` (keep the game's choice).
    pub fn present_mode(self) -> Option<i32> {
        match self {
            Self::Auto => None,
            Self::Off => Some(0),
            Self::Mailbox => Some(1),
            Self::On => Some(2),
            Self::Adaptive => Some(3),
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Off => 1,
            Self::Mailbox => 2,
            Self::On => 3,
            Self::Adaptive => 4,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Off,
            2 => Self::Mailbox,
            3 => Self::On,
            4 => Self::Adaptive,
            _ => Self::Auto,
        }
    }
}

/// Current on-disk config format. v4 raised the default HUD refresh to 10 Hz; v5 added live zoom
/// and the six rebindable HUD hotkeys; v6 added `text_smooth` and made the Minimalist preset
/// follow the colour theme (older Minimalist files migrate to `classic-multi`, the look they had).
pub const CONFIG_VERSION: u32 = 6;

/// Discrete live zoom steps (percent of the auto/explicit base scale). Every step renders from a
/// native 1-bit glyph atlas or an exact integer pixel replication of one: never a filtered resample.
pub const ZOOM_STEPS: [u32; 7] = [100, 125, 150, 175, 200, 250, 300];

/// Snap any percentage to the nearest zoom step (ties go to the smaller step).
pub fn snap_zoom(pct: u32) -> u32 {
    let mut best = ZOOM_STEPS[0];
    for z in ZOOM_STEPS {
        if z.abs_diff(pct) < best.abs_diff(pct) {
            best = z;
        }
    }
    best
}

/// One of the six HUD actions that can be bound to a global hotkey.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HudAction {
    Toggle,
    Preset,
    Vsync,
    Record,
    ZoomIn,
    ZoomOut,
}

impl HudAction {
    pub const ALL: [Self; 6] = [
        Self::Toggle,
        Self::Preset,
        Self::Vsync,
        Self::Record,
        Self::ZoomIn,
        Self::ZoomOut,
    ];

    /// `config.conf` key.
    pub fn conf_key(self) -> &'static str {
        match self {
            Self::Toggle => "hotkey_toggle",
            Self::Preset => "hotkey_preset",
            Self::Vsync => "hotkey_vsync",
            Self::Record => "hotkey_record",
            Self::ZoomIn => "hotkey_zoom_in",
            Self::ZoomOut => "hotkey_zoom_out",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Toggle => "Toggle HUD",
            Self::Preset => "Cycle Preset",
            Self::Vsync => "Cycle VSync",
            Self::Record => "Record Benchmark",
            Self::ZoomIn => "Zoom Larger",
            Self::ZoomOut => "Zoom Smaller",
        }
    }

    /// Esports-safe defaults: no plain function keys (raw `F9` pauses Dota 2), no overlap.
    pub fn default_accel(self) -> &'static str {
        match self {
            Self::Toggle => "<Shift>F12",
            Self::Preset => "<Shift>F11",
            Self::Vsync => "<Shift>F10",
            Self::Record => "<Shift>F9",
            Self::ZoomIn => "<Alt>bracketright",
            Self::ZoomOut => "<Alt>bracketleft",
        }
    }

    /// `nfua-hud-ctl` arguments this hotkey runs.
    pub fn ctl_args(self) -> &'static str {
        match self {
            Self::Toggle => "toggle",
            Self::Preset => "preset next",
            Self::Vsync => "vsync next",
            Self::Record => "record-toggle",
            Self::ZoomIn => "zoom-in",
            Self::ZoomOut => "zoom-out",
        }
    }
}

/// The six HUD hotkey bindings in the session accelerator syntax (`<Shift>F12`). Empty = unbound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HudHotkeys {
    pub toggle: String,
    pub preset: String,
    pub vsync: String,
    pub record: String,
    pub zoom_in: String,
    pub zoom_out: String,
}

impl Default for HudHotkeys {
    fn default() -> Self {
        Self {
            toggle: HudAction::Toggle.default_accel().into(),
            preset: HudAction::Preset.default_accel().into(),
            vsync: HudAction::Vsync.default_accel().into(),
            record: HudAction::Record.default_accel().into(),
            zoom_in: HudAction::ZoomIn.default_accel().into(),
            zoom_out: HudAction::ZoomOut.default_accel().into(),
        }
    }
}

impl HudHotkeys {
    pub fn get(&self, a: HudAction) -> &str {
        match a {
            HudAction::Toggle => &self.toggle,
            HudAction::Preset => &self.preset,
            HudAction::Vsync => &self.vsync,
            HudAction::Record => &self.record,
            HudAction::ZoomIn => &self.zoom_in,
            HudAction::ZoomOut => &self.zoom_out,
        }
    }

    pub fn set(&mut self, a: HudAction, accel: &str) {
        let v = sanitize_accel(accel);
        match a {
            HudAction::Toggle => self.toggle = v,
            HudAction::Preset => self.preset = v,
            HudAction::Vsync => self.vsync = v,
            HudAction::Record => self.record = v,
            HudAction::ZoomIn => self.zoom_in = v,
            HudAction::ZoomOut => self.zoom_out = v,
        }
    }

    /// Every pair of actions bound to the same key combination (in `HudAction::ALL` order).
    pub fn conflicts(&self) -> Vec<(HudAction, HudAction)> {
        let mut out = Vec::new();
        for (i, &a) in HudAction::ALL.iter().enumerate() {
            let Some(na) = normalize_accel(self.get(a)) else { continue };
            for &b in &HudAction::ALL[i + 1..] {
                if normalize_accel(self.get(b)).as_deref() == Some(na.as_str()) {
                    out.push((a, b));
                }
            }
        }
        out
    }
}

/// Keep only characters an accelerator can contain (no newlines/tabs/spaces in `config.conf`).
pub fn sanitize_accel(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| c.is_ascii_graphic())
        .take(64)
        .collect()
}

/// Canonical form of a session accelerator for overlap checks: modifier aliases unified and
/// ordered (`<Primary><Shift><Alt><Super><Meta><Hyper>`), letters lower-cased. `None` = unbound.
pub fn normalize_accel(accel: &str) -> Option<String> {
    let mut rest = accel.trim();
    if rest.is_empty() {
        return None;
    }
    let mut mods = 0u8;
    while let Some(open) = rest.strip_prefix('<') {
        let Some((name, tail)) = open.split_once('>') else { break };
        mods |= match name.to_ascii_lowercase().as_str() {
            "primary" | "control" | "ctrl" | "ctl" => 1,
            "shift" | "shft" => 2,
            "alt" | "mod1" => 4,
            "super" | "mod4" => 8,
            "meta" => 16,
            "hyper" => 32,
            _ => 64,
        };
        rest = tail;
    }
    if rest.is_empty() {
        return None;
    }
    let key = if rest.chars().count() == 1 {
        rest.to_ascii_lowercase()
    } else {
        rest.to_string()
    };
    let mut out = String::new();
    for (bit, name) in [
        (1, "<Primary>"),
        (2, "<Shift>"),
        (4, "<Alt>"),
        (8, "<Super>"),
        (16, "<Meta>"),
        (32, "<Hyper>"),
        (64, "<?>"),
    ] {
        if mods & bit != 0 {
            out.push_str(name);
        }
    }
    out.push_str(&key);
    Some(out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphMode {
    Sparkline,
    Bar,
}

impl GraphMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sparkline => "sparkline",
            Self::Bar => "bar",
        }
    }
    pub fn parse_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sparkline" | "line" => Some(Self::Sparkline),
            "bar" | "bars" | "histogram" => Some(Self::Bar),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphScale {
    Auto,
    Ms16,
    Ms33,
}

impl GraphScale {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ms16 => "16ms",
            Self::Ms33 => "33ms",
        }
    }
    pub fn parse_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "16" | "16ms" => Some(Self::Ms16),
            "33" | "33ms" => Some(Self::Ms33),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HudConfig {
    pub preset: HudPreset,
    pub position: HudPosition,
    pub theme: HudTheme,
    pub opacity: u8,
    pub scale_mode: ScaleMode,
    pub offset_x: i32,
    pub offset_y: i32,
    pub refresh_hz: u8,
    pub graph_mode: GraphMode,
    pub graph_scale: GraphScale,
    /// `Smooth` text: 8-bit anti-aliased glyphs with a soft dark outline. `false` keeps the
    /// classic 1-bit hard-pixel glyphs. Layout (advances, line heights) is identical in both.
    pub text_smooth: bool,

    pub show_rail: bool,
    pub show_border: bool,
    pub show_brand: bool,

    pub show_fps: bool,
    pub show_frametime: bool,
    pub show_lows: bool,
    pub show_graph: bool,

    pub show_gpu_temp: bool,
    pub show_gpu_load: bool,
    pub show_gpu_clock: bool,
    pub show_gpu_mem_clock: bool,
    pub show_gpu_power: bool,
    pub show_gpu_vram: bool,
    pub show_gpu_fan: bool,

    pub show_cpu_temp: bool,
    pub show_cpu_load: bool,
    pub show_cpu_clock: bool,
    pub show_cpu_power: bool,

    pub show_ram: bool,
    pub show_scheduler: bool,
    pub show_resolution: bool,
    pub show_clock: bool,

    pub fps_limit: u32,
    pub bench_duration_s: u32,
    pub bench_out_dir: String,
    pub show_bench_toast: bool,

    /// Show the HUD as soon as a game starts. Default `false`: the layer stays fully idle
    /// (zero draw pass, zero NVML/CPU polling) until `show`/`toggle`.
    pub hud_visible: bool,
    /// Present-mode override for new swapchains (`auto` keeps the game's choice).
    pub vsync: VsyncMode,
    /// Desktop UI scale in percent (`100`..`400`), written by `nfua-hud-settings`.
    /// Steam strips `NFUA_SCALE_FACTOR`, so this is how the layer learns about HiDPI.
    pub desktop_scale: u32,
    /// Live HUD zoom on top of the base scale, one of [`ZOOM_STEPS`] (`nfua-hud-ctl zoom-in`).
    pub zoom_pct: u32,
    /// Global hotkeys, mirrored into the session's `hotkeys.json` by `nfua-hud-settings`.
    pub hotkeys: HudHotkeys,
}

impl Default for HudConfig {
    fn default() -> Self {
        let mut cfg = Self {
            preset: HudPreset::Esports,
            position: HudPosition::TopLeft,
            theme: HudTheme::ObsidianCyan,
            opacity: 82,
            scale_mode: ScaleMode::Auto,
            offset_x: 12,
            offset_y: 12,
            refresh_hz: 10,
            graph_mode: GraphMode::Sparkline,
            graph_scale: GraphScale::Auto,
            text_smooth: true,
            show_rail: true,
            show_border: true,
            show_brand: true,
            show_fps: true,
            show_frametime: true,
            show_lows: true,
            show_graph: true,
            show_gpu_temp: true,
            show_gpu_load: true,
            show_gpu_clock: true,
            show_gpu_mem_clock: false,
            show_gpu_power: true,
            show_gpu_vram: true,
            show_gpu_fan: false,
            show_cpu_temp: true,
            show_cpu_load: true,
            show_cpu_clock: true,
            show_cpu_power: false,
            show_ram: false,
            show_scheduler: true,
            show_resolution: false,
            show_clock: false,
            fps_limit: 0,
            bench_duration_s: 60,
            bench_out_dir: String::new(),
            show_bench_toast: true,
            hud_visible: false,
            vsync: VsyncMode::Auto,
            desktop_scale: 100,
            zoom_pct: 100,
            hotkeys: HudHotkeys::default(),
        };
        cfg.apply_preset(HudPreset::Esports);
        cfg
    }
}

impl HudConfig {
    pub fn apply_preset(&mut self, preset: HudPreset) {
        let prev = self.preset;
        self.preset = preset;
        if prev == HudPreset::Minimalist && preset != HudPreset::Minimalist {
            if self.opacity == 0 {
                self.opacity = 82;
            }
            self.show_rail = true;
            self.show_border = true;
            self.show_brand = true;
        }
        match preset {
            HudPreset::Minimal => {
                self.show_fps = true;
                self.show_frametime = true;
                self.show_lows = false;
                self.show_graph = false;
                self.show_gpu_temp = false;
                self.show_gpu_load = false;
                self.show_gpu_clock = false;
                self.show_gpu_mem_clock = false;
                self.show_gpu_power = false;
                self.show_gpu_vram = false;
                self.show_gpu_fan = false;
                self.show_cpu_temp = false;
                self.show_cpu_load = false;
                self.show_cpu_clock = false;
                self.show_cpu_power = false;
                self.show_ram = false;
                self.show_scheduler = false;
                self.show_resolution = false;
                self.show_clock = false;
            }
            HudPreset::Minimalist => {
                self.opacity = 0;
                self.show_rail = false;
                self.show_border = false;
                self.show_brand = false;
                self.show_fps = true;
                self.show_frametime = true;
                self.show_lows = true;
                self.show_graph = false;
                self.show_gpu_temp = true;
                self.show_gpu_load = true;
                self.show_gpu_clock = true;
                self.show_gpu_mem_clock = false;
                self.show_gpu_power = true;
                self.show_gpu_vram = true;
                self.show_gpu_fan = false;
                self.show_cpu_temp = true;
                self.show_cpu_load = true;
                self.show_cpu_clock = true;
                self.show_cpu_power = false;
                self.show_ram = true;
                self.show_scheduler = false;
                self.show_resolution = false;
                self.show_clock = false;
            }
            HudPreset::Horizontal => {
                self.show_fps = true;
                self.show_frametime = true;
                self.show_lows = true;
                self.show_graph = true;
                self.show_gpu_temp = true;
                self.show_gpu_load = true;
                self.show_gpu_clock = false;
                self.show_gpu_mem_clock = false;
                self.show_gpu_power = true;
                self.show_gpu_vram = false;
                self.show_gpu_fan = false;
                self.show_cpu_temp = true;
                self.show_cpu_load = true;
                self.show_cpu_clock = true;
                self.show_cpu_power = false;
                self.show_ram = true;
                self.show_scheduler = false;
                self.show_resolution = false;
                self.show_clock = false;
            }
            HudPreset::Compact => {
                self.show_fps = true;
                self.show_frametime = true;
                self.show_lows = true;
                self.show_graph = false;
                self.show_gpu_temp = true;
                self.show_gpu_load = true;
                self.show_gpu_clock = true;
                self.show_gpu_mem_clock = false;
                self.show_gpu_power = true;
                self.show_gpu_vram = false;
                self.show_gpu_fan = false;
                self.show_cpu_temp = true;
                self.show_cpu_load = true;
                self.show_cpu_clock = true;
                self.show_cpu_power = false;
                self.show_ram = false;
                self.show_scheduler = false;
                self.show_resolution = false;
                self.show_clock = false;
            }
            HudPreset::Esports => {
                self.show_fps = true;
                self.show_frametime = true;
                self.show_lows = true;
                self.show_graph = true;
                self.show_gpu_temp = true;
                self.show_gpu_load = true;
                self.show_gpu_clock = true;
                self.show_gpu_mem_clock = false;
                self.show_gpu_power = true;
                self.show_gpu_vram = true;
                self.show_gpu_fan = false;
                self.show_cpu_temp = true;
                self.show_cpu_load = true;
                self.show_cpu_clock = true;
                self.show_cpu_power = false;
                self.show_ram = false;
                self.show_scheduler = true;
                self.show_resolution = false;
                self.show_clock = false;
            }
            HudPreset::Full => {
                self.show_fps = true;
                self.show_frametime = true;
                self.show_lows = true;
                self.show_graph = true;
                self.show_gpu_temp = true;
                self.show_gpu_load = true;
                self.show_gpu_clock = true;
                self.show_gpu_mem_clock = true;
                self.show_gpu_power = true;
                self.show_gpu_vram = true;
                self.show_gpu_fan = true;
                self.show_cpu_temp = true;
                self.show_cpu_load = true;
                self.show_cpu_clock = true;
                self.show_cpu_power = true;
                self.show_ram = true;
                self.show_scheduler = true;
                self.show_resolution = true;
                self.show_clock = true;
            }
        }
    }

    pub fn has_gpu_row(&self) -> bool {
        self.show_gpu_temp
            || self.show_gpu_load
            || self.show_gpu_clock
            || self.show_gpu_power
    }

    pub fn has_gpu_extra_row(&self) -> bool {
        self.show_gpu_mem_clock || self.show_gpu_fan
    }

    pub fn has_cpu_row(&self) -> bool {
        self.show_cpu_temp
            || self.show_cpu_load
            || self.show_cpu_clock
            || self.show_cpu_power
    }

    pub fn has_mem_row(&self) -> bool {
        self.show_ram
            || (self.show_gpu_vram
                && (!self.has_cpu_row() || (self.show_cpu_power && !self.has_gpu_extra_row())))
    }

    pub fn has_footer_row(&self) -> bool {
        self.show_scheduler || self.show_resolution || self.show_clock || self.fps_limit > 0
    }

    /// `Auto`: 2x on a >= 1440p swapchain, or on a window at least [`HIDPI_MIN_WINDOW_W`] wide
    /// when the desktop runs at >= 175% (an uncomposited 1080p window on a 200% 4K desktop is shown
    /// 1:1, so 1x glyphs are half-size). A small window (`swapchain_w < 1000`, e.g. a 960x540
    /// launcher) never gets the 2x card from the desktop scale alone. Explicit `1x` / `2x` win.
    pub fn resolve_scale2(&self, swapchain_w: u32, swapchain_h: u32) -> bool {
        match self.scale_mode {
            ScaleMode::X1 => false,
            ScaleMode::X2 => true,
            ScaleMode::Auto => {
                swapchain_w >= 2560
                    || swapchain_h >= 1440
                    || (self.desktop_scale >= 175
                        && (swapchain_w == 0 || swapchain_w >= HIDPI_MIN_WINDOW_W))
            }
        }
    }

    /// Next larger zoom step. Returns `false` at the top.
    pub fn zoom_in(&mut self) -> bool {
        let cur = snap_zoom(self.zoom_pct);
        match ZOOM_STEPS.iter().position(|&z| z == cur) {
            Some(i) if i + 1 < ZOOM_STEPS.len() => {
                self.zoom_pct = ZOOM_STEPS[i + 1];
                true
            }
            _ => false,
        }
    }

    /// Next smaller zoom step. Returns `false` at the bottom.
    pub fn zoom_out(&mut self) -> bool {
        let cur = snap_zoom(self.zoom_pct);
        match ZOOM_STEPS.iter().position(|&z| z == cur) {
            Some(i) if i > 0 => {
                self.zoom_pct = ZOOM_STEPS[i - 1];
                true
            }
            _ => false,
        }
    }

    /// Back to 100%. Returns `false` if already there.
    pub fn zoom_reset(&mut self) -> bool {
        let changed = self.zoom_pct != 100;
        self.zoom_pct = 100;
        changed
    }

    pub fn refresh_interval_ns(&self) -> u64 {
        match self.refresh_hz {
            10 => 100_000_000,
            8 => 125_000_000,
            2 => 500_000_000,
            _ => 250_000_000,
        }
    }

    pub fn to_conf_string(&self) -> String {
        let b = |v: bool| if v { "1" } else { "0" };
        format!(
            "# NFUA HUD v4.1 Configuration (auto-reloaded live by running Vulkan games)\n\
config_version={}\n\
preset={}\n\
position={}\n\
theme={}\n\
opacity={}\n\
scale={}\n\
offset_x={}\n\
offset_y={}\n\
refresh_hz={}\n\
graph_mode={}\n\
graph_scale={}\n\
text_smooth={}\n\
show_rail={}\n\
show_border={}\n\
show_brand={}\n\
show_fps={}\n\
show_frametime={}\n\
show_lows={}\n\
show_graph={}\n\
show_gpu_temp={}\n\
show_gpu_load={}\n\
show_gpu_clock={}\n\
show_gpu_mem_clock={}\n\
show_gpu_power={}\n\
show_gpu_vram={}\n\
show_gpu_fan={}\n\
show_cpu_temp={}\n\
show_cpu_load={}\n\
show_cpu_clock={}\n\
show_cpu_power={}\n\
show_ram={}\n\
show_scheduler={}\n\
show_resolution={}\n\
show_clock={}\n\
fps_limit={}\n\
bench_duration_s={}\n\
bench_out_dir={}\n\
show_bench_toast={}\n\
hud_visible={}\n\
vsync={}\n\
desktop_scale={}\n\
zoom_pct={}\n\
hotkey_toggle={}\n\
hotkey_preset={}\n\
hotkey_vsync={}\n\
hotkey_record={}\n\
hotkey_zoom_in={}\n\
hotkey_zoom_out={}\n",
            CONFIG_VERSION,
            self.preset.as_str(),
            self.position.as_str(),
            self.theme.as_str(),
            self.opacity.min(100),
            self.scale_mode.as_str(),
            self.offset_x,
            self.offset_y,
            self.refresh_hz,
            self.graph_mode.as_str(),
            self.graph_scale.as_str(),
            b(self.text_smooth),
            b(self.show_rail),
            b(self.show_border),
            b(self.show_brand),
            b(self.show_fps),
            b(self.show_frametime),
            b(self.show_lows),
            b(self.show_graph),
            b(self.show_gpu_temp),
            b(self.show_gpu_load),
            b(self.show_gpu_clock),
            b(self.show_gpu_mem_clock),
            b(self.show_gpu_power),
            b(self.show_gpu_vram),
            b(self.show_gpu_fan),
            b(self.show_cpu_temp),
            b(self.show_cpu_load),
            b(self.show_cpu_clock),
            b(self.show_cpu_power),
            b(self.show_ram),
            b(self.show_scheduler),
            b(self.show_resolution),
            b(self.show_clock),
            self.fps_limit,
            self.bench_duration_s,
            self.bench_out_dir.replace(['\r', '\n', '\t'], ""),
            b(self.show_bench_toast),
            b(self.hud_visible),
            self.vsync.as_str(),
            self.desktop_scale,
            snap_zoom(self.zoom_pct),
            sanitize_accel(&self.hotkeys.toggle),
            sanitize_accel(&self.hotkeys.preset),
            sanitize_accel(&self.hotkeys.vsync),
            sanitize_accel(&self.hotkeys.record),
            sanitize_accel(&self.hotkeys.zoom_in),
            sanitize_accel(&self.hotkeys.zoom_out),
        )
    }

    pub fn parse(text: &str) -> Self {
        let mut cfg = Self::default();
        // First pass: apply preset if specified so explicit metric overrides win cleanly.
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                if k.trim() == "preset" {
                    if let Some(p) = HudPreset::parse_name(v) {
                        cfg.apply_preset(p);
                    }
                }
            }
        }
        // Second pass: apply all individual overrides.
        let parse_bool = |v: &str| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on");
        let mut version: u32 = 0;
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let k = k.trim();
            let v = v.trim();
            match k {
                "preset" => {}
                "config_version" => {
                    if let Ok(n) = v.parse::<u32>() {
                        version = n;
                    }
                }
                "position" => {
                    if let Some(p) = HudPosition::parse_name(v) {
                        cfg.position = p;
                    }
                }
                "theme" => {
                    if let Some(t) = HudTheme::parse_name(v) {
                        cfg.theme = t;
                    }
                }
                "opacity" => {
                    if let Ok(n) = v.parse::<u8>() {
                        cfg.opacity = n.min(100);
                    }
                }
                "scale" => {
                    if let Some(s) = ScaleMode::parse_name(v) {
                        cfg.scale_mode = s;
                    }
                }
                "offset_x" => {
                    if let Ok(n) = v.parse::<i32>() {
                        cfg.offset_x = n.clamp(0, 400);
                    }
                }
                "offset_y" => {
                    if let Ok(n) = v.parse::<i32>() {
                        cfg.offset_y = n.clamp(0, 400);
                    }
                }
                "refresh_hz" => {
                    if let Ok(n) = v.parse::<u8>() {
                        cfg.refresh_hz = match n {
                            0..=2 => 2,
                            3..=6 => 4,
                            7..=8 => 8,
                            _ => 10,
                        };
                    }
                }
                "graph_mode" => {
                    if let Some(m) = GraphMode::parse_name(v) {
                        cfg.graph_mode = m;
                    }
                }
                "graph_scale" => {
                    if let Some(s) = GraphScale::parse_name(v) {
                        cfg.graph_scale = s;
                    }
                }
                "text_smooth" | "text" => {
                    cfg.text_smooth = match v.to_ascii_lowercase().as_str() {
                        "smooth" => true,
                        "sharp" | "hard" | "pixel" => false,
                        other => parse_bool(other),
                    }
                }
                "show_rail" => cfg.show_rail = parse_bool(v),
                "show_border" => cfg.show_border = parse_bool(v),
                "show_brand" => cfg.show_brand = parse_bool(v),
                "show_fps" => cfg.show_fps = parse_bool(v),
                "show_frametime" => cfg.show_frametime = parse_bool(v),
                "show_lows" => cfg.show_lows = parse_bool(v),
                "show_graph" => cfg.show_graph = parse_bool(v),
                "show_gpu_temp" => cfg.show_gpu_temp = parse_bool(v),
                "show_gpu_load" => cfg.show_gpu_load = parse_bool(v),
                "show_gpu_clock" => cfg.show_gpu_clock = parse_bool(v),
                "show_gpu_mem_clock" => cfg.show_gpu_mem_clock = parse_bool(v),
                "show_gpu_power" => cfg.show_gpu_power = parse_bool(v),
                "show_gpu_vram" => cfg.show_gpu_vram = parse_bool(v),
                "show_gpu_fan" => cfg.show_gpu_fan = parse_bool(v),
                "show_cpu_temp" => cfg.show_cpu_temp = parse_bool(v),
                "show_cpu_load" => cfg.show_cpu_load = parse_bool(v),
                "show_cpu_clock" => cfg.show_cpu_clock = parse_bool(v),
                "show_cpu_power" => cfg.show_cpu_power = parse_bool(v),
                "show_ram" => cfg.show_ram = parse_bool(v),
                "show_scheduler" => cfg.show_scheduler = parse_bool(v),
                "show_resolution" => cfg.show_resolution = parse_bool(v),
                "show_clock" => cfg.show_clock = parse_bool(v),
                "fps_limit" => {
                    if let Ok(n) = v.parse::<u32>() {
                        cfg.fps_limit = if n == 0 { 0 } else { n.clamp(24, 1000) };
                    }
                }
                "bench_duration_s" => {
                    if let Ok(n) = v.parse::<u32>() {
                        cfg.bench_duration_s = n.clamp(5, 300);
                    }
                }
                "bench_out_dir" => cfg.bench_out_dir = v.replace(['\r', '\n', '\t'], ""),
                "show_bench_toast" => cfg.show_bench_toast = parse_bool(v),
                "hud_visible" => cfg.hud_visible = parse_bool(v),
                "vsync" => {
                    if let Some(m) = VsyncMode::parse_name(v) {
                        cfg.vsync = m;
                    }
                }
                "desktop_scale" => {
                    if let Ok(n) = v.trim_end_matches('%').parse::<u32>() {
                        cfg.desktop_scale = n.clamp(100, 400);
                    }
                }
                "zoom_pct" | "zoom" => {
                    if let Ok(n) = v.trim_end_matches('%').parse::<u32>() {
                        cfg.zoom_pct = snap_zoom(n);
                    }
                }
                _ => {
                    if let Some(a) = HudAction::ALL.iter().find(|a| a.conf_key() == k) {
                        cfg.hotkeys.set(*a, v);
                    }
                }
            }
        }
        // v3 files always wrote the old 4 Hz default; v4 refreshes FPS/frametime at 10 Hz.
        if version < 4 && cfg.refresh_hz == 4 {
            cfg.refresh_hz = 10;
        }
        // Before v6 the Minimalist preset ignored the theme and always drew the classic
        // multi-colour labels: keep exactly that look for existing Minimalist users.
        if version < 6 && cfg.preset == HudPreset::Minimalist {
            cfg.theme = HudTheme::ClassicMulti;
        }
        cfg
    }

    pub fn load_from(path: &Path) -> Self {
        Self::try_load_from(path).unwrap_or_default()
    }

    /// `None` if the file is missing, not a regular file (symlinks are never followed), larger
    /// than 64 KiB or not UTF-8.
    pub fn try_load_from(path: &Path) -> Option<Self> {
        let txt = read_regular_nofollow(path, 65_536)?;
        Some(Self::parse(&txt))
    }

    /// Load-modify-save under an exclusive `flock` on the sibling `.<name>.lock`, so concurrent
    /// writers (layer, `nfua-hud-ctl`, `nfua-hud-settings`) never lose each other's fields.
    /// `f` sees the freshest on-disk state. Returns the saved config.
    pub fn update_locked(path: &Path, f: impl FnOnce(&mut HudConfig)) -> std::io::Result<HudConfig> {
        let _lock = ConfigLock::acquire(path)?;
        let mut cfg = Self::try_load_from(path).unwrap_or_default();
        f(&mut cfg);
        cfg.save_to(path)?;
        Ok(cfg)
    }

    /// Replace the whole file under the same lock (settings app "save everything").
    pub fn save_locked(&self, path: &Path) -> std::io::Result<()> {
        let _lock = ConfigLock::acquire(path)?;
        self.save_to(path)
    }

    pub fn load_default() -> Self {
        Self::load_from(&default_config_path())
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            let mut db = fs::DirBuilder::new();
            db.recursive(true).mode(0o700);
            db.create(parent)?;
        }
        let body = self.to_conf_string();
        for _ in 0..8 {
            let seq = CFG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = PathBuf::from(format!(
                "{}.tmp.{}.{}",
                path.display(),
                std::process::id(),
                seq
            ));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&tmp)
            {
                Ok(mut f) => {
                    if let Err(e) = f.write_all(body.as_bytes()).and_then(|()| f.sync_all()) {
                        let _ = fs::remove_file(&tmp);
                        return Err(e);
                    }
                    drop(f);
                    if let Err(e) = fs::rename(&tmp, path) {
                        let _ = fs::remove_file(&tmp);
                        return Err(e);
                    }
                    // The rename itself must survive a crash too.
                    if let Some(parent) = path.parent() {
                        fsync_dir(parent)?;
                    }
                    return Ok(());
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate unique temp config file",
        ))
    }

    pub fn save_default(&self) -> std::io::Result<()> {
        self.save_to(&default_config_path())
    }
}

pub fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("NFUA_HUD_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p.trim());
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return Path::new(xdg.trim()).join("nfua/hud/config.conf");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return Path::new(home.trim()).join(".config/nfua/hud/config.conf");
        }
    }
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
        if !rt.trim().is_empty() {
            return Path::new(rt.trim()).join("nfua-hud/config.conf");
        }
    }
    PathBuf::from(format!("/tmp/nfua-hud-u{}/config.conf", unsafe { libc::geteuid() }))
}

/// Below this swapchain width a >= 175% desktop scale alone never selects the 2x HUD.
pub const HIDPI_MIN_WINDOW_W: u32 = 1000;

/// Read a small regular file without following symlinks: `open(O_NOFOLLOW|O_NONBLOCK)`, then
/// `fstat` the very fd that is read (no check-then-reopen race), then read at most `max + 1`
/// bytes. `None` for symlinks, FIFOs, devices, oversize files or non-UTF-8 content.
pub fn read_regular_nofollow(path: &Path, max: u64) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::FileTypeExt;
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = f.metadata().ok()?;
    let ft = meta.file_type();
    if !ft.is_file() || ft.is_fifo() || meta.len() > max {
        return None;
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    f.take(max + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > max {
        return None;
    }
    String::from_utf8(buf).ok()
}

/// `fsync` a directory (makes a completed `rename` durable).
pub fn fsync_dir(dir: &Path) -> std::io::Result<()> {
    let d = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(dir)?;
    d.sync_all()
}

/// `true` if `dir` is a real directory (not a symlink) owned by the current user with no group
/// or other permission bits. Shared `/tmp` fallbacks must pass this before any file in them is
/// trusted (another local user could pre-create the directory and inject commands).
pub fn private_dir_ok(dir: &Path) -> bool {
    match fs::symlink_metadata(dir) {
        Ok(m) => {
            m.file_type().is_dir()
                && m.uid() == unsafe { libc::geteuid() }
                && m.mode() & 0o077 == 0
        }
        Err(_) => false,
    }
}

/// `true` if `dir` is a real directory owned by the current user (any mode). Home-based
/// directories may legitimately be group-readable; the owner check still stops a foreign
/// symlinked or pre-created directory.
pub fn owned_dir_ok(dir: &Path) -> bool {
    match fs::symlink_metadata(dir) {
        Ok(m) => m.file_type().is_dir() && m.uid() == unsafe { libc::geteuid() },
        Err(_) => false,
    }
}

/// Create `dir` (and parents) with mode `0700` if missing, then verify it: owner always, and
/// strictly private (`0700`, no symlink) when it lives under the shared `/tmp`.
pub fn ensure_private_dir(dir: &Path) -> bool {
    let mut db = fs::DirBuilder::new();
    db.recursive(true).mode(0o700);
    let _ = db.create(dir);
    if dir.starts_with("/tmp") || dir.starts_with("/var/tmp") || dir.starts_with("/dev/shm") {
        private_dir_ok(dir)
    } else {
        owned_dir_ok(dir)
    }
}

/// Exclusive advisory lock on `<dir>/.<file name>.lock`, released on drop. The lock file is
/// opened read-only, so taking the lock never generates an `IN_CLOSE_WRITE` that would wake the
/// layers watching the config directory.
pub struct ConfigLock {
    fd: i32,
}

impl ConfigLock {
    pub fn acquire(cfg_path: &Path) -> std::io::Result<Self> {
        use std::os::unix::ffi::OsStrExt;
        let parent = cfg_path.parent().unwrap_or_else(|| Path::new("."));
        if !ensure_private_dir(parent) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "config directory is not a private directory owned by this user",
            ));
        }
        let name = cfg_path
            .file_name()
            .map(|n| n.as_bytes().to_vec())
            .unwrap_or_else(|| b"config.conf".to_vec());
        let mut lock_name = b".".to_vec();
        lock_name.extend_from_slice(&name);
        lock_name.extend_from_slice(b".lock");
        let lock_path = parent.join(std::ffi::OsStr::from_bytes(&lock_name));
        let c = std::ffi::CString::new(lock_path.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        // O_NONBLOCK: a FIFO planted at the lock path must not hang the open; then only an
        // own regular file is accepted as a lock.
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_RDONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
                0o600 as libc::c_uint,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if !lock_fd_ok(fd) {
            unsafe { libc::close(fd) };
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "config lock is not a regular file owned by this user",
            ));
        }
        loop {
            if unsafe { libc::flock(fd, libc::LOCK_EX) } == 0 {
                return Ok(Self { fd });
            }
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EINTR) {
                unsafe { libc::close(fd) };
                return Err(e);
            }
        }
    }
}

/// The lock descriptor is a regular file owned by the calling user.
fn lock_fd_ok(fd: libc::c_int) -> bool {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return false;
    }
    st.st_mode & libc::S_IFMT == libc::S_IFREG && st.st_uid == unsafe { libc::geteuid() }
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.fd, libc::LOCK_UN);
            libc::close(self.fd);
        }
    }
}

/// Returns `(mtime_sec, mtime_nsec, ino, len)` for fast config hot-reload detection.
pub fn config_mtime(path: &Path) -> Option<(i64, i64, u64, u64)> {
    let m = fs::symlink_metadata(path).ok()?;
    if !m.file_type().is_file() {
        return None;
    }
    Some((m.mtime(), m.mtime_nsec(), m.ino(), m.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_mode_and_classic_theme_roundtrip() {
        let mut c = HudConfig::default();
        assert!(c.text_smooth, "Smooth text is the default");
        c.text_smooth = false;
        c.theme = HudTheme::ClassicMulti;
        let txt = c.to_conf_string();
        assert!(txt.contains("text_smooth=0\n") && txt.contains("theme=classic-multi\n"));
        assert_eq!(HudConfig::parse(&txt), c);
        for (v, want) in [("smooth", true), ("sharp", false), ("1", true), ("0", false)] {
            assert_eq!(HudConfig::parse(&format!("config_version=6\ntext_smooth={v}\n")).text_smooth, want, "{v}");
        }
        assert_eq!(HudTheme::parse_name("classic"), Some(HudTheme::ClassicMulti));
        assert_eq!(HudTheme::ALL.iter().filter(|t| HudTheme::parse_name(t.as_str()) == Some(**t)).count(), 6);
    }

    #[test]
    fn older_minimalist_configs_keep_the_classic_colours() {
        // A v5 Minimalist file had the multi-colour look whatever its theme said.
        let v5 = "config_version=5\npreset=minimalist\ntheme=obsidian-cyan\n";
        let c = HudConfig::parse(v5);
        assert_eq!((c.preset, c.theme), (HudPreset::Minimalist, HudTheme::ClassicMulti));
        // Once saved as v6, the chosen theme is kept as is.
        let mut c6 = c.clone();
        c6.theme = HudTheme::CrimsonPro;
        assert_eq!(HudConfig::parse(&c6.to_conf_string()).theme, HudTheme::CrimsonPro);
        // Other presets keep their theme on upgrade.
        assert_eq!(HudConfig::parse("config_version=5\npreset=esports\ntheme=amber-mono\n").theme, HudTheme::AmberMono);
        // v5 files without the key get Smooth text.
        assert!(HudConfig::parse(v5).text_smooth);
    }

    #[test]
    fn vsync_mode_parse_and_roundtrip() {
        for m in VsyncMode::ALL {
            assert_eq!(VsyncMode::parse_name(m.as_str()), Some(m));
            assert_eq!(VsyncMode::from_u8(m.to_u8()), m);
            let cfg = HudConfig { vsync: m, ..HudConfig::default() };
            assert_eq!(HudConfig::parse(&cfg.to_conf_string()).vsync, m);
        }
        assert_eq!(VsyncMode::parse_name(" IMMEDIATE "), Some(VsyncMode::Off));
        assert_eq!(VsyncMode::parse_name("fifo_relaxed"), Some(VsyncMode::Adaptive));
        assert_eq!(VsyncMode::parse_name("bogus"), None);
        assert_eq!(HudConfig::parse("vsync=bogus\n").vsync, VsyncMode::Auto);
        assert_eq!(HudConfig::default().vsync, VsyncMode::Auto);
    }

    #[test]
    fn hidden_by_default_and_visible_key_roundtrips() {
        assert!(!HudConfig::default().hud_visible);
        assert!(!HudConfig::parse("").hud_visible);
        assert!(HudConfig::parse("hud_visible=1\n").hud_visible);
        let c = HudConfig { hud_visible: true, ..HudConfig::default() };
        assert!(HudConfig::parse(&c.to_conf_string()).hud_visible);
    }

    #[test]
    fn desktop_scale_drives_auto_2x_for_windowed_games() {
        let mut c = HudConfig::default();
        assert_eq!(c.desktop_scale, 100);
        // dota2 1920x1080 window on a 200% 4K desktop -> 2x (matches the 200% preview).
        c.desktop_scale = 200;
        assert!(c.resolve_scale2(1920, 1080));
        c.desktop_scale = 100;
        assert!(!c.resolve_scale2(1920, 1080));
        c.desktop_scale = 150;
        assert!(!c.resolve_scale2(1920, 1080));
        c.desktop_scale = 175;
        assert!(c.resolve_scale2(1920, 1080));
        assert!(HudConfig::default().resolve_scale2(3840, 2160));
        assert!(HudConfig::default().resolve_scale2(2560, 1080));
        // Explicit modes always win.
        c.desktop_scale = 200;
        c.scale_mode = ScaleMode::X1;
        assert!(!c.resolve_scale2(3840, 2160));
        c.desktop_scale = 100;
        c.scale_mode = ScaleMode::X2;
        assert!(c.resolve_scale2(1280, 720));
        // Round-trip + clamping.
        let d = HudConfig { desktop_scale: 200, ..HudConfig::default() };
        assert_eq!(HudConfig::parse(&d.to_conf_string()).desktop_scale, 200);
        assert_eq!(HudConfig::parse("desktop_scale=25\n").desktop_scale, 100);
        assert_eq!(HudConfig::parse("desktop_scale=200%\n").desktop_scale, 200);
        assert_eq!(HudConfig::parse("desktop_scale=900\n").desktop_scale, 400);
    }

    #[test]
    fn v3_files_migrate_to_10hz_refresh() {
        // Old file with the old default 4 Hz and no version -> 10 Hz.
        let v3 = "# NFUA HUD v3\npreset=minimalist\nrefresh_hz=4\n";
        let c = HudConfig::parse(v3);
        assert_eq!(c.refresh_hz, 10);
        assert_eq!(c.refresh_interval_ns(), 100_000_000);
        assert_eq!(c.preset, HudPreset::Minimalist);
        // An explicit 4 Hz in a v4 file is respected.
        let v4 = HudConfig { refresh_hz: 4, ..HudConfig::default() };
        assert_eq!(HudConfig::parse(&v4.to_conf_string()).refresh_hz, 4);
        assert_eq!(HudConfig::default().refresh_interval_ns(), 100_000_000);
    }

    #[test]
    fn zoom_steps_walk_clamp_and_roundtrip() {
        let mut c = HudConfig::default();
        assert_eq!(c.zoom_pct, 100);
        assert!(!c.zoom_out(), "100% is the floor");
        let mut seen = vec![c.zoom_pct];
        while c.zoom_in() {
            seen.push(c.zoom_pct);
        }
        assert_eq!(seen, ZOOM_STEPS.to_vec());
        assert!(!c.zoom_in(), "300% is the ceiling");
        assert!(c.zoom_out());
        assert_eq!(c.zoom_pct, 250);
        assert_eq!(HudConfig::parse(&c.to_conf_string()).zoom_pct, 250);
        assert!(c.zoom_reset());
        assert!(!c.zoom_reset());
        // Off-grid values from a hand-edited file snap to the nearest step.
        assert_eq!(HudConfig::parse("zoom_pct=160\n").zoom_pct, 150);
        assert_eq!(HudConfig::parse("zoom_pct=999\n").zoom_pct, 300);
        assert_eq!(HudConfig::parse("zoom_pct=10\n").zoom_pct, 100);
        assert_eq!(HudConfig::parse("zoom=175%\n").zoom_pct, 175);
    }

    #[test]
    fn hotkeys_default_roundtrip_and_conflicts() {
        let d = HudConfig::default();
        assert_eq!(d.hotkeys.toggle, "<Shift>F12");
        assert_eq!(d.hotkeys.record, "<Shift>F9", "never a plain F9 (pauses Dota 2)");
        assert!(d.hotkeys.conflicts().is_empty(), "defaults must not overlap");
        let mut c = d.clone();
        c.hotkeys.set(HudAction::Preset, "<Ctrl><Alt>p");
        c.hotkeys.set(HudAction::ZoomOut, "");
        let back = HudConfig::parse(&c.to_conf_string());
        assert_eq!(back.hotkeys, c.hotkeys);
        assert_eq!(back.hotkeys.zoom_out, "", "unbound stays unbound");
        // Same combo in another spelling is a conflict; unbound never conflicts.
        c.hotkeys.set(HudAction::Vsync, "<Alt><Primary>P");
        c.hotkeys.set(HudAction::Record, "");
        assert_eq!(c.hotkeys.conflicts(), vec![(HudAction::Preset, HudAction::Vsync)]);
        // Junk is stripped (no newline injection into config.conf).
        c.hotkeys.set(HudAction::Toggle, "<Shift>F1\nfps_limit=5");
        assert_eq!(c.hotkeys.toggle, "<Shift>F1fps_limit=5");
        assert_eq!(HudConfig::parse(&c.to_conf_string()).fps_limit, 0);
        assert_eq!(normalize_accel("<Super>S"), normalize_accel("<Mod4>s"));
        assert_eq!(normalize_accel("  "), None);
        // v4 files (no hotkey keys) get the defaults.
        assert_eq!(HudConfig::parse("config_version=4\npreset=full\n").hotkeys, HudHotkeys::default());
    }

    #[test]
    fn small_windows_never_get_desktop_scale_2x() {
        let c = HudConfig { desktop_scale: 200, ..HudConfig::default() };
        assert!(!c.resolve_scale2(960, 540), "tiny launcher window on a 200% desktop stays 1x");
        assert!(c.resolve_scale2(1280, 720));
        assert!(c.resolve_scale2(1920, 1080));
    }

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-hud-cfg-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        assert!(ensure_private_dir(&d));
        d
    }

    #[test]
    fn config_lock_refuses_a_fifo_without_blocking() {
        let d = scratch("lockfifo");
        let cfg = d.join("config.conf");
        let lock = d.join(".config.conf.lock");
        let c = std::ffi::CString::new(lock.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // A blocking open of a FIFO with no writer would hang here forever.
        let e = ConfigLock::acquire(&cfg).err().expect("fifo lock refused");
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        fs::remove_file(&lock).unwrap();
        assert!(ConfigLock::acquire(&cfg).is_ok(), "a regular lock file works");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn nofollow_reader_refuses_symlinks_fifos_and_oversize() {
        let d = scratch("nofollow");
        let real = d.join("real.conf");
        fs::write(&real, "preset=full\n").unwrap();
        assert_eq!(HudConfig::try_load_from(&real).map(|c| c.preset), Some(HudPreset::Full));
        let link = d.join("link.conf");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(HudConfig::try_load_from(&link).is_none(), "symlink must not be followed");
        let fifo = d.join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(read_regular_nofollow(&fifo, 100).is_none(), "fifo must not block or be read");
        fs::write(d.join("big"), vec![b'x'; 101]).unwrap();
        assert!(read_regular_nofollow(&d.join("big"), 100).is_none());
        assert!(read_regular_nofollow(&d.join("big"), 101).is_some());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn locked_updates_never_lose_fields() {
        let d = scratch("locked");
        let p = d.join("config.conf");
        HudConfig::default().save_to(&p).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for _ in 0..10 {
                        HudConfig::update_locked(&p, |c| match i % 4 {
                            0 => c.fps_limit = 141,
                            1 => c.offset_x = 40,
                            2 => c.zoom_pct = 150,
                            _ => c.theme = HudTheme::AmberMono,
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let c = HudConfig::try_load_from(&p).unwrap();
        assert_eq!((c.fps_limit, c.offset_x, c.zoom_pct, c.theme), (141, 40, 150, HudTheme::AmberMono));
        // The lock file is a hidden sibling; no temp files are left behind.
        let names: Vec<String> = fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(names.iter().all(|n| n == "config.conf" || n == ".config.conf.lock"), "{names:?}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn tmp_fallback_dir_must_be_private_and_owned() {
        let d = std::env::temp_dir().join(format!("nfua-hud-priv-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        assert!(ensure_private_dir(&d));
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&d, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(!private_dir_ok(&d), "world-writable dir is rejected");
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(private_dir_ok(&d));
        let link = std::env::temp_dir().join(format!("nfua-hud-privlink-{}", std::process::id()));
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&d, &link).unwrap();
        assert!(!private_dir_ok(&link), "symlinked dir is rejected");
        let _ = fs::remove_file(&link);
        let _ = fs::remove_dir_all(&d);
    }
}
