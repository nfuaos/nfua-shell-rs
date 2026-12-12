//! Exact NFUA Paint theme palette, 28-colour swatch grid, tool definitions,
//! and drop-in `config.json` + CLI (`--status`, `--keys`, `--get`, `--set`) contract.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::i18n;
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::theme::{self as shell_theme, ThemeMode};
use serde_json::{json, Map, Value};

/// Standard 96/72 pt-to-px ratio: `9 pt` = `12.0` logical px (`24` phys px at 200%).
pub const PT_TO_PX: f32 = 96.0 / 72.0;
pub const UI_FONT_PT: f32 = 9.0;
pub const UI_FONT_LOGICAL_PX: f32 = UI_FONT_PT * PT_TO_PX; // 12.0 -> 24px @ 200%
pub const SMALL_FONT_LOGICAL_PX: f32 = 8.0 * PT_TO_PX; // 10.67 -> 21px @ 200%

/// Exact 28 default colours (2 rows x 14 columns) matching `nfua-paint/widgets.py`.
pub const DEFAULT_PALETTE: [(u8, u8, u8); 28] = [
    (0x00, 0x00, 0x00),
    (0x80, 0x80, 0x80),
    (0x80, 0x00, 0x00),
    (0x80, 0x80, 0x00),
    (0x00, 0x80, 0x00),
    (0x00, 0x80, 0x80),
    (0x00, 0x00, 0x80),
    (0x80, 0x00, 0x80),
    (0x80, 0x80, 0x40),
    (0x00, 0x40, 0x40),
    (0x00, 0x80, 0xff),
    (0x00, 0x40, 0x80),
    (0x40, 0x00, 0xff),
    (0x80, 0x40, 0x00),
    (0xff, 0xff, 0xff),
    (0xc0, 0xc0, 0xc0),
    (0xff, 0x00, 0x00),
    (0xff, 0xff, 0x00),
    (0x00, 0xff, 0x00),
    (0x00, 0xff, 0xff),
    (0x00, 0x00, 0xff),
    (0xff, 0x00, 0xff),
    (0xff, 0xff, 0x80),
    (0x00, 0xff, 0x80),
    (0x80, 0xff, 0xff),
    (0x80, 0x80, 0xff),
    (0xff, 0x00, 0x80),
    (0xff, 0x80, 0x40),
];

/// Exact paired dark/light UI colour table matching `nfua-paint/ui.py` `PAIRS`.
#[derive(Debug, Clone, Copy)]
pub struct PaintPalette {
    pub title: (u8, u8, u8),
    pub bg: (u8, u8, u8),
    pub deep: (u8, u8, u8),
    pub line: (u8, u8, u8),
    pub border: (u8, u8, u8),
    pub hover: (u8, u8, u8),
    pub press: (u8, u8, u8),
    pub checked: (u8, u8, u8),
    pub text: (u8, u8, u8),
    pub dim: (u8, u8, u8),
    pub grey: (u8, u8, u8),
    pub dis: (u8, u8, u8),
    pub accent: (u8, u8, u8),
    pub accent_hi: (u8, u8, u8),
    pub snap: (u8, u8, u8),
    pub dialog: (u8, u8, u8),
    pub field: (u8, u8, u8),
    pub field_border: (u8, u8, u8),
    pub btn: (u8, u8, u8),
    pub btn_border: (u8, u8, u8),
    pub sb_track: (u8, u8, u8),
    pub sb_handle: (u8, u8, u8),
    pub menu_bg: (u8, u8, u8),
    pub menu_border: (u8, u8, u8),
    pub menu_sel: (u8, u8, u8),
    pub menu_sep: (u8, u8, u8),
    pub fillbox: (u8, u8, u8),
    pub swatch_edge: (u8, u8, u8),
    pub swatch_hover: (u8, u8, u8),
}

