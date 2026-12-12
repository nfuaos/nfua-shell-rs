//! Exact 1:1 Dark & Light palettes + 7-step yellow->orange heat-map matching
//! C++/Qt6 `nfua-taskmgr/src/theme.cpp` lines 109–220 & 802–818!

use std::fs;
use std::path::PathBuf;

use std::sync::Mutex;

use nfua_common_rs::modern_ui::{
    current_custom_colors, current_palette_id, mix_rgb, ModernPaletteId, ModernTokens,
};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::theme::{self, ThemeMode, UiStyle};
use nfua_ui::palette as neon;
use nfua_ui::widgets;
use serde_json::{json, Map, Value};

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct TmPalette {
    pub light: bool,
    pub bg: Rgb,
    pub nav: Rgb,
    pub panel: Rgb,
    pub tab_sel: Rgb,
    pub sel_active: Rgb,
    pub hover: Rgb,
    pub hover_soft: Rgb,
    pub border: Rgb,
    pub line: Rgb,
    pub text: Rgb,
    pub dim: Rgb,
    pub grey: Rgb,
    pub blue: Rgb,
    pub link: Rgb,
    pub disabled: Rgb,
    pub btn_bg: Rgb,
    pub btn_border: Rgb,
    pub btn_hover: Rgb,
    pub field_bg: Rgb,
    pub scroll_bg: Rgb,
    pub scroll_handle: Rgb,
    pub scroll_hover: Rgb,
    pub graph_bg: Rgb,
    pub side_sel: Rgb,
    pub side_hover: Rgb,
    pub cpu: Rgb,
    pub cpu_kernel: Rgb,
    pub mem: Rgb,
    pub disk: Rgb,
    pub net: Rgb,
    pub gpu: Rgb,
    /// Outermost window canvas (Modern: deep navy base; Classic: same as `bg`).
    pub canvas: Rgb,
    /// `true` = Modern (Titanium Neon) look; `false` = Classic (untouched).
    pub modern: bool,
    /// Modern design tokens (only read when `modern`).
    pub tok: ModernTokens,
}

/// `app_ui_styles` key for Task Manager in `theme.json`.
pub const APP_STYLE_KEY: &str = "taskmgr";

/// Effective style + pre-built Modern tokens `(dark, light)`; `None` = Classic.
static STYLE_STATE: Mutex<Option<(ModernTokens, ModernTokens)>> = Mutex::new(None);

fn classic_tokens(light: bool) -> ModernTokens {
    // Never painted in Classic; a fixed value keeps Classic free of theme.json reads.
    neon::tokens_for(ModernPaletteId::TitaniumNeon, light, "#0078d7")
}

/// Resolve Modern design tokens for `palette`, `is_light`, `accent_hex`, and optional
/// `modern_colors` overrides from `shell/theme.json` (honouring both light and dark overrides
/// without cross-contaminating mismatched light/dark pins).
pub fn resolve_modern_tokens(
    palette: ModernPaletteId,
    is_light: bool,
    accent_hex: &str,
    overrides: &Map<String, Value>,
) -> ModernTokens {
    let mut tok = neon::tokens_for(palette, is_light, accent_hex);
    tok.apply_overrides(overrides);
    let raw_acc = theme::hex_to_rgb(accent_hex).unwrap_or(tok.accent);
    tok.accent = neon::legible_accent(raw_acc, tok.card, tok.canvas);
    tok.accent_ink = theme::contrast_ink(tok.accent);
    tok.accent_soft = mix_rgb(tok.card, tok.accent, if is_light { 0.14 } else { 0.24 });
    if theme::contrast_ratio_rgb(tok.muted, tok.card) < 4.5 {
        tok.muted = theme::ensure_visible_on_bg(tok.muted, tok.card, 4.5);
    }
    tok
}

/// Set the UI style used by [`TmPalette::current`] (re-reads accent, palette, & `modern_colors`).
pub fn set_ui_style(style: UiStyle) {
    let state = if style.is_modern() {
        let accent = theme::current_theme().accent;
        let palette = current_palette_id();
        let overrides = current_custom_colors();
        Some((
            resolve_modern_tokens(palette, false, &accent, &overrides),
            resolve_modern_tokens(palette, true, &accent, &overrides),
        ))
    } else {
        None
    };
    *STYLE_STATE.lock().unwrap_or_else(|e| e.into_inner()) = state;
}

/// Apply Task Manager's per-app UI style mode (`"follow"` | `"classic"` | `"modern"`).
pub fn refresh_ui_style_for(mode: &str) -> UiStyle {
    let style = match mode {
        "classic" => UiStyle::Classic,
        "modern" => UiStyle::Modern,
        _ => theme::effective_ui_style(APP_STYLE_KEY),
    };
    set_ui_style(style);
    style
}

/// Style currently in effect for Task Manager windows.
pub fn ui_style() -> UiStyle {
    if STYLE_STATE.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
        UiStyle::Modern
    } else {
        UiStyle::Classic
    }
}

