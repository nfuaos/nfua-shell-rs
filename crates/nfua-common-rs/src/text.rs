//! Dual-Mode FreeType + Fontconfig text engine (`dlopen` `libfreetype.so.6` + `libfontconfig.so.1`).
//!
//! Designed for always-resident NFUA OS X11 shell daemons:
//! - Resolves ONLY the 3–5 needed font paths via `libfontconfig` (zero `fontdb` scan bloat!).
//! - Honors `~/.config/nfua/shell/font-roles.json` and `~/.config/nfua/shell/fonts.json`.
//! - Dual-mode rasterization:
//!   - `TextMode::HardPixel` (`smoothing == "off"`): `FT_LOAD_TARGET_MONO | FT_LOAD_MONOCHROME` +
//!     `FT_RENDER_MODE_MONO` (strictly binary `0` or `255` alpha — zero grey halo pixels!).
//!   - `TextMode::Smooth` (`smoothing == "on"`): `FT_LOAD_TARGET_LIGHT` + `FT_RENDER_MODE_NORMAL`
//!     (crisp 8-bit greyscale AA + slight hinting, 1:1 with GTK/Qt).
//! - Always shapes and lays out in physical device pixels (`phys_px = (logical_px * scale).round()`),
//!   returning integer physical advances and hinted line widths so 200% HiDPI kerning stays exact.
//! - Fixed-cap LRU glyph cache (512 entries) flushed cleanly on DPI or font-mode changes.

use crate::config;
use crate::paths;
use crate::theme::{self, FontSmoothing};
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::path::PathBuf;

// Verified FreeType x86_64 Linux ABI offsets & constants
const FT_FACE_GLYPH_OFFSET: usize = 152;
const FT_FACE_SIZE_OFFSET: usize = 160;
const FT_SIZE_METRICS_OFFSET: usize = 24;
const FT_METRICS_ASCENDER_OFFSET: usize = 24;
const FT_METRICS_DESCENDER_OFFSET: usize = 32;
const FT_METRICS_HEIGHT_OFFSET: usize = 40;
const FT_SLOT_ADVANCE_OFFSET: usize = 128;
const FT_SLOT_BITMAP_OFFSET: usize = 152;
const FT_SLOT_BITMAP_LEFT_OFFSET: usize = 192;
const FT_SLOT_BITMAP_TOP_OFFSET: usize = 196;

const FT_LOAD_DEFAULT: i32 = 0;
const FT_LOAD_MONOCHROME: i32 = 1 << 12; // 4096
const FT_LOAD_TARGET_LIGHT: i32 = 1 << 16; // 65536
const FT_LOAD_TARGET_MONO: i32 = 2 << 16; // 131072
const FT_RENDER_MODE_NORMAL: u32 = 0;
const FT_RENDER_MODE_MONO: u32 = 2;
const FT_PIXEL_MODE_MONO: u8 = 1;
const FT_PIXEL_MODE_GRAY: u8 = 2;

const FC_MATCH_PATTERN: libc::c_int = 0;
const GLYPH_CACHE_CAP: usize = 512;

#[repr(C)]
#[derive(Copy, Clone)]
struct FtBitmapRaw {
    rows: u32,
    width: u32,
    pitch: i32,
    buffer: *const u8,
    num_grays: u16,
    pixel_mode: u8,
    palette_mode: u8,
    palette: *mut libc::c_void,
}

/// Text rasterization mode matching `~/.config/nfua/shell/fonts.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextMode {
    /// 1-bit hard pixels (`smoothing == "off"`, zero grey halo pixels).
    HardPixel,
    /// Greyscale slight-hinted AA (`smoothing == "on"`).
    Smooth,
}

impl From<FontSmoothing> for TextMode {
    fn from(s: FontSmoothing) -> Self {
        match s {
            FontSmoothing::Off => Self::HardPixel,
            FontSmoothing::On => Self::Smooth,
        }
    }
}

/// Font role / weight slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FontRole {
    UiRegular,
    UiBold,
    Mono,
}

#[derive(Debug, Clone)]
pub struct RasterGlyph {
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
    pub advance_phys: i32,
    /// Alpha mask (`width * height` bytes). In `HardPixel` mode every byte is strictly `0` or `255`.
    pub alpha: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct LayoutGlyph {
    pub ch: char,
    pub face_idx: usize,
    pub glyph_id: u32,
    pub x_phys: i32,
    pub x_logical: f32,
    pub advance_phys: i32,
    pub left_phys: i32,
    pub top_phys: i32,
    pub width_phys: u32,
    pub height_phys: u32,
}

#[derive(Debug, Clone)]
pub struct TextLayout {
    pub glyphs: Vec<LayoutGlyph>,
    pub phys_px: u32,
    pub scale: f32,
    pub ascent_phys: i32,
    pub descent_phys: i32,
    pub line_height_phys: i32,
    /// Hinted physical line width (`max(x_phys + max(advance_phys, left_phys + width_phys))`).
    pub width_phys: i32,
    pub width_logical: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    face_idx: usize,
    glyph_id: u32,
    phys_px: u32,
    mode: TextMode,
}

// ---------------------------------------------------------------------------
// Thin Fontconfig `dlopen` resolver (resolves only 3–5 needed font file paths)
// ---------------------------------------------------------------------------

struct FcLib {
    handle: *mut libc::c_void,
    init_load: unsafe extern "C" fn() -> *mut libc::c_void,
    name_parse: unsafe extern "C" fn(*const u8) -> *mut libc::c_void,
    config_sub: unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, libc::c_int) -> libc::c_int,
    default_sub: unsafe extern "C" fn(*mut libc::c_void),
    font_match: unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, *mut libc::c_int) -> *mut libc::c_void,
    pattern_get_str: unsafe extern "C" fn(
        *const libc::c_void,
        *const libc::c_char,
        libc::c_int,
        *mut *const libc::c_char,
    ) -> libc::c_int,
    pattern_destroy: unsafe extern "C" fn(*mut libc::c_void),
    config_destroy: unsafe extern "C" fn(*mut libc::c_void),
}