impl PaintPalette {
    pub fn for_mode(dark: bool, accent_override: Option<(u8, u8, u8)>) -> Self {
        // Checked states, borders and buttons are drawn in the accent on the toolbar / dialog
        // surface: lift or darken it there when the user's accent would blend in.
        let surface = if dark { (0x2b, 0x2b, 0x2b) } else { (0xf0, 0xf0, 0xf0) };
        let accent = shell_theme::ensure_visible_on_bg(
            accent_override.unwrap_or((0x00, 0x78, 0xd7)),
            surface,
            3.5,
        );
        let accent_hi = (
            accent.0.saturating_add(26),
            accent.1.saturating_add(18),
            accent.2.saturating_add(15),
        );
        if dark {
            Self {
                title: (0x2b, 0x2b, 0x2b),
                bg: (0x20, 0x20, 0x20),
                deep: (0x19, 0x19, 0x19),
                line: (0x3c, 0x3c, 0x3c),
                border: (0x53, 0x53, 0x53),
                hover: (0x41, 0x41, 0x41),
                press: (0x5a, 0x5a, 0x5a),
                checked: (0x4d, 0x4d, 0x4d),
                text: (0xff, 0xff, 0xff),
                dim: (0xc8, 0xc8, 0xc8),
                grey: (0x7a, 0x7a, 0x7a),
                dis: (0x6d, 0x6d, 0x6d),
                accent,
                accent_hi,
                snap: (0x00, 0xc8, 0xff),
                dialog: (0x2b, 0x2b, 0x2b),
                field: (0x1f, 0x1f, 0x1f),
                field_border: (0x6d, 0x6d, 0x6d),
                btn: (0x33, 0x33, 0x33),
                btn_border: (0x9b, 0x9b, 0x9b),
                sb_track: (0x17, 0x17, 0x17),
                sb_handle: (0x4d, 0x4d, 0x4d),
                menu_bg: (0x2b, 0x2b, 0x2b),
                menu_border: (0xa0, 0xa0, 0xa0),
                menu_sel: (0x41, 0x41, 0x41),
                menu_sep: (0x80, 0x80, 0x80),
                fillbox: (0x9a, 0x9a, 0x9a),
                swatch_edge: (0x8a, 0x8a, 0x8a),
                swatch_hover: (0xff, 0xff, 0xff),
            }
        } else {
            Self {
                title: (0xf5, 0xf6, 0xf7),
                bg: (0xd0, 0xd0, 0xd0),
                deep: (0xff, 0xff, 0xff),
                line: (0xd7, 0xd7, 0xd7),
                border: (0xad, 0xad, 0xad),
                hover: (0xe5, 0xf3, 0xff),
                press: (0xcc, 0xe4, 0xf7),
                checked: (0xcc, 0xe8, 0xff),
                text: (0x00, 0x00, 0x00),
                dim: (0x57, 0x57, 0x57),
                grey: (0x83, 0x83, 0x83),
                dis: (0x6d, 0x6d, 0x6d),
                accent,
                accent_hi,
                snap: (0x00, 0xc8, 0xff),
                dialog: (0xf0, 0xf0, 0xf0),
                field: (0xff, 0xff, 0xff),
                field_border: (0x7a, 0x7a, 0x7a),
                btn: (0xe1, 0xe1, 0xe1),
                btn_border: (0xad, 0xad, 0xad),
                sb_track: (0xf0, 0xf0, 0xf0),
                sb_handle: (0xcd, 0xcd, 0xcd),
                menu_bg: (0xf2, 0xf2, 0xf2),
                menu_border: (0x8c, 0x8c, 0x8c),
                menu_sel: (0x91, 0xc9, 0xf7),
                menu_sep: (0xd7, 0xd7, 0xd7),
                fillbox: (0x8c, 0x8c, 0x8c),
                swatch_edge: (0x76, 0x76, 0x76),
                swatch_hover: (0x00, 0x00, 0x00),
            }
        }
    }
}

/// All 16 tools in the exact left toolbox order (2 columns x 8 rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolKind {
    Free,
    Select,
    Eraser,
    Fill,
    Picker,
    Crop,
    Pencil,
    Brush,
    Highlighter,
    Text,
    Line,
    Arrow,
    Rect,
    Ellipse,
    Blur,
    Pixelate,
}

pub const TOOLBOX_ORDER: [ToolKind; 16] = [
    ToolKind::Free,
    ToolKind::Select,
    ToolKind::Eraser,
    ToolKind::Fill,
    ToolKind::Picker,
    ToolKind::Crop,
    ToolKind::Pencil,
    ToolKind::Brush,
    ToolKind::Highlighter,
    ToolKind::Text,
    ToolKind::Line,
    ToolKind::Arrow,
    ToolKind::Rect,
    ToolKind::Ellipse,
    ToolKind::Blur,
    ToolKind::Pixelate,
];