impl TmPalette {
    pub fn for_mode(light: bool) -> Self {
        if light {
            Self {
                light: true,
                bg: (0xff, 0xff, 0xff),
                nav: (0xf0, 0xf0, 0xf0),
                panel: (0xf2, 0xf2, 0xf2),
                tab_sel: (0xff, 0xff, 0xff),
                sel_active: (0xcc, 0xe8, 0xff),
                hover: (0xe5, 0xf3, 0xff),
                hover_soft: (0xe5, 0xf3, 0xff),
                border: (0xd9, 0xd9, 0xd9),
                line: (0xe5, 0xe5, 0xe5),
                text: (0x00, 0x00, 0x00),
                dim: (0x44, 0x44, 0x44),
                grey: (0x76, 0x76, 0x76),
                blue: (0x1e, 0x32, 0x87),
                link: (0x00, 0x66, 0xcc),
                disabled: (0xa0, 0xa0, 0xa0),
                btn_bg: (0xe1, 0xe1, 0xe1),
                btn_border: (0xad, 0xad, 0xad),
                btn_hover: (0xe5, 0xf1, 0xfb),
                field_bg: (0xff, 0xff, 0xff),
                scroll_bg: (0xf0, 0xf0, 0xf0),
                scroll_handle: (0xcd, 0xcd, 0xcd),
                scroll_hover: (0xa6, 0xa6, 0xa6),
                graph_bg: (0xff, 0xff, 0xff),
                side_sel: (0xcc, 0xe8, 0xff),
                side_hover: (0xe5, 0xf3, 0xff),
                cpu: (0x11, 0x7d, 0xbb),
                cpu_kernel: (0x0b, 0x4e, 0x75),
                mem: (0x8b, 0x12, 0xae),
                disk: (0x4d, 0xa6, 0x0c),
                net: (0xa7, 0x4f, 0x01),
                gpu: (0x5b, 0x8f, 0x00),
                canvas: (0xff, 0xff, 0xff),
                modern: false,
                tok: classic_tokens(true),
            }
        } else {
            Self {
                light: false,
                bg: (0x20, 0x20, 0x20),
                nav: (0x19, 0x19, 0x19),
                panel: (0x2b, 0x2b, 0x2b),
                tab_sel: (0x2b, 0x2b, 0x2b),
                sel_active: (0x5c, 0x5c, 0x5c),
                hover: (0x3d, 0x3d, 0x3d),
                hover_soft: (0x2f, 0x2f, 0x2f),
                border: (0x53, 0x53, 0x53),
                line: (0x3a, 0x3a, 0x3a),
                text: (0xff, 0xff, 0xff),
                dim: (0xde, 0xde, 0xde),
                grey: (0x9a, 0x9a, 0x9a),
                blue: (0x4c, 0xc2, 0xff),
                link: (0x4c, 0xc2, 0xff),
                disabled: (0x6d, 0x6d, 0x6d),
                btn_bg: (0x33, 0x33, 0x33),
                btn_border: (0x53, 0x53, 0x53),
                btn_hover: (0x3d, 0x3d, 0x3d),
                field_bg: (0x1b, 0x1b, 0x1b),
                scroll_bg: (0x17, 0x17, 0x17),
                scroll_handle: (0x4d, 0x4d, 0x4d),
                scroll_hover: (0x7a, 0x7a, 0x7a),
                graph_bg: (0x19, 0x19, 0x19),
                side_sel: (0x2f, 0x4f, 0x66),
                side_hover: (0x2a, 0x33, 0x3a),
                cpu: (0x3a, 0xa0, 0xdd),
                cpu_kernel: (0x24, 0x64, 0x8a),
                mem: (0xb1, 0x4f, 0xd6),
                disk: (0x6c, 0xc2, 0x2e),
                net: (0xe0, 0x8a, 0x3c),
                gpu: (0x76, 0xb9, 0x00),
                canvas: (0x20, 0x20, 0x20),
                modern: false,
                tok: classic_tokens(false),
            }
        }
    }

    /// Palette for the style currently in effect (see [`set_ui_style`]).
    pub fn current(light: bool) -> Self {
        let state = *STYLE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        match state {
            Some((dark, white)) => Self::modern(if light { white } else { dark }),
            None => Self::for_mode(light),
        }
    }

    /// Palette for an explicit style (tests, previews).
    #[cfg(test)]
    pub fn for_style(light: bool, style: UiStyle, accent_hex: &str) -> Self {
        if style.is_modern() {
            Self::modern(neon::tokens_for(ModernPaletteId::TitaniumNeon, light, accent_hex))
        } else {
            Self::for_mode(light)
        }
    }

    /// Palette for an explicit style with custom `modern_colors` overrides (tests).
    #[cfg(test)]
    pub fn for_style_with_overrides(
        light: bool,
        style: UiStyle,
        accent_hex: &str,
        overrides: &Map<String, Value>,
    ) -> Self {
        if style.is_modern() {
            Self::modern(resolve_modern_tokens(
                ModernPaletteId::TitaniumNeon,
                light,
                accent_hex,
                overrides,
            ))
        } else {
            Self::for_mode(light)
        }
    }

    /// Modern (Titanium Neon) palette built from design tokens.
    pub fn modern(tok: ModernTokens) -> Self {
        let light = tok.is_light;
        let n = neon::surfaces_for_tokens(&tok);
        let classic = Self::for_mode(light);
        Self {
            light,
            // Pages (tables, Performance) sit on the elevated surface; the header strip
            // (menu + tabs) uses `nav`, the footer and graph wells the deeper `canvas`.
            bg: n.surface,
            canvas: n.base,
            nav: n.header,
            panel: n.surface,
            tab_sel: tok.accent_soft,
            sel_active: mix_rgb(n.surface, tok.accent, if light { 0.20 } else { 0.30 }),
            hover: n.row_hover,
            hover_soft: n.hover,
            border: n.border,
            line: n.border,
            text: n.text,
            dim: mix_rgb(n.text, n.muted, 0.35),
            grey: n.muted,
            blue: tok.accent,
            link: tok.accent,
            disabled: mix_rgb(n.muted, n.surface, 0.45),
            btn_bg: n.header,
            btn_border: n.border,
            btn_hover: n.hover,
            field_bg: if light { n.surface } else { n.sidebar },
            scroll_bg: n.surface,
            scroll_handle: n.border_strong,
            scroll_hover: n.muted,
            graph_bg: n.base,
            side_sel: tok.accent_soft,
            side_hover: n.hover,
            modern: true,
            tok,
            ..classic
        }
    }

    /// Rounded-corner radius (physical px) for boxes in Modern; 0 in Classic.
    pub fn box_radius(&self, w: i32, h: i32, scale: f32) -> i32 {
        if self.modern {
            ModernTokens::radius_px(8, w, h, scale)
        } else {
            0
        }
    }