impl FcLib {
    fn open() -> Option<Self> {
        unsafe {
            let h = libc::dlopen(c"libfontconfig.so.1".as_ptr(), libc::RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal) => {{
                    let p = libc::dlsym(h, $name.as_ptr());
                    if p.is_null() {
                        libc::dlclose(h);
                        return None;
                    }
                    std::mem::transmute(p)
                }};
            }
            Some(Self {
                handle: h,
                init_load: sym!(c"FcInitLoadConfigAndFonts"),
                name_parse: sym!(c"FcNameParse"),
                config_sub: sym!(c"FcConfigSubstitute"),
                default_sub: sym!(c"FcDefaultSubstitute"),
                font_match: sym!(c"FcFontMatch"),
                pattern_get_str: sym!(c"FcPatternGetString"),
                pattern_destroy: sym!(c"FcPatternDestroy"),
                config_destroy: sym!(c"FcConfigDestroy"),
            })
        }
    }

    fn open_config(&self) -> Option<*mut libc::c_void> {
        let cfg = unsafe { (self.init_load)() };
        if cfg.is_null() { None } else { Some(cfg) }
    }

    fn close_config(&self, cfg: *mut libc::c_void) {
        unsafe {
            (self.config_destroy)(cfg);
        }
    }

    fn match_file_and_family_with(
        &self,
        cfg: *mut libc::c_void,
        pattern_str: &str,
    ) -> Option<(PathBuf, String)> {
        let c_pat = CString::new(pattern_str).ok()?;
        unsafe {
            let pat = (self.name_parse)(c_pat.as_ptr().cast());
            if pat.is_null() {
                return None;
            }
            (self.config_sub)(cfg, pat, FC_MATCH_PATTERN);
            (self.default_sub)(pat);
            let mut result: libc::c_int = 0;
            let matched = (self.font_match)(cfg, pat, &mut result);
            let out = if !matched.is_null() {
                let mut file_ptr: *const libc::c_char = std::ptr::null();
                let mut fam_ptr: *const libc::c_char = std::ptr::null();
                let file_ok = (self.pattern_get_str)(matched, c"file".as_ptr(), 0, &mut file_ptr)
                    == 0
                    && !file_ptr.is_null();
                let fam = if (self.pattern_get_str)(matched, c"family".as_ptr(), 0, &mut fam_ptr)
                    == 0
                    && !fam_ptr.is_null()
                {
                    CStr::from_ptr(fam_ptr).to_string_lossy().into_owned()
                } else {
                    String::new()
                };
                if file_ok {
                    let s = CStr::from_ptr(file_ptr).to_string_lossy().into_owned();
                    if !s.is_empty() {
                        Some((PathBuf::from(s), fam))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            if !matched.is_null() {
                (self.pattern_destroy)(matched);
            }
            (self.pattern_destroy)(pat);
            out
        }
    }

    fn match_file_with(&self, cfg: *mut libc::c_void, pattern_str: &str) -> Option<PathBuf> {
        self.match_file_and_family_with(cfg, pattern_str).map(|(p, _)| p)
    }

    /// Match a font family ONLY if fontconfig actually resolved that family (not a generic fallback).
    fn match_exact_family(
        &self,
        cfg: *mut libc::c_void,
        family: &str,
        weight: &str,
    ) -> Option<PathBuf> {
        let (path, matched_fam) =
            self.match_file_and_family_with(cfg, &format!("{family}:weight={weight}"))?;
        if matched_fam.eq_ignore_ascii_case(family) {
            Some(path)
        } else {
            None
        }
    }
}

impl Drop for FcLib {
    fn drop(&mut self) {
        unsafe {
            libc::dlclose(self.handle);
        }
    }
}

/// Read desktop UI/mono family from Xfce `xsettings.xml` (`/Gtk/FontName` or `/Gtk/MonospaceFontName`),
/// matching `nfua_common/fonts.py`'s `DESKTOP_KEYS` lookup!
fn read_xsettings_font_family(prop_name: &str) -> Option<String> {
    let p = paths::xdg_base(paths::XdgKind::Config)
        .join("xfce4/xfconf/xfce-perchannel-xml/xsettings.xml");
    let raw = std::fs::read_to_string(p).ok()?;
    let needle = format!("name=\"{prop_name}\"");
    let idx = raw.find(&needle)?;
    let tail = &raw[idx..];
    let v_idx = tail.find("value=\"")?;
    let rest = &tail[v_idx + 7..];
    let end = rest.find('"')?;
    let full = rest[..end].trim();
    if full.is_empty() {
        return None;
    }
    // Strip trailing point size & style words (e.g. "Arial 10" -> "Arial", "Liberation Sans Regular 10" -> "Liberation Sans")
    let mut parts: Vec<&str> = full.split_whitespace().collect();
    while let Some(&last) = parts.last() {
        let is_size = last.chars().all(|c| c.is_ascii_digit() || c == '.');
        let is_style = matches!(
            last.to_ascii_lowercase().as_str(),
            "regular" | "bold" | "italic" | "oblique" | "medium" | "light" | "semibold"
        );
        if is_size || is_style {
            parts.pop();
        } else {
            break;
        }
    }
    let fam = parts.join(" ");
    if fam.is_empty() { None } else { Some(fam) }
}

/// Resolve a font family pattern via `libfontconfig`, honoring `~/.config/nfua/shell/font-roles.json`.
pub fn resolve_role_family(role: &str) -> Option<String> {
    let roles_path = paths::shell_file("font-roles.json");
    let map = config::read(&roles_path);
    map.get(role)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// Resolve the small ordered set of font paths for `(ui_regular, ui_bold, mono, fallbacks)`.
/// Matches `nfua_common/fonts.py` exact preference chain:
/// - `ui`: override -> `font-roles.json` -> xsettings `/Gtk/FontName` -> exact `"Arial"` if installed -> `"Liberation Sans"` -> `"Arimo"` -> `"Selawik"` -> `"sans-serif"`.
/// - `mono`: `font-roles.json` -> xsettings `/Gtk/MonospaceFontName` -> exact `"Noto Mono"` -> `"Liberation Mono"` -> `"monospace"`.
pub fn resolve_font_paths(
    override_ui: Option<&str>,
) -> (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>, Vec<PathBuf>) {
    let Some(fc) = FcLib::open() else {
        return (None, None, None, Vec::new());
    };
    let Some(cfg) = fc.open_config() else {
        return (None, None, None, Vec::new());
    };

    let explicit_ui = override_ui
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| resolve_role_family("ui"))
        .or_else(|| read_xsettings_font_family("FontName"));

    let mut ui_candidates: Vec<String> = Vec::new();
    if let Some(f) = explicit_ui {
        ui_candidates.push(f);
    }
    for fam in ["Arial", "Liberation Sans", "Arimo", "Selawik"] {
        if !ui_candidates.iter().any(|c| c.eq_ignore_ascii_case(fam)) {
            ui_candidates.push(fam.to_string());
        }
    }

    let mut chosen_ui_fam: Option<String> = None;
    let mut ui_reg: Option<PathBuf> = None;
    for fam in &ui_candidates {
        if let Some(p) = fc.match_exact_family(cfg, fam, "regular") {
            chosen_ui_fam = Some(fam.clone());
            ui_reg = Some(p);
            break;
        }
    }
    if ui_reg.is_none() {
        ui_reg = fc.match_file_with(cfg, "sans-serif:weight=regular");
    }
    let ui_bold = if let Some(ref fam) = chosen_ui_fam {
        fc.match_exact_family(cfg, fam, "bold")
            .or_else(|| fc.match_file_with(cfg, &format!("{fam}:weight=bold")))
    } else {
        fc.match_file_with(cfg, "sans-serif:weight=bold")
    };

    let explicit_mono = resolve_role_family("mono")
        .or_else(|| read_xsettings_font_family("MonospaceFontName"));
    let mut mono_candidates: Vec<String> = Vec::new();
    if let Some(f) = explicit_mono {
        mono_candidates.push(f);
    }
    for fam in ["Noto Mono", "Liberation Mono"] {
        if !mono_candidates.iter().any(|c| c.eq_ignore_ascii_case(fam)) {
            mono_candidates.push(fam.to_string());
        }
    }
    let mut mono: Option<PathBuf> = None;
    for fam in &mono_candidates {
        if let Some(p) = fc.match_exact_family(cfg, fam, "regular") {
            mono = Some(p);
            break;
        }
    }
    if mono.is_none() {
        mono = fc.match_file_with(cfg, "monospace:weight=regular");
    }

    // Compact fallback chain for full Ukrainian Cyrillic (`є і ї ґ`) and UI symbols
    let mut fallbacks = Vec::new();
    for query in [
        "Liberation Sans:weight=regular",
        "DejaVu Sans:weight=regular",
        "Noto Sans:weight=regular",
        "Noto Sans Symbols 2:weight=regular",
    ] {
        if let Some(p) = fc.match_file_with(cfg, query) {
            if Some(&p) != ui_reg.as_ref() && !fallbacks.contains(&p) {
                fallbacks.push(p);
            }
        }
    }
    fc.close_config(cfg);
    (ui_reg, ui_bold, mono, fallbacks)
}

/// Ordered CJK fallback families (first installed one wins).
pub const CJK_FALLBACK_FAMILIES: [&str; 8] = [
    "Noto Sans CJK SC",
    "Noto Sans CJK JP",
    "Noto Sans CJK KR",
    "Noto Serif CJK SC",
    "Source Han Sans SC",
    "WenQuanYi Zen Hei",
    "WenQuanYi Micro Hei",
    "Droid Sans Fallback",
];

/// Known CJK fallback font file names (used only when fontconfig is unavailable).
pub const CJK_FALLBACK_FILES: [&str; 7] = [
    "NotoSansCJK-Regular.ttc",
    "NotoSansCJKsc-Regular.otf",
    "NotoSerifCJK-Regular.ttc",
    "wqy-zenhei.ttc",
    "wqy-microhei.ttc",
    "DroidSansFallbackFull.ttf",
    "DroidSansFallback.ttf",
];

/// `true` for code points that need a CJK-capable font (Han, Kana, Hangul, CJK
/// punctuation / full-width forms). Used to keep the CJK face lazy: it is only
/// resolved + loaded the first time such a glyph misses every regular face.
pub fn is_cjk_char(ch: char) -> bool {
    matches!(ch as u32,
        0x1100..=0x11FF       // Hangul Jamo
        | 0x2E80..=0x2FDF     // CJK radicals, Kangxi
        | 0x2FF0..=0x303F     // ideographic description, CJK symbols & punctuation
        | 0x3040..=0x30FF     // Hiragana, Katakana
        | 0x3100..=0x31FF     // Bopomofo, Hangul compat, Kanbun, Katakana ext
        | 0x3200..=0x4DBF     // enclosed CJK, compat, Ext A
        | 0x4E00..=0x9FFF     // CJK Unified Ideographs
        | 0xA960..=0xA97F     // Hangul Jamo Ext A
        | 0xAC00..=0xD7FF     // Hangul syllables + Jamo Ext B
        | 0xF900..=0xFAFF     // CJK compat ideographs
        | 0xFE30..=0xFE4F     // CJK compat forms
        | 0xFF00..=0xFFEF     // half/full-width forms
        | 0x20000..=0x3134F   // Ext B..G
    )
}

/// Standard font directories (system + per-user, from env; no hardcoded user paths).
fn font_search_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/fonts"),
        PathBuf::from("/usr/local/share/fonts"),
    ];
    if let Some(d) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(d).join("fonts"));
    } else if let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(h).join(".local/share/fonts"));
    }
    dirs
}