impl ToolKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Select => "select",
            Self::Eraser => "eraser",
            Self::Fill => "fill",
            Self::Picker => "picker",
            Self::Crop => "crop",
            Self::Pencil => "pencil",
            Self::Brush => "brush",
            Self::Highlighter => "highlighter",
            Self::Text => "text",
            Self::Line => "line",
            Self::Arrow => "arrow",
            Self::Rect => "rect",
            Self::Ellipse => "ellipse",
            Self::Blur => "blur",
            Self::Pixelate => "pixelate",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "free" => Some(Self::Free),
            "select" => Some(Self::Select),
            "eraser" => Some(Self::Eraser),
            "fill" => Some(Self::Fill),
            "picker" => Some(Self::Picker),
            "crop" => Some(Self::Crop),
            "pencil" => Some(Self::Pencil),
            "brush" => Some(Self::Brush),
            "highlighter" => Some(Self::Highlighter),
            "text" => Some(Self::Text),
            "line" => Some(Self::Line),
            "arrow" => Some(Self::Arrow),
            "rect" => Some(Self::Rect),
            "ellipse" => Some(Self::Ellipse),
            "blur" => Some(Self::Blur),
            "pixelate" => Some(Self::Pixelate),
            _ => None,
        }
    }

    pub fn raw_label(self) -> &'static str {
        match self {
            Self::Free => "Free-form selection",
            Self::Select => "Rectangle selection",
            Self::Eraser => "Eraser",
            Self::Fill => "Fill with colour",
            Self::Picker => "Colour picker",
            Self::Crop => "Crop",
            Self::Pencil => "Pencil",
            Self::Brush => "Brush",
            Self::Highlighter => "Highlighter",
            Self::Text => "Text",
            Self::Line => "Line",
            Self::Arrow => "Arrow",
            Self::Rect => "Rectangle",
            Self::Ellipse => "Ellipse",
            Self::Blur => "Blur a rectangle",
            Self::Pixelate => "Pixelate a rectangle",
        }
    }

    pub fn label(self) -> &'static str {
        i18n::tr(self.raw_label())
    }

    pub fn shortcut_letter(self) -> char {
        match self {
            Self::Select => 'S',
            Self::Free => 'F',
            Self::Crop => 'C',
            Self::Pencil => 'P',
            Self::Brush => 'B',
            Self::Highlighter => 'H',
            Self::Eraser => 'E',
            Self::Fill => 'G',
            Self::Text => 'T',
            Self::Picker => 'I',
            Self::Line => 'L',
            Self::Arrow => 'A',
            Self::Rect => 'R',
            Self::Ellipse => 'O',
            Self::Blur => 'U',
            Self::Pixelate => 'M',
        }
    }

    /// Presets for the left OptionsBox under the tool grid (`widgets.py:BOX_CHOICES`).
    pub fn box_presets(self) -> &'static [i32] {
        match self {
            Self::Pencil => &[1, 2, 3, 5],
            Self::Brush => &[2, 4, 8, 14, 22],
            Self::Highlighter => &[8, 14, 20, 30],
            Self::Eraser => &[4, 8, 16, 28],
            Self::Line => &[1, 2, 3, 5, 8],
            Self::Arrow => &[2, 3, 5, 8],
            Self::Rect | Self::Ellipse => &[1, 2, 3, 5],
            Self::Text => &[16, 24, 32, 48, 72],
            Self::Fill => &[0, 5, 10, 25, 50],
            Self::Blur => &[4, 8, 12, 20],
            Self::Pixelate => &[6, 10, 16, 24],
            Self::Free | Self::Select | Self::Picker | Self::Crop => &[],
        }
    }

    pub fn has_size(self) -> bool {
        matches!(
            self,
            Self::Pencil
                | Self::Brush
                | Self::Highlighter
                | Self::Eraser
                | Self::Line
                | Self::Arrow
                | Self::Rect
                | Self::Ellipse
                | Self::Text
                | Self::Blur
                | Self::Pixelate
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShapeMode {
    Outline,
    Both,
    Fill,
}

impl ShapeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Outline => "outline",
            Self::Both => "both",
            Self::Fill => "fill",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Outline => i18n::tr("Outline"),
            Self::Fill => i18n::tr("Filled (colour 1)"),
            Self::Both => i18n::tr("Outline + fill (colour 2)"),
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "outline" => Some(Self::Outline),
            "both" => Some(Self::Both),
            "fill" => Some(Self::Fill),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Outline => Self::Fill,
            Self::Fill => Self::Both,
            Self::Both => Self::Outline,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolSettings {
    pub pencil_size: i32,
    pub brush_size: i32,
    pub highlighter_size: i32,
    pub eraser_size: i32,
    pub line_size: i32,
    pub line_smooth: bool,
    pub arrow_size: i32,
    pub arrow_smooth: bool,
    pub rect_size: i32,
    pub rect_mode: ShapeMode,
    pub rect_smooth: bool,
    pub ellipse_size: i32,
    pub ellipse_mode: ShapeMode,
    pub ellipse_smooth: bool,
    pub text_size: i32,
    pub text_bold: bool,
    pub text_italic: bool,
    pub text_smooth: bool,
    pub text_opaque: bool,
    pub fill_tol: i32,
    pub blur_size: i32,
    pub pixelate_size: i32,
    pub crop_aspect: String,
    pub crop_custom: String,
    pub crop_portrait: bool,
    pub crop_snap: bool,
    pub crop_tol: i32,
}

impl Default for ToolSettings {
    fn default() -> Self {
        Self {
            pencil_size: 1,
            brush_size: 10,
            highlighter_size: 18,
            eraser_size: 16,
            line_size: 3,
            line_smooth: true,
            arrow_size: 5,
            arrow_smooth: true,
            rect_size: 3,
            rect_mode: ShapeMode::Outline,
            rect_smooth: true,
            ellipse_size: 3,
            ellipse_mode: ShapeMode::Outline,
            ellipse_smooth: true,
            text_size: 32,
            text_bold: false,
            text_italic: false,
            text_smooth: true,
            text_opaque: false,
            fill_tol: 10,
            blur_size: 10,
            pixelate_size: 12,
            crop_aspect: "Free".into(),
            crop_custom: "5:4".into(),
            crop_portrait: false,
            crop_snap: true,
            crop_tol: 8,
        }
    }
}

impl ToolSettings {
    pub fn size_for(&self, t: ToolKind) -> i32 {
        match t {
            ToolKind::Pencil => self.pencil_size,
            ToolKind::Brush => self.brush_size,
            ToolKind::Highlighter => self.highlighter_size,
            ToolKind::Eraser => self.eraser_size,
            ToolKind::Line => self.line_size,
            ToolKind::Arrow => self.arrow_size,
            ToolKind::Rect => self.rect_size,
            ToolKind::Ellipse => self.ellipse_size,
            ToolKind::Text => self.text_size,
            ToolKind::Fill => self.fill_tol,
            ToolKind::Blur => self.blur_size,
            ToolKind::Pixelate => self.pixelate_size,
            _ => 1,
        }
    }

    pub fn set_size_for(&mut self, t: ToolKind, val: i32) {
        let clamped = match t {
            ToolKind::Fill => val.clamp(0, 100),
            ToolKind::Text => val.clamp(4, 1000),
            ToolKind::Blur => val.clamp(1, 200),
            ToolKind::Pixelate => val.clamp(2, 200),
            _ => val.clamp(1, 500),
        };
        match t {
            ToolKind::Pencil => self.pencil_size = clamped,
            ToolKind::Brush => self.brush_size = clamped,
            ToolKind::Highlighter => self.highlighter_size = clamped,
            ToolKind::Eraser => self.eraser_size = clamped,
            ToolKind::Line => self.line_size = clamped,
            ToolKind::Arrow => self.arrow_size = clamped,
            ToolKind::Rect => self.rect_size = clamped,
            ToolKind::Ellipse => self.ellipse_size = clamped,
            ToolKind::Text => self.text_size = clamped,
            ToolKind::Fill => self.fill_tol = clamped,
            ToolKind::Blur => self.blur_size = clamped,
            ToolKind::Pixelate => self.pixelate_size = clamped,
            _ => {}
        }
    }

    pub fn smooth_for(&self, t: ToolKind) -> bool {
        match t {
            ToolKind::Line => self.line_smooth,
            ToolKind::Arrow => self.arrow_smooth,
            ToolKind::Rect => self.rect_smooth,
            ToolKind::Ellipse => self.ellipse_smooth,
            ToolKind::Text => self.text_smooth,
            ToolKind::Brush | ToolKind::Highlighter => true,
            _ => false,
        }
    }

    pub fn set_smooth_for(&mut self, t: ToolKind, on: bool) {
        match t {
            ToolKind::Line => self.line_smooth = on,
            ToolKind::Arrow => self.arrow_smooth = on,
            ToolKind::Rect => self.rect_smooth = on,
            ToolKind::Ellipse => self.ellipse_smooth = on,
            ToolKind::Text => self.text_smooth = on,
            _ => {}
        }
    }

    pub fn shape_mode_for(&self, t: ToolKind) -> ShapeMode {
        match t {
            ToolKind::Ellipse => self.ellipse_mode,
            _ => self.rect_mode,
        }
    }

    pub fn set_shape_mode_for(&mut self, t: ToolKind, m: ShapeMode) {
        match t {
            ToolKind::Ellipse => self.ellipse_mode = m,
            ToolKind::Rect => self.rect_mode = m,
            _ => {}
        }
    }
}

#[derive(Debug, Clone)]
pub struct PaintConfig {
    pub geometry: Option<[i32; 4]>,
    pub maximized: bool,
    pub tool: ToolKind,
    pub color1: (u8, u8, u8),
    pub color2: (u8, u8, u8),
    pub palette: [(u8, u8, u8); 28],
    pub jpeg_quality: i32,
    pub webp_quality: i32,
    pub last_dir: String,
    pub grid: bool,
    pub statusbar: bool,
    pub recent: Vec<String>,
    pub new_size: (u32, u32),
    pub opts: ToolSettings,
}

impl Default for PaintConfig {
    fn default() -> Self {
        Self {
            geometry: None,
            maximized: true,
            tool: ToolKind::Brush,
            color1: (0xff, 0x00, 0x00),
            color2: (0xff, 0xff, 0xff),
            palette: DEFAULT_PALETTE,
            jpeg_quality: 92,
            webp_quality: 90,
            last_dir: String::new(),
            grid: false,
            statusbar: true,
            recent: Vec::new(),
            new_size: (1600, 900),
            opts: ToolSettings::default(),
        }
    }
}

pub fn config_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_PAINT_CONFIG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("paint")
        .join("config.json")
}

/// Saturating `i64 -> i32` for numbers read from a (possibly hand-edited) config file, so
/// `4294967297` stays huge (and is clamped) instead of wrapping to `1`.
pub(crate) fn sat_i32(v: i64) -> i32 {
    v.clamp(i32::MIN as i64, i32::MAX as i64) as i32
}

pub fn run_dir() -> PathBuf {
    if let Ok(p) = env::var("NFUA_PAINT_RUN") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::xdg_base(XdgKind::Cache)
        .join("nfua")
        .join("paint")
        .join("run")
}

pub fn parse_hex_color(s: &str) -> Option<(u8, u8, u8)> {
    let t = s.trim().trim_start_matches('#');
    if t.len() == 6 {
        let v = u32::from_str_radix(t, 16).ok()?;
        Some((((v >> 16) & 0xff) as u8, ((v >> 8) & 0xff) as u8, (v & 0xff) as u8))
    } else if t.len() == 8 {
        // #aarrggbb format used by Qt/cfgcli
        let v = u32::from_str_radix(t, 16).ok()?;
        Some((((v >> 16) & 0xff) as u8, ((v >> 8) & 0xff) as u8, (v & 0xff) as u8))
    } else {
        None
    }
}

pub fn rgb_to_hex_argb(c: (u8, u8, u8)) -> String {
    format!("#ff{:02x}{:02x}{:02x}", c.0, c.1, c.2)
}

pub fn rgb_to_hex(c: (u8, u8, u8)) -> String {
    format!("#{:02x}{:02x}{:02x}", c.0, c.1, c.2)
}

impl PaintConfig {
    pub fn load(path: &Path) -> Self {
        let mut cfg = Self::default();
        let Ok(raw) = fs::read_to_string(path) else {
            return cfg;
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
            return cfg;
        };
        if let Some(Value::Array(arr)) = map.get("geometry") {
            if arr.len() == 4 {
                if let (Some(x), Some(y), Some(w), Some(h)) = (
                    arr[0].as_i64(),
                    arr[1].as_i64(),
                    arr[2].as_i64(),
                    arr[3].as_i64(),
                ) {
                    cfg.geometry = Some([sat_i32(x), sat_i32(y), sat_i32(w), sat_i32(h)]);
                }
            }
        }
        if let Some(b) = map.get("maximized").and_then(|v| v.as_bool()) {
            cfg.maximized = b;
        }
        if let Some(s) = map.get("tool").and_then(|v| v.as_str()) {
            if let Some(t) = ToolKind::from_name(s) {
                if t != ToolKind::Crop {
                    cfg.tool = t;
                }
            }
        }
        if let Some(s) = map.get("color1").and_then(|v| v.as_str()) {
            if let Some(c) = parse_hex_color(s) {
                cfg.color1 = c;
            }
        }
        if let Some(s) = map.get("color2").and_then(|v| v.as_str()) {
            if let Some(c) = parse_hex_color(s) {
                cfg.color2 = c;
            }
        }
        if let Some(Value::Array(pal)) = map.get("palette") {
            if pal.len() == 28 {
                let parsed: Vec<(u8, u8, u8)> = pal
                    .iter()
                    .filter_map(|v| v.as_str().and_then(parse_hex_color))
                    .collect();
                if parsed.len() == 28 {
                    cfg.palette.copy_from_slice(&parsed);
                }
            }
        }
        if let Some(v) = map.get("jpeg_quality").and_then(|v| v.as_i64()) {
            cfg.jpeg_quality = sat_i32(v).clamp(1, 100);
        }
        if let Some(v) = map.get("webp_quality").and_then(|v| v.as_i64()) {
            cfg.webp_quality = sat_i32(v).clamp(1, 100);
        }
        if let Some(s) = map.get("last_dir").and_then(|v| v.as_str()) {
            cfg.last_dir = s.to_string();
        }
        if let Some(b) = map.get("grid").and_then(|v| v.as_bool()) {
            cfg.grid = b;
        }
        if let Some(b) = map.get("statusbar").and_then(|v| v.as_bool()) {
            cfg.statusbar = b;
        }
        if let Some(Value::Array(ns)) = map.get("new_size") {
            if ns.len() == 2 {
                if let (Some(w), Some(h)) = (ns[0].as_u64(), ns[1].as_u64()) {
                    cfg.new_size = (w.clamp(1, 16000) as u32, h.clamp(1, 16000) as u32);
                }
            }
        }
        if let Some(Value::Object(opts)) = map.get("opts") {
            let get_i = |tool: &str, key: &str| -> Option<i32> {
                opts.get(tool)?.get(key)?.as_i64().map(sat_i32)
            };
            let get_b = |tool: &str, key: &str| -> Option<bool> {
                opts.get(tool)?.get(key)?.as_bool()
            };
            let get_s = |tool: &str, key: &str| -> Option<&str> {
                opts.get(tool)?.get(key)?.as_str()
            };
            if let Some(v) = get_i("pencil", "size") { cfg.opts.pencil_size = v.clamp(1, 500); }
            if let Some(v) = get_i("brush", "size") { cfg.opts.brush_size = v.clamp(1, 500); }
            if let Some(v) = get_i("highlighter", "size") { cfg.opts.highlighter_size = v.clamp(1, 500); }
            if let Some(v) = get_i("eraser", "size") { cfg.opts.eraser_size = v.clamp(1, 500); }
            if let Some(v) = get_i("line", "size") { cfg.opts.line_size = v.clamp(1, 500); }
            if let Some(v) = get_b("line", "smooth") { cfg.opts.line_smooth = v; }
            if let Some(v) = get_i("arrow", "size") { cfg.opts.arrow_size = v.clamp(1, 500); }
            if let Some(v) = get_b("arrow", "smooth") { cfg.opts.arrow_smooth = v; }
            if let Some(v) = get_i("rect", "size") { cfg.opts.rect_size = v.clamp(1, 500); }
            if let Some(v) = get_s("rect", "mode").and_then(ShapeMode::from_str_opt) { cfg.opts.rect_mode = v; }
            if let Some(v) = get_b("rect", "smooth") { cfg.opts.rect_smooth = v; }
            if let Some(v) = get_i("ellipse", "size") { cfg.opts.ellipse_size = v.clamp(1, 500); }
            if let Some(v) = get_s("ellipse", "mode").and_then(ShapeMode::from_str_opt) { cfg.opts.ellipse_mode = v; }
            if let Some(v) = get_b("ellipse", "smooth") { cfg.opts.ellipse_smooth = v; }
            if let Some(v) = get_i("text", "size") { cfg.opts.text_size = v.clamp(4, 1000); }
            if let Some(v) = get_b("text", "bold") { cfg.opts.text_bold = v; }
            if let Some(v) = get_b("text", "italic") { cfg.opts.text_italic = v; }
            if let Some(v) = get_b("text", "smooth") { cfg.opts.text_smooth = v; }
            if let Some(v) = get_b("text", "opaque") { cfg.opts.text_opaque = v; }
            if let Some(v) = get_i("fill", "tol") { cfg.opts.fill_tol = v.clamp(0, 100); }
            if let Some(v) = get_i("blur", "size") { cfg.opts.blur_size = v.clamp(1, 200); }
            if let Some(v) = get_i("pixelate", "size") { cfg.opts.pixelate_size = v.clamp(2, 200); }
            if let Some(v) = get_s("crop", "aspect") { cfg.opts.crop_aspect = v.to_string(); }
            if let Some(v) = get_s("crop", "custom") { cfg.opts.crop_custom = v.to_string(); }
            if let Some(v) = get_b("crop", "portrait") { cfg.opts.crop_portrait = v; }
            if let Some(v) = get_b("crop", "snap") { cfg.opts.crop_snap = v; }
            if let Some(v) = get_i("crop", "tol") { cfg.opts.crop_tol = v.clamp(0, 100); }
        }
        cfg
    }

    pub fn to_json(&self) -> Value {
        json!({
            "geometry": self.geometry,
            "maximized": self.maximized,
            "tool": self.tool.name(),
            "color1": rgb_to_hex_argb(self.color1),
            "color2": rgb_to_hex_argb(self.color2),
            "custom_colors": [],
            "palette": self.palette.iter().map(|&c| rgb_to_hex(c)).collect::<Vec<_>>(),
            "jpeg_quality": self.jpeg_quality,
            "webp_quality": self.webp_quality,
            "last_dir": self.last_dir,
            "grid": self.grid,
            "statusbar": self.statusbar,
            "recent": self.recent,
            "new_size": [self.new_size.0, self.new_size.1],
            "opts": {
                "pencil": {"size": self.opts.pencil_size},
                "brush": {"size": self.opts.brush_size},
                "highlighter": {"size": self.opts.highlighter_size},
                "eraser": {"size": self.opts.eraser_size},
                "line": {"size": self.opts.line_size, "smooth": self.opts.line_smooth},
                "arrow": {"size": self.opts.arrow_size, "smooth": self.opts.arrow_smooth},
                "rect": {"size": self.opts.rect_size, "mode": self.opts.rect_mode.as_str(), "smooth": self.opts.rect_smooth},
                "ellipse": {"size": self.opts.ellipse_size, "mode": self.opts.ellipse_mode.as_str(), "smooth": self.opts.ellipse_smooth},
                "text": {
                    "size": self.opts.text_size,
                    "bold": self.opts.text_bold,
                    "italic": self.opts.text_italic,
                    "smooth": self.opts.text_smooth,
                    "opaque": self.opts.text_opaque
                },
                "fill": {"tol": self.opts.fill_tol},
                "blur": {"size": self.opts.blur_size},
                "pixelate": {"size": self.opts.pixelate_size},
                "crop": {
                    "aspect": self.opts.crop_aspect,
                    "custom": self.opts.crop_custom,
                    "portrait": self.opts.crop_portrait,
                    "snap": self.opts.crop_snap,
                    "tol": self.opts.crop_tol
                }
            }
        })
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_string_pretty(&self.to_json()).map_err(|e| e.to_string())?;
        fs::write(&tmp, body).map_err(|e| e.to_string())?;
        fs::rename(&tmp, path).map_err(|e| e.to_string())
    }
}

// ---------------------------------------------------------------------------
// Exact `cfgcli.py` contract: --status / --keys [--json] / --get / --set
// ---------------------------------------------------------------------------

struct KeyDef {
    key: &'static str,
    values: &'static str,
    default_json: Value,
    doc: &'static str,
}

fn key_defs() -> Vec<KeyDef> {
    vec![
        KeyDef { key: "grid", values: "on/off", default_json: json!(false), doc: "pixel grid (View menu)" },
        KeyDef { key: "statusbar", values: "on/off", default_json: json!(true), doc: "status bar (View menu)" },
        KeyDef { key: "jpeg_quality", values: "1..100", default_json: json!(92), doc: "default JPEG save quality" },
        KeyDef { key: "webp_quality", values: "1..100", default_json: json!(90), doc: "default WebP save quality" },
        KeyDef { key: "new_size", values: "WxH, 1..16000 each", default_json: json!([1600, 900]), doc: "size of File > New" },
        KeyDef { key: "tool", values: "select, free, pencil, brush, highlighter, eraser, fill, text, picker, line, arrow, rect, ellipse, blur, pixelate", default_json: json!("brush"), doc: "active tool" },
        KeyDef { key: "color1", values: "#rrggbb or #aarrggbb", default_json: json!("#ff0000"), doc: "colour 1" },
        KeyDef { key: "color2", values: "#rrggbb or #aarrggbb", default_json: json!("#ffffff"), doc: "colour 2" },
        KeyDef { key: "opts.pencil.size", values: "1..500", default_json: json!(1), doc: "pencil tool: size" },
        KeyDef { key: "opts.brush.size", values: "1..500", default_json: json!(10), doc: "brush tool: size" },
        KeyDef { key: "opts.highlighter.size", values: "1..500", default_json: json!(18), doc: "highlighter tool: size" },
        KeyDef { key: "opts.eraser.size", values: "1..500", default_json: json!(16), doc: "eraser tool: size" },
        KeyDef { key: "opts.line.size", values: "1..500", default_json: json!(3), doc: "line tool: size" },
        KeyDef { key: "opts.line.smooth", values: "on/off", default_json: json!(true), doc: "line tool: smooth switch" },
        KeyDef { key: "opts.arrow.size", values: "1..500", default_json: json!(5), doc: "arrow tool: size" },
        KeyDef { key: "opts.arrow.smooth", values: "on/off", default_json: json!(true), doc: "arrow tool: smooth switch" },
        KeyDef { key: "opts.rect.size", values: "1..500", default_json: json!(3), doc: "rect tool: size" },
        KeyDef { key: "opts.rect.mode", values: "outline, both, fill", default_json: json!("outline"), doc: "rect tool: shape fill style" },
        KeyDef { key: "opts.rect.smooth", values: "on/off", default_json: json!(true), doc: "rect tool: smooth switch" },
        KeyDef { key: "opts.ellipse.size", values: "1..500", default_json: json!(3), doc: "ellipse tool: size" },
        KeyDef { key: "opts.ellipse.mode", values: "outline, both, fill", default_json: json!("outline"), doc: "ellipse tool: shape fill style" },
        KeyDef { key: "opts.ellipse.smooth", values: "on/off", default_json: json!(true), doc: "ellipse tool: smooth switch" },
        KeyDef { key: "opts.text.size", values: "4..1000", default_json: json!(32), doc: "text tool: size" },
        KeyDef { key: "opts.text.bold", values: "on/off", default_json: json!(false), doc: "text tool: bold switch" },
        KeyDef { key: "opts.text.italic", values: "on/off", default_json: json!(false), doc: "text tool: italic switch" },
        KeyDef { key: "opts.text.smooth", values: "on/off", default_json: json!(true), doc: "text tool: smooth switch" },
        KeyDef { key: "opts.text.opaque", values: "on/off", default_json: json!(false), doc: "text tool: opaque switch" },
        KeyDef { key: "opts.fill.tol", values: "0..100", default_json: json!(10), doc: "fill tool: tolerance" },
        KeyDef { key: "opts.blur.size", values: "1..200", default_json: json!(10), doc: "blur tool: block size" },
        KeyDef { key: "opts.pixelate.size", values: "2..200", default_json: json!(12), doc: "pixelate tool: block size" },
    ]
}

fn parse_bool(s: &str) -> Result<bool, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err("expected on/off or true/false".into()),
    }
}