    /// Outline a box. Classic: the exact 1:1 sharp `stroke_rect`. Modern: rounds the
    /// already painted box off against its background and strokes a rounded hairline
    /// tinted with `col`.
    #[allow(clippy::too_many_arguments)]
    pub fn frame_box(&self, surf: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, thick: i32, col: Rgb, scale: f32) {
        if !self.modern {
            surf.stroke_rect(x, y, w, h, thick, col);
            return;
        }
        let r = self.box_radius(w, h, scale);
        if let Some(outer) = widgets::outer_color(surf, x, y, w, h) {
            widgets::cut_corners(surf, x, y, w, h, r, outer);
        }
        let stroke = if thick > 1 { col } else { mix_rgb(self.border, col, 0.55) };
        let t = if thick > 1 { thick } else { widgets::hairline(scale) };
        nfua_common_rs::modern_ui::stroke_rounded_rect(surf, x, y, w, h, r, t, stroke);
    }

    /// Exact 7-step yellow->orange heat-map from `nfua-taskmgr/src/theme.cpp` lines 802–818!
    pub fn heat(&self, f: f64) -> Rgb {
        const DARK_STEPS: [Rgb; 7] = [
            (0x2c, 0x2a, 0x21),
            (0x3d, 0x38, 0x22),
            (0x57, 0x4c, 0x1f),
            (0x7a, 0x62, 0x18),
            (0xa3, 0x74, 0x10),
            (0xc4, 0x6a, 0x0e),
            (0xd8, 0x4a, 0x16),
        ];
        const WHITE_STEPS: [Rgb; 7] = [
            (0xff, 0xf4, 0xc4),
            (0xf9, 0xec, 0xa8),
            (0xff, 0xe4, 0x8a),
            (0xff, 0xd2, 0x64),
            (0xff, 0xb8, 0x3c),
            (0xff, 0xa0, 0x23),
            (0xfc, 0x6b, 0x21),
        ];
        let t = f.clamp(0.0, 1.0);
        if self.modern && !self.light {
            // Titanium Neon: the cool panel surface warming through amber to orange-red,
            // instead of the Classic brown-grey ladder.
            const MIX: [f32; 7] = [0.0, 0.10, 0.18, 0.28, 0.40, 0.54, 0.68];
            let idx = heat_index(t);
            let hot = mix_rgb((0xf5, 0x9e, 0x0b), (0xef, 0x44, 0x44), idx as f32 / 6.0 * 0.7);
            return mix_rgb(self.panel, hot, MIX[idx]);
        }
        let steps = if self.light { &WHITE_STEPS } else { &DARK_STEPS };
        steps[heat_index(t)]
    }

    pub fn heat_mod(&self, base: Rgb, selected: bool, hovered: bool) -> Rgb {
        if selected {
            if self.light {
                scale_rgb(base, 0.89)
            } else {
                scale_rgb(base, 1.32)
            }
        } else if hovered {
            if self.light {
                scale_rgb(base, 0.94)
            } else {
                scale_rgb(base, 1.16)
            }
        } else {
            base
        }
    }
}

/// Heat-map step (0..=6) for a clamped utilisation fraction.
fn heat_index(t: f64) -> usize {
    if t <= 0.005 {
        0
    } else if t < 0.05 {
        1
    } else if t < 0.15 {
        2
    } else if t < 0.30 {
        3
    } else if t < 0.50 {
        4
    } else if t < 0.75 {
        5
    } else {
        6
    }
}

fn scale_rgb(c: Rgb, factor: f32) -> Rgb {
    (
        ((c.0 as f32) * factor).round().clamp(0.0, 255.0) as u8,
        ((c.1 as f32) * factor).round().clamp(0.0, 255.0) as u8,
        ((c.2 as f32) * factor).round().clamp(0.0, 255.0) as u8,
    )
}

pub const DEFAULT_GPU_SLOTS: [&str; 6] = ["3d", "copy", "enc", "dec", "vram", "power"];
pub const ALL_GPU_METRIC_IDS: [&str; 11] = [
    "3d", "copy", "enc", "dec", "vram", "power", "temp", "fan", "shared", "gfx_clk", "mem_clk",
];

pub const VALID_SPANS: [usize; 5] = [60, 120, 300, 900, 1800];

/// Normalize graph time span: valid values are 60s, 2m, 5m, 15m, 30m (legacy 30s -> 60s).
pub fn normalize_span(n: usize) -> usize {
    if VALID_SPANS.contains(&n) {
        n
    } else {
        60
    }
}

#[derive(Debug, Clone)]
pub struct TaskMgrConfig {
    pub theme_mode: String,        // "follow" | "dark" | "light"
    pub ui_style_mode: String,     // "follow" | "classic" | "modern"
    pub always_on_top: bool,
    pub minimize_on_use: bool,
    pub hide_when_minimized: bool,
    pub tray_icon: bool,
    pub keep_running: bool,
    pub record_app_history: bool,
    pub confirm_end_task: bool,
    pub group_by_type: bool,
    pub cpu_per_core: bool,
    pub show_kernel_times: bool,
    pub show_side_graphs: bool,
    pub perf_side_w_log: Option<i32>,
    pub speed: usize,              // 0=High(0.5s), 1=Normal(1s), 2=Low(2s), 3=Paused, 4=Ultra High(0.1s)
    pub last_active_speed: usize,  // last non-paused speed (for freezing visible chart window on Pause)
    pub span: usize,               // 60, 120, 300, 900, 1800
    pub net_unit: usize,           // 0..=5 matching C++ util.cpp netUnit()
    pub font_family: String,       // "" = shell font (Arial), or explicit family (e.g. "Liberation Sans")
    pub font_pt: f32,              // 9.0 | 10.5 | 12.0
    pub default_tab: String,
    pub last_tab: String,
    pub last_perf_page: String,
    pub win_x: Option<i32>,
    pub win_y: Option<i32>,
    pub win_w: Option<u32>,
    pub win_h: Option<u32>,
    /// Scale the window geometry above was saved at (physical pixels). Missing in files written
    /// before it was stored: then the geometry is taken as it is and only clamped.
    pub win_scale: Option<f32>,
    pub fewer_w: Option<u32>,
    pub fewer_h: Option<u32>,
    pub perf_order: Vec<String>,
    pub gpu_slots: Vec<String>,
    pub disk_names: std::collections::HashMap<String, String>,
}