/// Depth-limited search for the first file whose name is in `names` (priority = `names` order).
fn find_font_file_in(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    fn walk(dir: &std::path::Path, depth: u32, names: &[&str], best: &mut Option<(usize, PathBuf)>) {
        if depth > 4 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for ent in rd.flatten() {
            let path = ent.path();
            let Ok(ft) = ent.file_type() else { continue };
            if ft.is_dir() {
                walk(&path, depth + 1, names, best);
            } else if let Some(fname) = path.file_name().and_then(|n| n.to_str()) {
                if let Some(rank) = names.iter().position(|n| n.eq_ignore_ascii_case(fname)) {
                    if best.as_ref().is_none_or(|(r, _)| rank < *r) {
                        *best = Some((rank, path));
                    }
                }
            }
        }
    }
    let mut best = None;
    for d in dirs {
        walk(d, 0, names, &mut best);
        if matches!(best, Some((0, _))) {
            break;
        }
    }
    best.map(|(_, p)| p)
}

/// Resolve an installed CJK-capable fallback font file (fontconfig exact family first,
/// then a scan of the standard font directories). `None` when no CJK font is installed.
pub fn resolve_cjk_font_path() -> Option<PathBuf> {
    if let Some(fc) = FcLib::open() {
        if let Some(cfg) = fc.open_config() {
            let mut found = None;
            for fam in CJK_FALLBACK_FAMILIES {
                if let Some(p) = fc.match_exact_family(cfg, fam, "regular") {
                    found = Some(p);
                    break;
                }
            }
            fc.close_config(cfg);
            if found.is_some() {
                return found;
            }
        }
    }
    find_font_file_in(&font_search_dirs(), &CJK_FALLBACK_FILES)
}