fn parse_int(s: &str, lo: i32, hi: i32) -> Result<i32, String> {
    let v: i32 = s.trim().parse().map_err(|_| format!("expected integer {lo}..{hi}"))?;
    if v < lo || v > hi {
        return Err(format!("must be in {lo}..{hi}"));
    }
    Ok(v)
}

fn parse_new_size(s: &str) -> Result<(u32, u32), String> {
    let trimmed = s.trim();
    if trimmed.starts_with('[') {
        let v: Vec<i32> = serde_json::from_str(trimmed)
            .map_err(|_| "expected WxH, for example 1600x900".to_string())?;
        if v.len() != 2 || v[0] < 1 || v[0] > 16000 || v[1] < 1 || v[1] > 16000 {
            return Err("expected WxH, 1..16000 each".into());
        }
        return Ok((v[0] as u32, v[1] as u32));
    }
    let parts: Vec<&str> = trimmed
        .split(|c: char| c == 'x' || c == 'X' || c == ',' || c == '*' || c.is_whitespace())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.len() != 2 {
        return Err("expected WxH, for example 1600x900".into());
    }
    let w = parse_int(parts[0], 1, 16000)? as u32;
    let h = parse_int(parts[1], 1, 16000)? as u32;
    Ok((w, h))
}

fn flatten_json(val: &Value, prefix: &str, out: &mut BTreeMap<String, Value>) {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                let next = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
                flatten_json(v, &next, out);
            }
        }
        _ => {
            out.insert(prefix.to_string(), val.clone());
        }
    }
}