impl Default for TaskMgrConfig {
    fn default() -> Self {
        Self {
            theme_mode: "follow".into(),
            ui_style_mode: "follow".into(),
            always_on_top: false,
            minimize_on_use: false,
            hide_when_minimized: false,
            tray_icon: true,
            keep_running: true,
            record_app_history: true,
            confirm_end_task: true,
            group_by_type: true,
            cpu_per_core: false,
            show_kernel_times: false,
            show_side_graphs: true,
            perf_side_w_log: None,
            speed: 1,
            last_active_speed: 1,
            span: 60,
            net_unit: 0,
            font_family: String::new(),
            font_pt: 9.0,
            default_tab: String::new(),
            last_tab: String::new(),
            last_perf_page: String::new(),
            win_x: None,
            win_y: None,
            win_w: None,
            win_h: None,
            win_scale: None,
            fewer_w: None,
            fewer_h: None,
            perf_order: Vec::new(),
            gpu_slots: DEFAULT_GPU_SLOTS.iter().map(|s| (*s).to_string()).collect(),
            disk_names: std::collections::HashMap::new(),
        }
    }
}

pub fn config_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("taskmgr")
        .join("config.json")
}

pub fn ini_config_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("taskmgr")
        .join("config.ini")
}

impl TaskMgrConfig {
    pub fn load() -> Self {
        Self::load_from_paths(&ini_config_path(), &config_path())
    }