// ---------------------------------------------------------------------------
// Thin FreeType `dlopen` engine + 512-entry LRU glyph cache
// ---------------------------------------------------------------------------

struct FtLib {
    handle: *mut libc::c_void,
    library: *mut libc::c_void,
    new_face: unsafe extern "C" fn(
        *mut libc::c_void,
        *const libc::c_char,
        libc::c_long,
        *mut *mut libc::c_void,
    ) -> libc::c_int,
    done_face: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    done_ft: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    set_pixel_sizes: unsafe extern "C" fn(*mut libc::c_void, u32, u32) -> libc::c_int,
    get_char_index: unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> u32,
    load_glyph: unsafe extern "C" fn(*mut libc::c_void, u32, i32) -> libc::c_int,
    render_glyph: unsafe extern "C" fn(*mut libc::c_void, u32) -> libc::c_int,
}

impl FtLib {
    fn open() -> Option<Self> {
        unsafe {
            let h = libc::dlopen(c"libfreetype.so.6".as_ptr(), libc::RTLD_LAZY);
            if h.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal) => {{
                    let p = libc::dlsym(h, $name.as_ptr());
                    if p.is_null() {
                        libc::dlclose(h);
                        return None;
                    }
                    std::mem::transmute(p)
                }};
            }
            let init_ft: unsafe extern "C" fn(*mut *mut libc::c_void) -> libc::c_int =
                sym!(c"FT_Init_FreeType");
            let mut library: *mut libc::c_void = std::ptr::null_mut();
            if init_ft(&mut library) != 0 || library.is_null() {
                libc::dlclose(h);
                return None;
            }
            Some(Self {
                handle: h,
                library,
                new_face: sym!(c"FT_New_Face"),
                done_face: sym!(c"FT_Done_Face"),
                done_ft: sym!(c"FT_Done_FreeType"),
                set_pixel_sizes: sym!(c"FT_Set_Pixel_Sizes"),
                get_char_index: sym!(c"FT_Get_Char_Index"),
                load_glyph: sym!(c"FT_Load_Glyph"),
                render_glyph: sym!(c"FT_Render_Glyph"),
            })
        }
    }
}

impl Drop for FtLib {
    fn drop(&mut self) {
        unsafe {
            (self.done_ft)(self.library);
            libc::dlclose(self.handle);
        }
    }
}

struct LoadedFace {
    ptr: *mut libc::c_void,
    path: PathBuf,
    last_phys_px: u32,
}

/// Shared dual-mode FreeType + Fontconfig text engine.
pub struct TextEngine {
    ft: FtLib,
    faces: Vec<LoadedFace>,
    ui_regular_idx: usize,
    ui_bold_idx: usize,
    mono_idx: usize,
    fallback_indices: Vec<usize>,
    /// Lazy CJK face: `None` = not tried yet, `Some(None)` = none installed.
    cjk_face: Option<Option<usize>>,
    mode: TextMode,
    cache: HashMap<CacheKey, RasterGlyph>,
    lru: VecDeque<CacheKey>,
}