pub fn running_pids() -> Vec<u32> {
    let dir = run_dir();
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut pids = Vec::new();
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(s) = name.to_str() else { continue };
        let Ok(pid) = s.parse::<u32>() else { continue };
        let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        if cmdline.windows(5).any(|w| w == b"paint") {
            pids.push(pid);
        } else {
            let _ = fs::remove_file(ent.path());
        }
    }
    pids.sort();
    pids
}

pub fn register_pid() {
    let dir = run_dir();
    if fs::create_dir_all(&dir).is_ok() {
        let _ = fs::write(dir.join(std::process::id().to_string()), b"");
    }
}

pub fn unregister_pid() {
    let _ = fs::remove_file(run_dir().join(std::process::id().to_string()));
}

/// Handle `--status`, `--keys [--json]`, `--get KEY`, `--set KEY=VALUE`, `--quit`.
/// Returns `Some(exit_code)` if an offline CLI hook was handled.
pub fn try_cli_hooks(args: &[String]) -> Option<i32> {
    let cmd = args.first()?.as_str();
    let rest = &args[1..];
    match cmd {
        "--keys" => {
            let defs = key_defs();
            if rest.is_empty() {
                println!("| key | values | default | what it does |");
                println!("|---|---|---|---|");
                for d in defs {
                    println!("| `{}` | {} | `{}` | {} |", d.key, d.values, d.default_json, d.doc);
                }
                return Some(0);
            }
            if rest.len() == 1 && rest[0] == "--json" {
                let mut m = Map::new();
                for d in defs {
                    m.insert(
                        d.key.to_string(),
                        json!({"values": d.values, "default": d.default_json, "doc": d.doc}),
                    );
                }
                println!("{}", serde_json::to_string_pretty(&Value::Object(m)).unwrap_or_default());
                return Some(0);
            }
            eprintln!("paint: usage: --keys [--json]");
            Some(2)
        }
        "--status" => {
            let path = config_path();
            let cfg = PaintConfig::load(&path);
            let pids = running_pids();
            let th = shell_theme::current_theme();
            let mut settable: Vec<&str> = key_defs().into_iter().map(|d| d.key).collect();
            settable.sort();
            let st = json!({
                "app": "nfua-paint",
                "running": !pids.is_empty(),
                "pids": pids,
                "windows": pids.len(),
                "config": path.display().to_string(),
                "settings": cfg.to_json(),
                "settable": settable,
                "theme": if th.apps_mode == ThemeMode::Light { "light" } else { "dark" },
                "accent": th.accent,
                "has_light": true,
            });
            println!("{}", serde_json::to_string_pretty(&st).unwrap_or_default());
            Some(0)
        }
        "--get" => {
            if rest.len() != 1 {
                eprintln!("paint: usage: --get KEY");
                return Some(2);
            }
            let cfg = PaintConfig::load(&config_path());
            let mut flat = BTreeMap::new();
            flatten_json(&cfg.to_json(), "", &mut flat);
            if let Some(val) = flat.get(&rest[0]) {
                println!("{}", serde_json::to_string(val).unwrap_or_default());
                Some(0)
            } else {
                eprintln!("paint: unknown key {}", rest[0]);
                Some(2)
            }
        }
        "--set" => {
            let mut pairs: Vec<(String, String)> = Vec::new();
            if rest.len() == 2 && !rest[0].contains('=') {
                pairs.push((rest[0].clone(), rest[1].clone()));
            } else {
                for a in rest {
                    let Some((k, v)) = a.split_once('=') else {
                        eprintln!("paint: usage: --set KEY=VALUE  (or --set KEY VALUE)");
                        return Some(2);
                    };
                    pairs.push((k.trim().to_string(), v.to_string()));
                }
            }
            if pairs.is_empty() {
                eprintln!("paint: usage: --set KEY=VALUE  (or --set KEY VALUE)");
                return Some(2);
            }
            let path = config_path();
            let mut cfg = PaintConfig::load(&path);
            let mut applied: Vec<(String, Value)> = Vec::new();
            for (k, v) in &pairs {
                let res: Result<Value, String> = match k.as_str() {
                    "grid" => parse_bool(v).map(|b| { cfg.grid = b; json!(b) }),
                    "statusbar" => parse_bool(v).map(|b| { cfg.statusbar = b; json!(b) }),
                    "jpeg_quality" => parse_int(v, 1, 100).map(|n| { cfg.jpeg_quality = n; json!(n) }),
                    "webp_quality" => parse_int(v, 1, 100).map(|n| { cfg.webp_quality = n; json!(n) }),
                    "new_size" => parse_new_size(v).map(|(w, h)| { cfg.new_size = (w, h); json!([w, h]) }),
                    "tool" => match ToolKind::from_name(v) {
                        Some(t) if t != ToolKind::Crop => { cfg.tool = t; Ok(json!(t.name())) }
                        _ => Err("invalid tool name".into()),
                    },
                    "color1" => match parse_hex_color(v) {
                        Some(c) => { cfg.color1 = c; Ok(json!(rgb_to_hex_argb(c))) }
                        None => Err("expected #rrggbb or #aarrggbb".into()),
                    },
                    "color2" => match parse_hex_color(v) {
                        Some(c) => { cfg.color2 = c; Ok(json!(rgb_to_hex_argb(c))) }
                        None => Err("expected #rrggbb or #aarrggbb".into()),
                    },
                    "opts.pencil.size" => parse_int(v, 1, 500).map(|n| { cfg.opts.pencil_size = n; json!(n) }),
                    "opts.brush.size" => parse_int(v, 1, 500).map(|n| { cfg.opts.brush_size = n; json!(n) }),
                    "opts.highlighter.size" => parse_int(v, 1, 500).map(|n| { cfg.opts.highlighter_size = n; json!(n) }),
                    "opts.eraser.size" => parse_int(v, 1, 500).map(|n| { cfg.opts.eraser_size = n; json!(n) }),
                    "opts.line.size" => parse_int(v, 1, 500).map(|n| { cfg.opts.line_size = n; json!(n) }),
                    "opts.line.smooth" => parse_bool(v).map(|b| { cfg.opts.line_smooth = b; json!(b) }),
                    "opts.arrow.size" => parse_int(v, 1, 500).map(|n| { cfg.opts.arrow_size = n; json!(n) }),
                    "opts.arrow.smooth" => parse_bool(v).map(|b| { cfg.opts.arrow_smooth = b; json!(b) }),
                    "opts.rect.size" => parse_int(v, 1, 500).map(|n| { cfg.opts.rect_size = n; json!(n) }),
                    "opts.rect.mode" => match ShapeMode::from_str_opt(v) {
                        Some(m) => { cfg.opts.rect_mode = m; Ok(json!(m.as_str())) }
                        None => Err("expected outline, both, or fill".into()),
                    },
                    "opts.rect.smooth" => parse_bool(v).map(|b| { cfg.opts.rect_smooth = b; json!(b) }),
                    "opts.ellipse.size" => parse_int(v, 1, 500).map(|n| { cfg.opts.ellipse_size = n; json!(n) }),
                    "opts.ellipse.mode" => match ShapeMode::from_str_opt(v) {
                        Some(m) => { cfg.opts.ellipse_mode = m; Ok(json!(m.as_str())) }
                        None => Err("expected outline, both, or fill".into()),
                    },
                    "opts.ellipse.smooth" => parse_bool(v).map(|b| { cfg.opts.ellipse_smooth = b; json!(b) }),
                    "opts.text.size" => parse_int(v, 4, 1000).map(|n| { cfg.opts.text_size = n; json!(n) }),
                    "opts.text.bold" => parse_bool(v).map(|b| { cfg.opts.text_bold = b; json!(b) }),
                    "opts.text.italic" => parse_bool(v).map(|b| { cfg.opts.text_italic = b; json!(b) }),
                    "opts.text.smooth" => parse_bool(v).map(|b| { cfg.opts.text_smooth = b; json!(b) }),
                    "opts.text.opaque" => parse_bool(v).map(|b| { cfg.opts.text_opaque = b; json!(b) }),
                    "opts.fill.tol" => parse_int(v, 0, 100).map(|n| { cfg.opts.fill_tol = n; json!(n) }),
                    "opts.blur.size" => parse_int(v, 1, 200).map(|n| { cfg.opts.blur_size = n; json!(n) }),
                    "opts.pixelate.size" => parse_int(v, 2, 200).map(|n| { cfg.opts.pixelate_size = n; json!(n) }),
                    _ => Err(format!("unknown key {k}")),
                };
                match res {
                    Ok(jv) => applied.push((k.clone(), jv)),
                    Err(e) => {
                        eprintln!("paint: {k}: {e}");
                        return Some(2);
                    }
                }
            }
            if let Err(e) = cfg.save(&path) {
                eprintln!("paint: save error: {e}");
                return Some(1);
            }
            for (k, v) in applied {
                println!("{k}={v}");
            }
            Some(0)
        }
        "--quit" => {
            for pid in running_pids() {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
            Some(0)
        }
        _ => None,
    }
}