    pub fn load_from_paths(ini_path: &std::path::Path, json_path: &std::path::Path) -> Self {
        let mut cfg = Self::default();
        // 1. Read C++ `config.ini` first for seamless shared preferences
        if let Ok(ini) = fs::read_to_string(ini_path) {
            let mut section = String::new();
            for raw_ln in ini.lines() {
                let ln = raw_ln.trim();
                if ln.is_empty() || ln.starts_with('#') || ln.starts_with(';') {
                    continue;
                }
                if ln.starts_with('[') && ln.ends_with(']') {
                    section = ln[1..ln.len() - 1].to_ascii_lowercase();
                    continue;
                }
                let Some((k, v)) = ln.split_once('=') else { continue };
                let key = k.trim();
                let val = v.trim().trim_matches('"');
                if section == "general" {
                    if key == "themeMode" && matches!(val, "follow" | "dark" | "light") {
                        cfg.theme_mode = val.to_string();
                    } else if key == "whiteMode" && cfg.theme_mode == "follow" && val == "true" {
                        cfg.theme_mode = "light".into();
                    } else if key == "alwaysOnTop" {
                        cfg.always_on_top = val == "true";
                    } else if key == "minimizeOnUse" {
                        cfg.minimize_on_use = val == "true";
                    } else if key == "hideWhenMinimized" {
                        cfg.hide_when_minimized = val == "true";
                    } else if key == "trayIcon" {
                        cfg.tray_icon = val != "false";
                    } else if key == "keepRunning" {
                        cfg.keep_running = val != "false";
                    } else if key == "appHistory" {
                        cfg.record_app_history = val != "false";
                    } else if key == "confirmEndTask" {
                        cfg.confirm_end_task = val != "false";
                    } else if key == "netUnit" {
                        if let Ok(n) = val.parse::<usize>() {
                            cfg.net_unit = n.min(5);
                        }
                    } else if key == "defaultTab" {
                        cfg.default_tab = val.to_string();
                    }
                } else if section == "font" && key == "size" {
                    if let Ok(pt) = val.parse::<f32>() {
                        if (8.0..=14.0).contains(&pt) {
                            cfg.font_pt = pt;
                        }
                    }
                } else if section == "font" && key == "family" {
                    cfg.font_family = val.to_string();
                } else if section == "perf" {
                    if key == "order" {
                        cfg.perf_order = val
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                    } else if key == "gpuSlots" {
                        let parsed: Vec<String> = val
                            .split(',')
                            .map(|s| s.trim().to_string())
                            .filter(|s| ALL_GPU_METRIC_IDS.contains(&s.as_str()))
                            .collect();
                        if !parsed.is_empty() {
                            cfg.gpu_slots = parsed;
                        }
                    } else if key == "page" && !val.is_empty() {
                        cfg.last_perf_page = val.to_string();
                    } else if key == "span" {
                        if let Ok(n) = val.parse::<usize>() {
                            cfg.span = normalize_span(n);
                        }
                    } else if key == "cpuPerCore" {
                        cfg.cpu_per_core = val == "true";
                    } else if key == "kernelTimes" {
                        cfg.show_kernel_times = val == "true";
                    } else if key == "sideGraphs" {
                        cfg.show_side_graphs = val != "false";
                    } else if let Some(hash) = key
                        .strip_prefix("diskName/")
                        .or_else(|| key.strip_prefix("diskName\\"))
                        .or_else(|| key.strip_prefix("diskName%2F"))
                    {
                        if !val.is_empty() {
                            cfg.disk_names.insert(hash.to_ascii_lowercase(), val.to_string());
                        }
                    }
                } else if section == "window" {
                    if key == "tab" && !val.is_empty() {
                        cfg.last_tab = val.to_string();
                    }
                } else if (section == "perf/diskname" || section == "perf\\diskname") && !val.is_empty() {
                    cfg.disk_names.insert(key.to_ascii_lowercase(), val.to_string());
                }
            }
        }
        // 2. Overlay `config.json` when present (gracefully tolerates corrupt/truncated files!)
        if let Ok(raw) = fs::read_to_string(json_path) {
            if let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&raw) {
                if let Some(s) = m.get("themeMode").and_then(|v| v.as_str()) {
                    if matches!(s, "follow" | "dark" | "light" | "white") {
                        cfg.theme_mode = s.to_string();
                    }
                }
                if let Some(s) = m.get("uiStyleMode").and_then(|v| v.as_str()) {
                    if matches!(s, "follow" | "classic" | "modern") {
                        cfg.ui_style_mode = s.to_string();
                    }
                }
                if let Some(b) = m.get("alwaysOnTop").and_then(|v| v.as_bool()) {
                    cfg.always_on_top = b;
                }
                if let Some(b) = m.get("minimizeOnUse").and_then(|v| v.as_bool()) {
                    cfg.minimize_on_use = b;
                }
                if let Some(b) = m.get("hideWhenMinimized").and_then(|v| v.as_bool()) {
                    cfg.hide_when_minimized = b;
                }
                if let Some(b) = m.get("trayIcon").and_then(|v| v.as_bool()) {
                    cfg.tray_icon = b;
                }
                if let Some(b) = m.get("keepRunning").and_then(|v| v.as_bool()) {
                    cfg.keep_running = b;
                }
                if let Some(b) = m.get("recordAppHistory").and_then(|v| v.as_bool()) {
                    cfg.record_app_history = b;
                }
                if let Some(b) = m.get("confirmEndTask").and_then(|v| v.as_bool()) {
                    cfg.confirm_end_task = b;
                }
                if let Some(b) = m.get("groupByType").and_then(|v| v.as_bool()) {
                    cfg.group_by_type = b;
                }
                if let Some(b) = m.get("cpuPerCore").and_then(|v| v.as_bool()) {
                    cfg.cpu_per_core = b;
                }
                if let Some(b) = m
                    .get("kernelTimes")
                    .or_else(|| m.get("showKernelTimes"))
                    .and_then(|v| v.as_bool())
                {
                    cfg.show_kernel_times = b;
                }
                if let Some(b) = m.get("sideGraphs").and_then(|v| v.as_bool()) {
                    cfg.show_side_graphs = b;
                }
                if let Some(n) = m.get("perfSideW").and_then(|v| v.as_i64()) {
                    cfg.perf_side_w_log = Some((n as i32).clamp(140, 520));
                }
                if let Some(n) = m.get("speed").and_then(|v| v.as_u64()) {
                    cfg.set_speed(n as usize);
                }
                if let Some(n) = m.get("span").and_then(|v| v.as_u64()) {
                    cfg.span = normalize_span(n as usize);
                }
                if let Some(n) = m.get("netUnit").and_then(|v| v.as_u64()) {
                    cfg.net_unit = (n as usize).min(5);
                }
                if let Some(f) = m.get("fontPt").and_then(|v| v.as_f64()) {
                    if (8.0..=14.0).contains(&f) {
                        cfg.font_pt = f as f32;
                    }
                }
                if let Some(s) = m.get("fontFamily").and_then(|v| v.as_str()) {
                    cfg.font_family = s.to_string();
                }
                if let Some(s) = m.get("defaultTab").and_then(|v| v.as_str()) {
                    cfg.default_tab = s.to_string();
                }
                if let Some(s) = m.get("lastTab").and_then(|v| v.as_str()) {
                    cfg.last_tab = s.to_string();
                }
                if let Some(s) = m.get("lastPerfPage").and_then(|v| v.as_str()) {
                    cfg.last_perf_page = s.to_string();
                }
                if let Some(x) = m.get("winX").and_then(|v| v.as_i64()) {
                    cfg.win_x = Some(x as i32);
                }
                if let Some(y) = m.get("winY").and_then(|v| v.as_i64()) {
                    cfg.win_y = Some(y as i32);
                }
                if let Some(w) = m.get("winW").and_then(|v| v.as_u64()) {
                    if w >= 240 {
                        cfg.win_w = Some(w as u32);
                    }
                }
                if let Some(h) = m.get("winH").and_then(|v| v.as_u64()) {
                    if h >= 200 {
                        cfg.win_h = Some(h as u32);
                    }
                }
                if let Some(s) = m.get("winScale").and_then(|v| v.as_f64()) {
                    if s.is_finite() && (0.5..=8.0).contains(&s) {
                        cfg.win_scale = Some(s as f32);
                    }
                }
                if let Some(w) = m.get("fewerW").and_then(|v| v.as_u64()) {
                    if w >= 200 {
                        cfg.fewer_w = Some(w as u32);
                    }
                }
                if let Some(h) = m.get("fewerH").and_then(|v| v.as_u64()) {
                    if h >= 200 {
                        cfg.fewer_h = Some(h as u32);
                    }
                }
                if let Some(arr) = m.get("gpuSlots").and_then(|v| v.as_array()) {
                    let parsed: Vec<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str())
                        .filter(|s| ALL_GPU_METRIC_IDS.contains(s))
                        .map(String::from)
                        .collect();
                    if !parsed.is_empty() {
                        cfg.gpu_slots = parsed;
                    }
                }
            }
        }
        cfg.gpu_slots = cfg.normalized_gpu_slots().to_vec();
        cfg
    }

    pub fn normalized_gpu_slots(&self) -> [String; 6] {
        let mut out: Vec<String> = Vec::with_capacity(6);
        for id in &self.gpu_slots {
            if out.len() < 6 && ALL_GPU_METRIC_IDS.contains(&id.as_str()) && !out.contains(id) {
                out.push(id.clone());
            }
        }
        for id in DEFAULT_GPU_SLOTS {
            if out.len() < 6 && !out.iter().any(|x| x == id) {
                out.push(id.to_string());
            }
        }
        [
            out[0].clone(),
            out[1].clone(),
            out[2].clone(),
            out[3].clone(),
            out[4].clone(),
            out[5].clone(),
        ]
    }

    /// Assign metric `mid` to GPU slot `idx` (0..6); if another slot already shows `mid`, swap them cleanly!
    pub fn set_gpu_slot(&mut self, idx: usize, mid: &str) -> bool {
        if idx >= 6 || !ALL_GPU_METRIC_IDS.contains(&mid) {
            return false;
        }
        let mut slots = self.normalized_gpu_slots();
        if slots[idx] == mid {
            return false;
        }
        if let Some(other) = slots.iter().position(|s| s == mid) {
            slots[other] = slots[idx].clone();
        }
        slots[idx] = mid.to_string();
        self.gpu_slots = slots.to_vec();
        true
    }

    pub fn swap_gpu_slots(&mut self, a: usize, b: usize) -> bool {
        if a >= 6 || b >= 6 || a == b {
            return false;
        }
        let mut slots = self.normalized_gpu_slots();
        slots.swap(a, b);
        self.gpu_slots = slots.to_vec();
        true
    }

    pub fn reset_gpu_slots(&mut self) {
        self.gpu_slots = DEFAULT_GPU_SLOTS.iter().map(|s| (*s).to_string()).collect();
    }

    /// The saved normal-window geometry for a display at `scale`, physical pixels. Saved at
    /// another scale it is scaled along (a 1200×800 window saved at 100 % opens 2400×1600 at
    /// 200 %, before it is clamped to the work area), so it never reopens at its old physical
    /// size with the tabs and search box run off the edge.
    pub fn saved_normal_geom(&self, scale: f32) -> Option<(i32, i32, u32, u32)> {
        let g = (self.win_x?, self.win_y?, self.win_w?, self.win_h?);
        let Some(saved) = self.win_scale.filter(|s| (s - scale).abs() > 0.01 && scale.is_finite() && scale > 0.0) else {
            return Some(g);
        };
        let k = scale / saved;
        let p = |v: i32| (v as f32 * k).round() as i32;
        Some((p(g.0), p(g.1), (p(g.2 as i32).max(1)) as u32, (p(g.3 as i32).max(1)) as u32))
    }

    /// Remember the normal-window geometry (physical pixels at `scale`).
    pub fn set_normal_geom(&mut self, x: i32, y: i32, w: u32, h: u32, scale: f32) {
        self.win_x = Some(x);
        self.win_y = Some(y);
        self.win_w = Some(w.max(240));
        self.win_h = Some(h.max(200));
        self.win_scale = (scale.is_finite() && scale > 0.0).then_some(scale);
    }

    pub fn save_perf_order(&self) {
        let p = ini_config_path();
        if let Some(par) = p.parent() {
            let _ = fs::create_dir_all(par);
        }
        let order_line = format!("order=\"{}\"", self.perf_order.join(","));
        let existing = fs::read_to_string(&p).unwrap_or_default();
        let mut out: Vec<String> = Vec::new();
        let mut in_perf = false;
        let mut wrote_order = false;
        let mut saw_perf = false;
        for ln in existing.lines() {
            let t = ln.trim();
            if t.starts_with('[') && t.ends_with(']') {
                if in_perf && !wrote_order {
                    out.push(order_line.clone());
                    wrote_order = true;
                }
                in_perf = t.eq_ignore_ascii_case("[perf]");
                if in_perf {
                    saw_perf = true;
                }
                out.push(ln.to_string());
                continue;
            }
            if in_perf && t.starts_with("order=") {
                out.push(order_line.clone());
                wrote_order = true;
                continue;
            }
            out.push(ln.to_string());
        }
        if !saw_perf {
            out.push(String::new());
            out.push("[perf]".into());
            out.push(order_line);
        } else if in_perf && !wrote_order {
            out.push(order_line);
        }
        let tmp = p.with_extension("ini.tmp");
        if fs::write(&tmp, out.join("\n") + "\n").is_ok() {
            let _ = fs::rename(&tmp, &p);
        }
    }

    pub fn save(&self) {
        let p = config_path();
        if let Some(par) = p.parent() {
            let _ = fs::create_dir_all(par);
        }
        let mut m = Map::new();
        if let Ok(raw) = fs::read_to_string(&p) {
            if let Ok(Value::Object(old)) = serde_json::from_str::<Value>(&raw) {
                m = old;
            }
        }
        m.insert("themeMode".into(), json!(self.theme_mode));
        m.insert("uiStyleMode".into(), json!(self.ui_style_mode));
        m.insert("alwaysOnTop".into(), json!(self.always_on_top));
        m.insert("minimizeOnUse".into(), json!(self.minimize_on_use));
        m.insert("hideWhenMinimized".into(), json!(self.hide_when_minimized));
        m.insert("trayIcon".into(), json!(self.tray_icon));
        m.insert("keepRunning".into(), json!(self.keep_running));
        m.insert("recordAppHistory".into(), json!(self.record_app_history));
        m.insert("confirmEndTask".into(), json!(self.confirm_end_task));
        m.insert("groupByType".into(), json!(self.group_by_type));
        m.insert("cpuPerCore".into(), json!(self.cpu_per_core));
        m.insert("kernelTimes".into(), json!(self.show_kernel_times));
        m.insert("sideGraphs".into(), json!(self.show_side_graphs));
        if let Some(w) = self.perf_side_w_log {
            m.insert("perfSideW".into(), json!(w.clamp(140, 520)));
        }
        m.insert("speed".into(), json!(self.speed));
        m.insert("span".into(), json!(normalize_span(self.span)));
        m.insert("netUnit".into(), json!(self.net_unit));
        m.insert("fontFamily".into(), json!(self.font_family));
        m.insert("fontPt".into(), json!(self.font_pt));
        m.insert("defaultTab".into(), json!(self.default_tab));
        m.insert("lastTab".into(), json!(self.last_tab));
        m.insert("lastPerfPage".into(), json!(self.last_perf_page));
        if let Some(x) = self.win_x { m.insert("winX".into(), json!(x)); }
        if let Some(y) = self.win_y { m.insert("winY".into(), json!(y)); }
        if let Some(w) = self.win_w { m.insert("winW".into(), json!(w)); }
        if let Some(h) = self.win_h { m.insert("winH".into(), json!(h)); }
        if let Some(s) = self.win_scale { m.insert("winScale".into(), json!((f64::from(s) * 100.0).round() / 100.0)); }
        if let Some(w) = self.fewer_w { m.insert("fewerW".into(), json!(w)); }
        if let Some(h) = self.fewer_h { m.insert("fewerH".into(), json!(h)); }
        m.insert("gpuSlots".into(), json!(self.normalized_gpu_slots()));
        let tmp = p.with_extension("json.tmp");
        if fs::write(&tmp, serde_json::to_string_pretty(&Value::Object(m)).unwrap_or_default()).is_ok() {
            let _ = fs::rename(&tmp, &p);
        }
    }

    pub fn effective_light(&self) -> bool {
        match self.theme_mode.as_str() {
            "light" | "white" => true,
            "dark" => false,
            _ => theme::current_theme().apps_mode == ThemeMode::Light,
        }
    }

    pub fn set_speed(&mut self, spd: usize) {
        let s = spd.min(4);
        if s != 3 {
            self.last_active_speed = s;
        }
        self.speed = s;
    }

    pub fn interval_ms(&self) -> u64 {
        match self.speed {
            4 => 100,
            0 => 500,
            1 => 1000,
            2 => 2000,
            _ => 60_000,
        }
    }

    /// Sample interval used to convert wall-clock `span` seconds into chart sample count.
    /// When Paused (`speed == 3`), preserves the previous active speed (default 1000 ms)
    /// so the visible chart freezes in place instead of collapsing to 2 points.
    pub fn chart_interval_ms(&self) -> u64 {
        let eff = if self.speed == 3 {
            if self.last_active_speed == 3 { 1 } else { self.last_active_speed }
        } else {
            self.speed
        };
        match eff {
            4 => 100,
            0 => 500,
            1 => 1000,
            2 => 2000,
            _ => 1000,
        }
    }

    /// Wall-clock `cfg.span` converted to ring sample count using `chart_interval_ms()`.
    pub fn chart_span_samples(&self) -> usize {
        let iv = self.chart_interval_ms().max(100);
        ((self.span as u64).saturating_mul(1000) / iv)
            .clamp(2, crate::telemetry::RING_CAP as u64) as usize
    }
}