impl TextEngine {
    /// Initialize the engine with font paths resolved via `libfontconfig` and smoothing
    /// read from `~/.config/nfua/shell/fonts.json`.
    pub fn new(override_ui_family: Option<&str>) -> Option<Self> {
        let ft = FtLib::open()?;
        let (ui_reg, ui_bold, mono, fallbacks) = resolve_font_paths(override_ui_family);
        let mut faces: Vec<LoadedFace> = Vec::new();

        let mut add_face = |opt_path: Option<PathBuf>| -> Option<usize> {
            let path = opt_path?;
            if let Some(pos) = faces.iter().position(|f| f.path == path) {
                return Some(pos);
            }
            let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
            let mut ptr: *mut libc::c_void = std::ptr::null_mut();
            let rc = unsafe { (ft.new_face)(ft.library, c_path.as_ptr(), 0, &mut ptr) };
            if rc != 0 || ptr.is_null() {
                return None;
            }
            let idx = faces.len();
            faces.push(LoadedFace {
                ptr,
                path,
                last_phys_px: 0,
            });
            Some(idx)
        };

        let ui_regular_idx = add_face(ui_reg)?;
        let ui_bold_idx = add_face(ui_bold).unwrap_or(ui_regular_idx);
        let mono_idx = add_face(mono).unwrap_or(ui_regular_idx);
        let mut fallback_indices = Vec::new();
        for fb in fallbacks {
            if let Some(idx) = add_face(Some(fb)) {
                if !fallback_indices.contains(&idx) {
                    fallback_indices.push(idx);
                }
            }
        }

        let mode = TextMode::from(theme::font_smoothing());
        Some(Self {
            ft,
            faces,
            ui_regular_idx,
            ui_bold_idx,
            mono_idx,
            fallback_indices,
            cjk_face: None,
            mode,
            cache: HashMap::with_capacity(GLYPH_CACHE_CAP),
            lru: VecDeque::with_capacity(GLYPH_CACHE_CAP),
        })
    }

    pub fn mode(&self) -> TextMode {
        self.mode
    }

    /// Update rendering mode (flushing cache if changed).
    pub fn set_mode(&mut self, mode: TextMode) {
        if self.mode != mode {
            self.mode = mode;
            self.flush_cache();
        }
    }

    /// Re-read `~/.config/nfua/shell/fonts.json` and flush cache on mode change.
    pub fn reload_smoothing(&mut self) {
        self.set_mode(TextMode::from(theme::font_smoothing()));
    }