// ---------------------------------------------------------------------------
// Per-tab customizable logical column widths + atomic `state.json` persistence
// ---------------------------------------------------------------------------

pub const COL_MIN_LOGICAL: i32 = 40;
pub const COL_MAX_LOGICAL: i32 = 1200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TableKind {
    Processes,
    AppHistory,
    Startup,
    Users,
    Details,
    Services,
}

impl TableKind {
    pub const ALL: [Self; 6] = [
        Self::Processes,
        Self::AppHistory,
        Self::Startup,
        Self::Users,
        Self::Details,
        Self::Services,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Processes => "processes",
            Self::AppHistory => "app_history",
            Self::Startup => "startup",
            Self::Users => "users",
            Self::Details => "details",
            Self::Services => "services",
        }
    }

    pub fn col_count(self) -> usize {
        match self {
            Self::Processes => 10,
            Self::AppHistory => 5,
            Self::Startup => 4,
            Self::Users => 6,
            Self::Details => 9,
            Self::Services => 6,
        }
    }

    /// Exact 1:1 default logical column widths matching C++/Qt6 `nfua-taskmgr` proportions.
    pub fn default_widths(self, tw_log: i32) -> Vec<i32> {
        let tw = tw_log.max(320);
        match self {
            Self::Processes => {
                // Status(76) + CPU(64) + Memory(92) + Disk(76) + Network(78) + GPU(56)
                // + GPU engine(124) + Power usage(114) + Power usage trend(144) = 824
                let name = (tw - 824).max(170);
                vec![name, 76, 64, 92, 76, 78, 56, 124, 114, 144]
            }
            Self::AppHistory => {
                let name = 300.min((tw - 460).max(180));
                vec![name, 130, 130, 130, 135]
            }
            Self::Startup => {
                let imp = (tw - 610).max(120);
                vec![240, 260, 110, imp]
            }
            Self::Users => {
                // Status(84) + CPU(76) + Memory(106) + Disk(96) + Network(104) = 466
                let user = (tw - 466).max(170);
                vec![user, 84, 76, 106, 96, 104]
            }
            Self::Details => {
                // Name(164)+PID(68)+Status(76)+User(98)+CPU(52)+Mem(106)+Threads(58)+Priority(86) = 708
                let cmd = (tw - 708).max(120);
                vec![164, 68, 76, 98, 52, 106, 58, 86, cmd]
            }
            Self::Services => {
                // Name(230)+PID(64)+Status(92)+Group(76)+Startup type(156) = 618
                let desc = (tw - 618).max(140);
                vec![230, 64, desc, 92, 76, 156]
            }
        }
    }
}

pub fn state_path() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("taskmgr")
        .join("state.json")
}

#[derive(Debug, Clone, Default)]
pub struct ColumnWidths {
    pub custom: std::collections::HashMap<TableKind, Vec<i32>>,
}

impl ColumnWidths {
    pub fn load() -> Self {
        Self::load_from_path(&state_path())
    }

    pub fn load_from_path(path: &std::path::Path) -> Self {
        let mut out = Self::default();
        let Ok(raw) = fs::read_to_string(path) else {
            return out;
        };
        let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&raw) else {
            return out;
        };
        let Some(Value::Object(cw_map)) = root.get("columnWidths") else {
            return out;
        };
        for tab in TableKind::ALL {
            let val = cw_map.get(tab.key()).or_else(|| {
                if tab == TableKind::AppHistory {
                    cw_map.get("history")
                } else {
                    None
                }
            });
            let Some(Value::Array(arr)) = val else {
                continue;
            };
            if arr.len() != tab.col_count() {
                continue;
            }
            let mut parsed = Vec::with_capacity(arr.len());
            let mut valid = true;
            for item in arr {
                if let Some(n) = item.as_i64() {
                    let clamped = n.clamp(COL_MIN_LOGICAL as i64, COL_MAX_LOGICAL as i64) as i32;
                    parsed.push(clamped);
                } else if let Some(f) = item.as_f64() {
                    if f.is_finite() {
                        let clamped = f
                            .round()
                            .clamp(COL_MIN_LOGICAL as f64, COL_MAX_LOGICAL as f64)
                            as i32;
                        parsed.push(clamped);
                    } else {
                        valid = false;
                        break;
                    }
                } else {
                    valid = false;
                    break;
                }
            }
            if valid && parsed.len() == tab.col_count() {
                out.custom.insert(tab, parsed);
            }
        }
        out
    }

    pub fn effective(&self, tab: TableKind, tw_log: i32) -> Vec<i32> {
        if let Some(w) = self.custom.get(&tab) {
            if w.len() == tab.col_count() {
                return w
                    .iter()
                    .map(|&v| v.clamp(COL_MIN_LOGICAL, COL_MAX_LOGICAL))
                    .collect();
            }
        }
        tab.default_widths(tw_log)
    }

    pub fn set_col(&mut self, tab: TableKind, col: usize, width_log: i32, tw_log: i32) -> bool {
        if col >= tab.col_count() {
            return false;
        }
        let clamped = width_log.clamp(COL_MIN_LOGICAL, COL_MAX_LOGICAL);
        let entry = self
            .custom
            .entry(tab)
            .or_insert_with(|| tab.default_widths(tw_log));
        if entry.len() != tab.col_count() {
            *entry = tab.default_widths(tw_log);
        }
        if entry[col] != clamped {
            entry[col] = clamped;
            true
        } else {
            false
        }
    }

    pub fn reset_tab(&mut self, tab: TableKind) -> bool {
        self.custom.remove(&tab).is_some()
    }

    pub fn save(&self) {
        self.save_to_path(&state_path());
    }

    pub fn save_to_path(&self, path: &std::path::Path) {
        if let Some(par) = path.parent() {
            let _ = fs::create_dir_all(par);
        }
        let mut root = Map::new();
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(Value::Object(old)) = serde_json::from_str::<Value>(&raw) {
                root = old;
            }
        }
        let mut cw_map = Map::new();
        for tab in TableKind::ALL {
            if let Some(widths) = self.custom.get(&tab) {
                if widths.len() == tab.col_count() {
                    let clamped: Vec<i32> = widths
                        .iter()
                        .map(|&v| v.clamp(COL_MIN_LOGICAL, COL_MAX_LOGICAL))
                        .collect();
                    cw_map.insert(tab.key().into(), json!(clamped));
                }
            }
        }
        root.insert("columnWidths".into(), Value::Object(cw_map));
        let tmp = path.with_extension("json.tmp");
        if let Ok(encoded) = serde_json::to_string_pretty(&Value::Object(root)) {
            if fs::write(&tmp, encoded).is_ok() {
                let _ = fs::rename(&tmp, path);
            }
        }
    }
}