    /// Drop all cached glyph bitmaps (call on DPI/scale or `fonts.json` change).
    pub fn flush_cache(&mut self) {
        self.cache.clear();
        self.lru.clear();
    }

    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }

    /// Primary font file path (useful for `--status` / diagnostics).
    pub fn primary_font_path(&self) -> &PathBuf {
        &self.faces[self.ui_regular_idx].path
    }

    fn role_face_idx(&self, role: FontRole) -> usize {
        match role {
            FontRole::UiRegular => self.ui_regular_idx,
            FontRole::UiBold => self.ui_bold_idx,
            FontRole::Mono => self.mono_idx,
        }
    }

    fn ensure_face_size(&mut self, face_idx: usize, phys_px: u32) {
        let px = phys_px.max(1);
        if self.faces[face_idx].last_phys_px != px {
            unsafe {
                let _ = (self.ft.set_pixel_sizes)(self.faces[face_idx].ptr, 0, px);
            }
            self.faces[face_idx].last_phys_px = px;
        }
    }

    fn face_metrics(&mut self, face_idx: usize, phys_px: u32) -> (i32, i32, i32) {
        self.ensure_face_size(face_idx, phys_px);
        unsafe {
            let face_bytes = self.faces[face_idx].ptr.cast::<u8>();
            let size_ptr = *(face_bytes.add(FT_FACE_SIZE_OFFSET).cast::<*const u8>());
            if size_ptr.is_null() {
                let asc = ((phys_px as f32) * 0.8).round() as i32;
                let desc = ((phys_px as f32) * 0.2).round() as i32;
                return (asc, desc, phys_px as i32);
            }
            let metrics_ptr = size_ptr.add(FT_SIZE_METRICS_OFFSET);
            let asc_26_6 = *(metrics_ptr.add(FT_METRICS_ASCENDER_OFFSET).cast::<libc::c_long>());
            let desc_26_6 = *(metrics_ptr.add(FT_METRICS_DESCENDER_OFFSET).cast::<libc::c_long>());
            let h_26_6 = *(metrics_ptr.add(FT_METRICS_HEIGHT_OFFSET).cast::<libc::c_long>());
            let asc = ((asc_26_6 + 32) >> 6) as i32;
            let desc = ((-desc_26_6 + 32) >> 6) as i32;
            let lh = ((h_26_6 + 32) >> 6).max(phys_px as libc::c_long) as i32;
            (asc, desc, lh)
        }
    }

    /// Load a font face from `path` (deduplicated by path).
    fn load_face(&mut self, path: PathBuf) -> Option<usize> {
        if let Some(pos) = self.faces.iter().position(|f| f.path == path) {
            return Some(pos);
        }
        let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
        let mut ptr: *mut libc::c_void = std::ptr::null_mut();
        let rc = unsafe { (self.ft.new_face)(self.ft.library, c_path.as_ptr(), 0, &mut ptr) };
        if rc != 0 || ptr.is_null() {
            return None;
        }
        self.faces.push(LoadedFace {
            ptr,
            path,
            last_phys_px: 0,
        });
        Some(self.faces.len() - 1)
    }

    /// Lazily resolve + load the CJK fallback face (zero cost until a CJK glyph misses).
    fn cjk_face_idx(&mut self) -> Option<usize> {
        if let Some(state) = self.cjk_face {
            return state;
        }
        let idx = resolve_cjk_font_path().and_then(|p| self.load_face(p));
        self.cjk_face = Some(idx);
        idx
    }

    /// `true` once the lazy CJK face has been looked up (for diagnostics / tests).
    pub fn cjk_fallback_loaded(&self) -> bool {
        matches!(self.cjk_face, Some(Some(_)))
    }

    fn resolve_glyph(&mut self, role: FontRole, ch: char) -> (usize, u32) {
        let (face, gid) = self.resolve_glyph_regular(role, ch);
        if gid != 0 || !is_cjk_char(ch) {
            return (face, gid);
        }
        if let Some(cjk) = self.cjk_face_idx() {
            let cgid = unsafe { (self.ft.get_char_index)(self.faces[cjk].ptr, ch as libc::c_ulong) };
            if cgid != 0 {
                return (cjk, cgid);
            }
        }
        (face, gid)
    }

    fn resolve_glyph_regular(&self, role: FontRole, ch: char) -> (usize, u32) {
        let primary = self.role_face_idx(role);
        let cp = ch as libc::c_ulong;
        let gid = unsafe { (self.ft.get_char_index)(self.faces[primary].ptr, cp) };
        if gid != 0 {
            return (primary, gid);
        }
        if primary != self.ui_regular_idx {
            let gid_r = unsafe { (self.ft.get_char_index)(self.faces[self.ui_regular_idx].ptr, cp) };
            if gid_r != 0 {
                return (self.ui_regular_idx, gid_r);
            }
        }
        for &fb in &self.fallback_indices {
            let fgid = unsafe { (self.ft.get_char_index)(self.faces[fb].ptr, cp) };
            if fgid != 0 {
                return (fb, fgid);
            }
        }
        (primary, 0)
    }

    fn rasterize_cached(&mut self, face_idx: usize, glyph_id: u32, phys_px: u32) -> RasterGlyph {
        let key = CacheKey {
            face_idx,
            glyph_id,
            phys_px,
            mode: self.mode,
        };
        if let Some(hit) = self.cache.get(&key) {
            return hit.clone();
        }

        self.ensure_face_size(face_idx, phys_px);
        let (load_flags, render_mode) = match self.mode {
            TextMode::HardPixel => (
                FT_LOAD_DEFAULT | FT_LOAD_TARGET_MONO | FT_LOAD_MONOCHROME,
                FT_RENDER_MODE_MONO,
            ),
            TextMode::Smooth => (FT_LOAD_DEFAULT | FT_LOAD_TARGET_LIGHT, FT_RENDER_MODE_NORMAL),
        };

        let glyph = unsafe {
            let face_ptr = self.faces[face_idx].ptr;
            if (self.ft.load_glyph)(face_ptr, glyph_id, load_flags) != 0 {
                RasterGlyph {
                    width: 0,
                    height: 0,
                    left: 0,
                    top: 0,
                    advance_phys: (phys_px / 2) as i32,
                    alpha: Vec::new(),
                }
            } else {
                let slot_ptr = *(face_ptr.cast::<u8>().add(FT_FACE_GLYPH_OFFSET).cast::<*mut u8>());
                let _ = (self.ft.render_glyph)(slot_ptr.cast(), render_mode);
                let adv_x = *(slot_ptr.add(FT_SLOT_ADVANCE_OFFSET).cast::<libc::c_long>());
                let advance_phys = ((adv_x + 32) >> 6) as i32;
                let left = *(slot_ptr.add(FT_SLOT_BITMAP_LEFT_OFFSET).cast::<libc::c_int>());
                let top = *(slot_ptr.add(FT_SLOT_BITMAP_TOP_OFFSET).cast::<libc::c_int>());
                let bm = *(slot_ptr.add(FT_SLOT_BITMAP_OFFSET).cast::<FtBitmapRaw>());
                let w = bm.width;
                let h = bm.rows;
                let mut alpha = vec![0u8; (w as usize) * (h as usize)];
                if w > 0 && h > 0 && !bm.buffer.is_null() {
                    let pitch = bm.pitch;
                    for row in 0..h as usize {
                        let row_ptr = if pitch >= 0 {
                            bm.buffer.add(row * (pitch as usize))
                        } else {
                            bm.buffer.add(((h as usize - 1) - row) * ((-pitch) as usize))
                        };
                        match bm.pixel_mode {
                            FT_PIXEL_MODE_MONO => {
                                // Strictly 1-bit MSB-first unpacking -> ONLY 0 or 255!
                                for col in 0..w as usize {
                                    let byte = *row_ptr.add(col >> 3);
                                    let bit = (byte >> (7 - (col & 7))) & 1;
                                    alpha[row * (w as usize) + col] = if bit != 0 { 255 } else { 0 };
                                }
                            }
                            FT_PIXEL_MODE_GRAY => {
                                let src = std::slice::from_raw_parts(row_ptr, w as usize);
                                let dst = &mut alpha[row * (w as usize)..(row + 1) * (w as usize)];
                                if self.mode == TextMode::HardPixel {
                                    for (d, &s) in dst.iter_mut().zip(src.iter()) {
                                        *d = if s >= 128 { 255 } else { 0 };
                                    }
                                } else {
                                    dst.copy_from_slice(src);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                RasterGlyph {
                    width: w,
                    height: h,
                    left,
                    top,
                    advance_phys,
                    alpha,
                }
            }
        };

        if self.cache.len() >= GLYPH_CACHE_CAP {
            if let Some(evict) = self.lru.pop_front() {
                self.cache.remove(&evict);
            }
        }
        self.lru.push_back(key);
        self.cache.insert(key, glyph.clone());
        glyph
    }

    /// Return `(ascent_phys, descent_phys, line_height_phys)` for `logical_px` at `scale`.
    pub fn line_metrics(&mut self, logical_px: f32, scale: f32, role: FontRole) -> (i32, i32, i32) {
        let phys_px = (logical_px * scale.max(0.5)).round().max(1.0) as u32;
        let primary = self.role_face_idx(role);
        self.face_metrics(primary, phys_px)
    }

    /// Return hinted physical pixel width of `text`.
    pub fn measure_width(&mut self, text: &str, logical_px: f32, scale: f32, role: FontRole) -> i32 {
        self.layout_line(text, logical_px, scale, role).width_phys
    }

    /// Layout a single line of text in physical device pixels (`phys_px = (logical_px * scale).round()`).
    pub fn layout_line(
        &mut self,
        text: &str,
        logical_px: f32,
        scale: f32,
        role: FontRole,
    ) -> TextLayout {
        let scale = scale.max(0.5);
        let phys_px = (logical_px * scale).round().max(1.0) as u32;
        let primary = self.role_face_idx(role);
        let (ascent_phys, descent_phys, line_height_phys) = self.face_metrics(primary, phys_px);

        let mut glyphs = Vec::with_capacity(text.chars().count());
        let mut pen_x: i32 = 0;
        let mut max_right: i32 = 0;

        for ch in text.chars() {
            let (face_idx, glyph_id) = self.resolve_glyph(role, ch);
            let rg = self.rasterize_cached(face_idx, glyph_id, phys_px);
            let x_phys = pen_x;
            let ink_right = x_phys + rg.left + rg.width as i32;
            let adv_right = x_phys + rg.advance_phys;
            max_right = max_right.max(ink_right).max(adv_right);

            glyphs.push(LayoutGlyph {
                ch,
                face_idx,
                glyph_id,
                x_phys,
                x_logical: x_phys as f32 / scale,
                advance_phys: rg.advance_phys,
                left_phys: rg.left,
                top_phys: rg.top,
                width_phys: rg.width,
                height_phys: rg.height,
            });
            pen_x += rg.advance_phys;
        }

        let width_phys = max_right.max(pen_x).max(0);
        TextLayout {
            glyphs,
            phys_px,
            scale,
            ascent_phys,
            descent_phys,
            line_height_phys,
            width_phys,
            width_logical: width_phys as f32 / scale,
        }
    }

    /// Elide `text` with a right-hand ellipsis (`…`) so its hinted physical width fits `max_phys_w`.
    pub fn elide_right(
        &mut self,
        text: &str,
        max_phys_w: i32,
        logical_px: f32,
        scale: f32,
        role: FontRole,
    ) -> String {
        if max_phys_w <= 0 || text.is_empty() {
            return String::new();
        }
        let full = self.layout_line(text, logical_px, scale, role);
        if full.width_phys <= max_phys_w {
            return text.to_string();
        }
        let ell = "…";
        let ell_w = self.layout_line(ell, logical_px, scale, role).width_phys;
        if ell_w >= max_phys_w {
            return ell.to_string();
        }
        let budget = max_phys_w - ell_w;
        let mut cut = 0usize;
        for (i, g) in full.glyphs.iter().enumerate() {
            let right = g.x_phys + g.advance_phys.max(g.left_phys + g.width_phys as i32);
            if right <= budget {
                cut = i + 1;
            } else {
                break;
            }
        }
        let mut out: String = text.chars().take(cut).collect();
        while out.ends_with(' ') {
            out.pop();
        }
        out.push('…');
        out
    }

    /// Blend a single line of text into a BGRA/BGRX32 pixel buffer (`buf.len() >= buf_w * buf_h * 4`).
    ///
    /// `(origin_x, baseline_y)` are in physical screen pixels. `color_rgb` is `(r, g, b)`.
    /// Returns the hinted physical width drawn.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_line_bgra(
        &mut self,
        buf: &mut [u8],
        buf_w: u32,
        buf_h: u32,
        origin_x: i32,
        baseline_y: i32,
        clip_max_x: i32,
        text: &str,
        logical_px: f32,
        scale: f32,
        role: FontRole,
        color_rgb: (u8, u8, u8),
    ) -> i32 {
        let layout = self.layout_line(text, logical_px, scale, role);
        let (cr, cg, cb) = color_rgb;
        let max_x = clip_max_x.min(buf_w as i32);

        for g in &layout.glyphs {
            let rg = self.rasterize_cached(g.face_idx, g.glyph_id, layout.phys_px);
            if rg.width == 0 || rg.height == 0 {
                continue;
            }
            let gx0 = origin_x + g.x_phys + rg.left;
            let gy0 = baseline_y - rg.top;

            for row in 0..rg.height as i32 {
                let dy = gy0 + row;
                if dy < 0 || dy >= buf_h as i32 {
                    continue;
                }
                let src_row = (row as usize) * (rg.width as usize);
                let dst_row = (dy as usize) * (buf_w as usize);
                for col in 0..rg.width as i32 {
                    let dx = gx0 + col;
                    if dx < 0 || dx >= max_x {
                        continue;
                    }
                    let a = rg.alpha[src_row + col as usize];
                    if a == 0 {
                        continue;
                    }
                    let off = (dst_row + dx as usize) * 4;
                    if a == 255 {
                        buf[off] = cb;
                        buf[off + 1] = cg;
                        buf[off + 2] = cr;
                        buf[off + 3] = 255;
                    } else {
                        let inv = 255u32 - a as u32;
                        let au = a as u32;
                        buf[off] = ((cb as u32 * au + buf[off] as u32 * inv + 127) / 255) as u8;
                        buf[off + 1] =
                            ((cg as u32 * au + buf[off + 1] as u32 * inv + 127) / 255) as u8;
                        buf[off + 2] =
                            ((cr as u32 * au + buf[off + 2] as u32 * inv + 127) / 255) as u8;
                        buf[off + 3] = 255;
                    }
                }
            }
        }
        layout.width_phys
    }
}

impl Drop for TextEngine {
    fn drop(&mut self) {
        for f in &self.faces {
            unsafe {
                let _ = (self.ft.done_face)(f.ptr);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn test_hard_pixel_mode_zero_grey_pixels() {
        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        eng.set_mode(TextMode::HardPixel);
        let sample = "Hello World 0123456789 Oeg";
        let layout = eng.layout_line(sample, 12.0, 2.0, FontRole::UiRegular);
        assert!(layout.width_phys > 50);

        let mut total_ink = 0usize;
        for g in &layout.glyphs {
            let rg = eng.rasterize_cached(g.face_idx, g.glyph_id, layout.phys_px);
            for &a in &rg.alpha {
                assert!(
                    a == 0 || a == 255,
                    "HardPixel mode must emit strictly 0 or 255 alpha, got {a} on '{}'",
                    g.ch
                );
                if a == 255 {
                    total_ink += 1;
                }
            }
        }
        assert!(total_ink > 100, "expected visible ink pixels");
    }

    #[test]
    fn test_smooth_mode_has_antialiased_levels() {
        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        eng.set_mode(TextMode::Smooth);
        let layout = eng.layout_line("Hello OegQ8", 12.0, 2.0, FontRole::UiRegular);
        let mut levels = HashSet::new();
        for g in &layout.glyphs {
            let rg = eng.rasterize_cached(g.face_idx, g.glyph_id, layout.phys_px);
            for &a in &rg.alpha {
                levels.insert(a);
            }
        }
        assert!(
            levels.len() > 10,
            "Smooth mode should produce >10 distinct alpha levels, got {}",
            levels.len()
        );
    }

    #[test]
    fn test_ukrainian_cyrillic_renders_without_tofu() {
        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        eng.set_mode(TextMode::HardPixel);
        let text = "Привіт є і ї ґ Є І Ї Ґ";
        let layout = eng.layout_line(text, 12.0, 2.0, FontRole::UiRegular);
        let mut ink = 0usize;
        for g in &layout.glyphs {
            if !g.ch.is_whitespace() {
                assert_ne!(g.glyph_id, 0, "Cyrillic char '{}' fell back to tofu", g.ch);
                let rg = eng.rasterize_cached(g.face_idx, g.glyph_id, layout.phys_px);
                ink += rg.alpha.iter().filter(|&&a| a > 0).count();
            }
        }
        assert!(ink > 100, "Ukrainian Cyrillic string must draw visible ink");
    }

    #[test]
    fn test_cjk_fallback_lazy_and_renders_without_tofu() {
        assert!(is_cjk_char('日') && is_cjk_char('本') && is_cjk_char('か') && is_cjk_char('한'));
        assert!(!is_cjk_char('A') && !is_cjk_char('ґ') && !is_cjk_char('Ї') && !is_cjk_char(' '));

        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        eng.set_mode(TextMode::HardPixel);
        // ASCII + Ukrainian Cyrillic never touch the CJK face.
        let _ = eng.layout_line("Hello Привіт ґ", 12.0, 2.0, FontRole::UiRegular);
        assert!(eng.cjk_face.is_none(), "CJK fallback must stay lazy for Latin/Cyrillic");

        let Some(path) = resolve_cjk_font_path() else {
            eprintln!("no CJK font installed; skipping glyph check");
            return;
        };
        assert!(path.exists(), "resolved CJK font must exist: {}", path.display());
        let layout = eng.layout_line("日本", 12.0, 2.0, FontRole::UiRegular);
        assert!(eng.cjk_fallback_loaded());
        for g in &layout.glyphs {
            assert_ne!(g.glyph_id, 0, "CJK char '{}' fell back to tofu", g.ch);
            let rg = eng.rasterize_cached(g.face_idx, g.glyph_id, layout.phys_px);
            assert!(rg.alpha.iter().any(|&a| a > 0), "CJK char '{}' must draw ink", g.ch);
        }
    }

    #[test]
    fn test_find_font_file_in_prefers_name_order() {
        let dir = std::env::temp_dir().join(format!("nfua-cjk-scan-{}", std::process::id()));
        let sub = dir.join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join("DroidSansFallbackFull.ttf"), b"x").unwrap();
        std::fs::write(sub.join("NotoSansCJK-Regular.ttc"), b"x").unwrap();
        let got = find_font_file_in(std::slice::from_ref(&dir), &CJK_FALLBACK_FILES).unwrap();
        assert_eq!(got.file_name().unwrap(), "NotoSansCJK-Regular.ttc");
        assert!(find_font_file_in(&[dir.join("missing")], &CJK_FALLBACK_FILES).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_hidpi_physical_pixel_layout_and_hinted_width() {
        let mut eng = TextEngine::new(None).expect("libfreetype + libfontconfig available");
        eng.set_mode(TextMode::HardPixel);
        let layout = eng.layout_line(
            "AVATAR iii mmm 1234567890 Firefox Terminal",
            12.0,
            2.0,
            FontRole::UiRegular,
        );
        let mut has_half_logical = false;
        for g in &layout.glyphs {
            // Every logical x at scale=2.0 must be an exact multiple of 0.5
            let doubled = g.x_logical * 2.0;
            assert!(
                (doubled - doubled.round()).abs() < 1e-4,
                "logical x {} is not a multiple of 0.5",
                g.x_logical
            );
            if (g.x_logical.fract().abs() - 0.5).abs() < 1e-4 {
                has_half_logical = true;
            }
            // Hinted line width must cover every glyph's right ink edge
            let right_ink = g.x_phys + g.left_phys + g.width_phys as i32;
            assert!(
                layout.width_phys >= right_ink,
                "hinted width {} < glyph '{}' right edge {}",
                layout.width_phys,
                g.ch,
                right_ink
            );
        }
        assert!(
            has_half_logical,
            "expected at least one glyph to land on a .5 logical coordinate at 2x HiDPI"
        );
    }

    #[test]
    fn test_ui_font_prefers_arial_or_liberation_never_unhinted_noto() {
        let (ui_reg, _ui_bold, mono, _fb) = resolve_font_paths(None);
        let ui_p = ui_reg.expect("ui regular font must resolve");
        let ui_name = ui_p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
        assert!(
            ui_name.contains("arial") || ui_name.contains("liberation") || ui_name.contains("arimo"),
            "expected hand-hinted Arial / Liberation Sans / Arimo, got {}",
            ui_p.display()
        );
        if let Some(mp) = mono {
            let mname = mp.file_name().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
            assert!(
                !mname.contains("dejavusansmono"),
                "mono role must not default to dotted-zero DejaVuSansMono, got {}",
                mp.display()
            );
        }
    }
}