#[cfg(test)]
mod geom_tests {
    use super::*;

    #[test]
    fn saved_geometry_follows_a_scale_change() {
        let mut cfg = TaskMgrConfig::default();
        cfg.set_normal_geom(300, 120, 1200, 800, 1.0);
        assert_eq!(cfg.saved_normal_geom(1.0), Some((300, 120, 1200, 800)));
        // Reopened at 200 % and 150 %: same logical size and spot, not the old physical one.
        assert_eq!(cfg.saved_normal_geom(2.0), Some((600, 240, 2400, 1600)));
        assert_eq!(cfg.saved_normal_geom(1.5), Some((450, 180, 1800, 1200)));
        // Saved at 200 %, back at 125 %.
        cfg.set_normal_geom(100, 60, 2000, 1400, 2.0);
        assert_eq!(cfg.saved_normal_geom(1.25), Some((63, 38, 1250, 875)));
        // Old files without a scale: taken as they are.
        cfg.win_scale = None;
        assert_eq!(cfg.saved_normal_geom(2.0), Some((100, 60, 2000, 1400)));
    }

    #[test]
    fn the_scale_is_stored_with_the_geometry() {
        let dir = std::env::temp_dir().join(format!("nfua-tm-geom-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let json = dir.join("taskmgr.json");
        fs::write(&json, r#"{"winX": 10, "winY": 20, "winW": 1440, "winH": 960, "winScale": 1.5}"#).unwrap();
        let cfg = TaskMgrConfig::load_from_paths(&dir.join("none.ini"), &json);
        assert_eq!(cfg.win_scale, Some(1.5));
        assert_eq!(cfg.saved_normal_geom(1.0), Some((7, 13, 960, 640)));
        fs::write(&json, r#"{"winX": 10, "winY": 20, "winW": 1440, "winH": 960, "winScale": 99}"#).unwrap();
        assert_eq!(TaskMgrConfig::load_from_paths(&dir.join("none.ini"), &json).win_scale, None, "nonsense ignored");
        let _ = fs::remove_dir_all(&dir);
    }
}
