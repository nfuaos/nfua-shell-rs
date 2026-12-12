//! Dynamic system font enumeration (`fc-list`), instant Fontconfig resolution
//! (`dlopen libfontconfig.so.1`), and custom FreeType dual-mode editor text engine
//! (`dlopen libfreetype.so.6`) supporting ANY installed system font family & style
//! (`Regular`, `Italic`, `Bold`, `Bold Italic`) with Ukrainian Cyrillic fallback.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::process::Command;

use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::TextMode;

// Verified FreeType x86_64 Linux ABI offsets & constants (matching nfua-common-rs)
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
const FT_LOAD_MONOCHROME: i32 = 1 << 12;
const FT_LOAD_TARGET_LIGHT: i32 = 1 << 16;
const FT_LOAD_TARGET_MONO: i32 = 2 << 16;
const FT_RENDER_MODE_NORMAL: u32 = 0;
const FT_RENDER_MODE_MONO: u32 = 2;
const FT_PIXEL_MODE_MONO: u8 = 1;
const FT_PIXEL_MODE_GRAY: u8 = 2;

const FC_MATCH_PATTERN: libc::c_int = 0;
const GLYPH_CACHE_CAP: usize = 512;

pub const FONT_STYLES: [&str; 4] = ["Regular", "Italic", "Bold", "Bold Italic"];
pub const FONT_SIZES: [i32; 16] = [8, 9, 10, 11, 12, 14, 16, 18, 20, 22, 24, 26, 28, 36, 48, 72];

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

#[derive(Debug, Clone)]
struct RasterGlyph {
    width: u32,
    height: u32,
    left: i32,
    top: i32,
    advance_phys: i32,
    alpha: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct CacheKey {
    face_idx: usize,
    glyph_id: u32,
    phys_px: u32,
    mode: TextMode,
}

/// Enumerate all unique primary installed system font families via `fc-list : family`,
/// sorted case-insensitively and deduplicated.
pub fn enumerate_system_fonts() -> Vec<String> {
    let mut seen = HashSet::<String>::new();
    let mut out = Vec::<String>::new();

    if let Ok(output) = Command::new("fc-list").args([":", "family"]).output() {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            for line in text.lines() {
                let primary = line.split(',').next().unwrap_or("").trim();
                if primary.is_empty() {
                    continue;
                }
                let key = primary.to_ascii_lowercase();
                if seen.insert(key) {
                    out.push(primary.to_string());
                }
            }
        }
    }

    if out.is_empty() {
        for fb in ["Arial", "Liberation Sans", "DejaVu Sans", "Noto Mono", "Liberation Mono"] {
            out.push(fb.to_string());
        }
    }
    out.sort_by(|a, b| {
        a.to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b))
    });
    out
}

/// Build a Fontconfig pattern string for `(family, style)` that accurately selects
/// weight and slant (`Regular`, `Italic`, `Bold`, `Bold Italic`, or custom style).
pub fn fontconfig_pattern(family: &str, style: &str) -> String {
    let fam = family.replace([':', ',', '\\'], " ");
    let fam = fam.trim();
    let fam = if fam.is_empty() { "sans-serif" } else { fam };
    let st_low = style.trim().to_ascii_lowercase();
    let is_bold = st_low.contains("bold");
    let is_italic = st_low.contains("italic") || st_low.contains("oblique");
    match (is_bold, is_italic) {
        (true, true) => format!("{fam}:weight=bold:slant=italic"),
        (true, false) => format!("{fam}:weight=bold:slant=roman"),
        (false, true) => format!("{fam}:weight=regular:slant=italic"),
        (false, false) => {
            if style.trim().is_empty() || st_low == "regular" || st_low == "normal" {
                format!("{fam}:weight=regular:slant=roman")
            } else {
                let clean_st = style.replace([':', '\\'], " ");
                format!("{fam}:style={}", clean_st.trim())
            }
        }
    }
}

/// Normalize style name into one of the standard four styles when possible.
pub fn normalize_style_name(style: &str) -> &'static str {
    let low = style.trim().to_ascii_lowercase();
    let bold = low.contains("bold");
    let italic = low.contains("italic") || low.contains("oblique");
    match (bold, italic) {
        (true, true) => "Bold Italic",
        (true, false) => "Bold",
        (false, true) => "Italic",
        (false, false) => "Regular",
    }
}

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
                ($name:literal, $ty:ty) => {{
                    let p = libc::dlsym(h, $name.as_ptr());
                    if p.is_null() {
                        libc::dlclose(h);
                        return None;
                    }
                    std::mem::transmute::<*mut libc::c_void, $ty>(p)
                }};
            }
            Some(Self {
                handle: h,
                init_load: sym!(
                    c"FcInitLoadConfigAndFonts",
                    unsafe extern "C" fn() -> *mut libc::c_void
                ),
                name_parse: sym!(
                    c"FcNameParse",
                    unsafe extern "C" fn(*const u8) -> *mut libc::c_void
                ),
                config_sub: sym!(
                    c"FcConfigSubstitute",
                    unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, libc::c_int) -> libc::c_int
                ),
                default_sub: sym!(c"FcDefaultSubstitute", unsafe extern "C" fn(*mut libc::c_void)),
                font_match: sym!(
                    c"FcFontMatch",
                    unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, *mut libc::c_int) -> *mut libc::c_void
                ),
                pattern_get_str: sym!(
                    c"FcPatternGetString",
                    unsafe extern "C" fn(
                        *const libc::c_void,
                        *const libc::c_char,
                        libc::c_int,
                        *mut *const libc::c_char,
                    ) -> libc::c_int
                ),
                pattern_destroy: sym!(c"FcPatternDestroy", unsafe extern "C" fn(*mut libc::c_void)),
                config_destroy: sym!(c"FcConfigDestroy", unsafe extern "C" fn(*mut libc::c_void)),
            })
        }
    }

    fn match_pattern(&self, cfg: *mut libc::c_void, pattern_str: &str) -> Option<(PathBuf, String)> {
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
                let file_ok =
                    (self.pattern_get_str)(matched, c"file".as_ptr(), 0, &mut file_ptr) == 0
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
}

impl Drop for FcLib {
    fn drop(&mut self) {
        unsafe {
            libc::dlclose(self.handle);
        }
    }
}

/// Resolve the default UI font family (honoring shell font-roles / Arial / Liberation Sans).
pub fn default_ui_family() -> String {
    if let Some(fam) = nfua_common_rs::text::resolve_role_family("ui") {
        return fam;
    }
    if let Some(fc) = FcLib::open() {
        let cfg = unsafe { (fc.init_load)() };
        if !cfg.is_null() {
            for cand in ["Arial", "Liberation Sans", "Arimo"] {
                if let Some((_, matched)) = fc.match_pattern(cfg, &format!("{cand}:weight=regular"))
                {
                    if matched.eq_ignore_ascii_case(cand) {
                        unsafe {
                            (fc.config_destroy)(cfg);
                        }
                        return matched;
                    }
                }
            }
            let fallback = fc
                .match_pattern(cfg, "sans-serif:weight=regular")
                .map(|(_, f)| f)
                .filter(|f| !f.is_empty());
            unsafe {
                (fc.config_destroy)(cfg);
            }
            if let Some(f) = fallback {
                return f;
            }
        }
    }
    "Arial".to_string()
}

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
                ($name:literal, $ty:ty) => {{
                    let p = libc::dlsym(h, $name.as_ptr());
                    if p.is_null() {
                        libc::dlclose(h);
                        return None;
                    }
                    std::mem::transmute::<*mut libc::c_void, $ty>(p)
                }};
            }
            let init_ft = sym!(
                c"FT_Init_FreeType",
                unsafe extern "C" fn(*mut *mut libc::c_void) -> libc::c_int
            );
            let mut library: *mut libc::c_void = std::ptr::null_mut();
            if init_ft(&mut library) != 0 || library.is_null() {
                libc::dlclose(h);
                return None;
            }
            Some(Self {
                handle: h,
                library,
                new_face: sym!(
                    c"FT_New_Face",
                    unsafe extern "C" fn(
                        *mut libc::c_void,
                        *const libc::c_char,
                        libc::c_long,
                        *mut *mut libc::c_void,
                    ) -> libc::c_int
                ),
                done_face: sym!(c"FT_Done_Face", unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int),
                done_ft: sym!(c"FT_Done_FreeType", unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int),
                set_pixel_sizes: sym!(
                    c"FT_Set_Pixel_Sizes",
                    unsafe extern "C" fn(*mut libc::c_void, u32, u32) -> libc::c_int
                ),
                get_char_index: sym!(
                    c"FT_Get_Char_Index",
                    unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> u32
                ),
                load_glyph: sym!(
                    c"FT_Load_Glyph",
                    unsafe extern "C" fn(*mut libc::c_void, u32, i32) -> libc::c_int
                ),
                render_glyph: sym!(
                    c"FT_Render_Glyph",
                    unsafe extern "C" fn(*mut libc::c_void, u32) -> libc::c_int
                ),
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

/// Custom FreeType editor font engine capable of loading ANY installed system font
/// family & style dynamically at runtime with crisp HardPixel / Smooth rendering.
pub struct EditorFont {
    ft: FtLib,
    fc: Option<FcLib>,
    fc_cfg: *mut libc::c_void,
    faces: Vec<LoadedFace>,
    primary_idx: usize,
    fallback_indices: Vec<usize>,
    mode: TextMode,
    family: String,
    style: String,
    cache: HashMap<CacheKey, RasterGlyph>,
    lru: VecDeque<CacheKey>,
    /// Advance widths for the current [`MetricsKey`]: ASCII in a flat table, the rest in a map.
    /// Line layout walks millions of characters; this keeps it to a lookup per character
    /// instead of a FreeType call plus a cloned glyph bitmap.
    adv_key: Option<MetricsKey>,
    adv_ascii: [i32; 128],
    adv_other: HashMap<char, i32>,
    /// Per-line column/pixel index kept for the editor's very long lines.
    pub(crate) line_cache: crate::linelayout::LineCache,
}

/// Everything a character's advance width depends on: primary face, raster mode, pixel size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetricsKey {
    primary_idx: usize,
    mode: TextMode,
    phys_px: u32,
}

const ADV_UNKNOWN: i32 = i32::MIN;

impl EditorFont {
    pub fn new(family: Option<&str>, style: &str, mode: TextMode) -> Option<Self> {
        let ft = FtLib::open()?;
        let fc = FcLib::open();
        let fc_cfg = fc
            .as_ref()
            .map(|lib| unsafe { (lib.init_load)() })
            .unwrap_or(std::ptr::null_mut());

        let mut eng = Self {
            ft,
            fc,
            fc_cfg,
            faces: Vec::new(),
            primary_idx: 0,
            fallback_indices: Vec::new(),
            mode,
            family: String::new(),
            style: String::new(),
            cache: HashMap::with_capacity(GLYPH_CACHE_CAP),
            lru: VecDeque::with_capacity(GLYPH_CACHE_CAP),
            adv_key: None,
            adv_ascii: [ADV_UNKNOWN; 128],
            adv_other: HashMap::new(),
            line_cache: crate::linelayout::LineCache::default(),
        };

        // Load compact fallback chain once (Ukrainian Cyrillic + symbols)
        let fb_queries = [
            "Liberation Sans:weight=regular",
            "DejaVu Sans:weight=regular",
            "Noto Sans:weight=regular",
            "Noto Sans Symbols 2:weight=regular",
        ];
        for q in fb_queries {
            if let Some((path, _)) = eng.match_fc(q) {
                if let Some(idx) = eng.ensure_face(&path) {
                    if !eng.fallback_indices.contains(&idx) {
                        eng.fallback_indices.push(idx);
                    }
                }
            }
        }

        eng.set_font(family, style);
        if eng.faces.is_empty() {
            return None;
        }
        Some(eng)
    }

    fn match_fc(&self, pattern: &str) -> Option<(PathBuf, String)> {
        if let Some(ref fc) = self.fc {
            if !self.fc_cfg.is_null() {
                if let Some(res) = fc.match_pattern(self.fc_cfg, pattern) {
                    return Some(res);
                }
            }
        }
        let out = Command::new("fc-match")
            .args(["-f", "%{file}\t%{family}", pattern])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let s = String::from_utf8_lossy(&out.stdout);
        let mut parts = s.trim().splitn(2, '\t');
        let file = parts.next()?.trim();
        if file.is_empty() {
            return None;
        }
        let fam = parts.next().unwrap_or("").trim().to_string();
        Some((PathBuf::from(file), fam))
    }

    fn ensure_face(&mut self, path: &Path) -> Option<usize> {
        if let Some(pos) = self.faces.iter().position(|f| f.path == path) {
            return Some(pos);
        }
        let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
        let mut ptr: *mut libc::c_void = std::ptr::null_mut();
        let rc = unsafe { (self.ft.new_face)(self.ft.library, c_path.as_ptr(), 0, &mut ptr) };
        if rc != 0 || ptr.is_null() {
            return None;
        }
        let idx = self.faces.len();
        self.faces.push(LoadedFace {
            ptr,
            path: path.to_path_buf(),
            last_phys_px: 0,
        });
        Some(idx)
    }

    /// Switch the active editor font to `(family, style)` immediately (instant cached reload).
    pub fn set_font(&mut self, family: Option<&str>, style: &str) {
        let target_fam = family
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
            .map(String::from)
            .unwrap_or_else(default_ui_family);
        let norm_style = if style.trim().is_empty() {
            "Regular".to_string()
        } else {
            style.trim().to_string()
        };

        if self.family == target_fam && self.style == norm_style && !self.faces.is_empty() {
            return;
        }

        let pat = fontconfig_pattern(&target_fam, &norm_style);
        if let Some((path, _matched_fam)) = self.match_fc(&pat) {
            if let Some(idx) = self.ensure_face(&path) {
                self.primary_idx = idx;
                self.family = target_fam;
                self.style = norm_style;
                return;
            }
        }
        if !self.faces.is_empty() {
            self.primary_idx = 0;
            self.family = target_fam;
            self.style = norm_style;
        }
    }

    pub fn set_mode(&mut self, mode: TextMode) {
        if self.mode != mode {
            self.mode = mode;
            self.cache.clear();
            self.lru.clear();
        }
    }

    pub fn current_family(&self) -> &str {
        &self.family
    }

    pub fn current_style(&self) -> &str {
        &self.style
    }

    pub fn current_file(&self) -> Option<&Path> {
        self.faces.get(self.primary_idx).map(|f| f.path.as_path())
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

    pub fn line_metrics(&mut self, logical_px: f32, scale: f32) -> (i32, i32, i32) {
        let phys_px = (logical_px * scale.max(0.5)).round().max(1.0) as u32;
        let idx = self.primary_idx;
        self.ensure_face_size(idx, phys_px);
        unsafe {
            let face_bytes = self.faces[idx].ptr.cast::<u8>();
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

    fn resolve_glyph(&self, ch: char) -> (usize, u32) {
        let primary = self.primary_idx;
        let cp = ch as libc::c_ulong;
        let gid = unsafe { (self.ft.get_char_index)(self.faces[primary].ptr, cp) };
        if gid != 0 {
            return (primary, gid);
        }
        for &fb in &self.fallback_indices {
            if fb == primary {
                continue;
            }
            let fgid = unsafe { (self.ft.get_char_index)(self.faces[fb].ptr, cp) };
            if fgid != 0 {
                return (fb, fgid);
            }
        }
        (primary, 0)
    }

    /// Rasterize the glyph into the cache if it is not there yet and return its key.
    fn cache_glyph(&mut self, face_idx: usize, glyph_id: u32, phys_px: u32) -> CacheKey {
        let key = CacheKey {
            face_idx,
            glyph_id,
            phys_px,
            mode: self.mode,
        };
        if self.cache.contains_key(&key) {
            return key;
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
        self.cache.insert(key, glyph);
        key
    }

    fn glyph_advance(&mut self, ch: char, phys_px: u32) -> i32 {
        let (face_idx, glyph_id) = self.resolve_glyph(ch);
        let key = self.cache_glyph(face_idx, glyph_id, phys_px);
        self.cache.get(&key).map_or(0, |g| g.advance_phys)
    }

    pub fn phys_px(logical_px: f32, scale: f32) -> u32 {
        (logical_px * scale.max(0.5)).round().max(1.0) as u32
    }

    /// Key that changes whenever advance widths at `phys_px` could change.
    pub fn metrics_key(&self, phys_px: u32) -> MetricsKey {
        MetricsKey {
            primary_idx: self.primary_idx,
            mode: self.mode,
            phys_px,
        }
    }

    /// Advance width of `ch` in physical pixels at `phys_px`, from the advance cache.
    pub fn advance(&mut self, ch: char, phys_px: u32) -> i32 {
        let key = self.metrics_key(phys_px);
        if self.adv_key != Some(key) {
            self.adv_key = Some(key);
            self.adv_ascii = [ADV_UNKNOWN; 128];
            self.adv_other.clear();
        }
        if ch.is_ascii() {
            let slot = ch as usize;
            if self.adv_ascii[slot] == ADV_UNKNOWN {
                self.adv_ascii[slot] = self.glyph_advance(ch, phys_px);
            }
            return self.adv_ascii[slot];
        }
        if let Some(&w) = self.adv_other.get(&ch) {
            return w;
        }
        let w = self.glyph_advance(ch, phys_px);
        self.adv_other.insert(ch, w);
        w
    }

    pub fn measure_width(&mut self, text: &str, logical_px: f32, scale: f32) -> i32 {
        let phys_px = Self::phys_px(logical_px, scale);
        let mut pen_x = 0i32;
        let mut max_right = 0i32;
        for ch in text.chars() {
            let (face_idx, glyph_id) = self.resolve_glyph(ch);
            let key = self.cache_glyph(face_idx, glyph_id, phys_px);
            let Some(rg) = self.cache.get(&key) else { continue };
            let ink_right = pen_x + rg.left + rg.width as i32;
            let adv_right = pen_x + rg.advance_phys;
            max_right = max_right.max(ink_right).max(adv_right);
            pen_x += rg.advance_phys;
        }
        max_right.max(pen_x).max(0)
    }

    /// Draw `text` starting at `origin_x`, clipped to `clip_min_x..clip_max_x`. Glyphs left of the
    /// clip are only advanced over and drawing stops at the right edge, so the cost follows the
    /// visible width, not the length of `text`. Returns the advance of the drawn prefix (the full
    /// width when nothing is cut off on the right).
    #[allow(clippy::too_many_arguments)]
    pub fn draw_line(
        &mut self,
        surf: &mut ShmSurface,
        origin_x: i32,
        baseline_y: i32,
        clip_min_x: i32,
        clip_max_x: i32,
        text: &str,
        logical_px: f32,
        scale: f32,
        color_rgb: (u8, u8, u8),
    ) -> i32 {
        let phys_px = Self::phys_px(logical_px, scale);
        let buf_w = surf.width();
        let buf_h = surf.height();
        let min_x = clip_min_x.max(0);
        let max_x = clip_max_x.min(buf_w as i32);
        if max_x <= min_x {
            return 0;
        }
        // Ink may overhang its advance box by up to about one em on either side.
        let slack = phys_px as i32;

        let mut pen_x = 0i32;
        for ch in text.chars() {
            let gx = origin_x.saturating_add(pen_x);
            if gx.saturating_sub(slack) >= max_x {
                break;
            }
            let adv = self.advance(ch, phys_px);
            if gx.saturating_add(adv).saturating_add(slack) <= min_x {
                pen_x = pen_x.saturating_add(adv);
                continue;
            }
            let (face_idx, glyph_id) = self.resolve_glyph(ch);
            let key = self.cache_glyph(face_idx, glyph_id, phys_px);
            if let Some(rg) = self.cache.get(&key) {
                blit_glyph(surf, rg, gx, baseline_y, min_x, max_x, buf_w, buf_h, color_rgb);
            }
            pen_x = pen_x.saturating_add(adv);
        }
        pen_x
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_glyph(
    surf: &mut ShmSurface,
    rg: &RasterGlyph,
    pen_x: i32,
    baseline_y: i32,
    min_x: i32,
    max_x: i32,
    buf_w: u32,
    buf_h: u32,
    (cr, cg, cb): (u8, u8, u8),
) {
    if rg.width == 0 || rg.height == 0 {
        return;
    }
    let buf = surf.pixels_mut();
    let gx0 = pen_x + rg.left;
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
            if dx < min_x || dx >= max_x {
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
                buf[off + 1] = ((cg as u32 * au + buf[off + 1] as u32 * inv + 127) / 255) as u8;
                buf[off + 2] = ((cr as u32 * au + buf[off + 2] as u32 * inv + 127) / 255) as u8;
                buf[off + 3] = 255;
            }
        }
    }
}

impl Drop for EditorFont {
    fn drop(&mut self) {
        for f in &self.faces {
            unsafe {
                let _ = (self.ft.done_face)(f.ptr);
            }
        }
        if let Some(ref fc) = self.fc {
            if !self.fc_cfg.is_null() {
                unsafe {
                    (fc.config_destroy)(self.fc_cfg);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_enumerate_system_fonts_includes_arial_and_many_families() {
        let fams = enumerate_system_fonts();
        assert!(
            fams.len() > 10,
            "expected >10 installed font families, got {}",
            fams.len()
        );
        assert!(
            fams.iter().any(|f| f.eq_ignore_ascii_case("Arial")),
            "expected Arial in system fonts list"
        );
    }

    #[test]
    fn test_editor_font_switches_family_and_style_cleanly() {
        let mut ef = EditorFont::new(Some("Arial"), "Regular", TextMode::HardPixel)
            .expect("EditorFont init");
        let w_reg = ef.measure_width("Hello World 123", 14.0, 2.0);
        assert!(w_reg > 40);
        let reg_path = ef.current_file().expect("regular path").to_path_buf();

        ef.set_font(Some("Arial"), "Bold");
        let bold_path = ef.current_file().expect("bold path").to_path_buf();
        assert_ne!(reg_path, bold_path, "Bold style must resolve a distinct bold font file");

        ef.set_font(Some("Noto Mono"), "Regular");
        let mono_path = ef.current_file().expect("mono path").to_path_buf();
        assert_ne!(reg_path, mono_path, "Switching to Noto Mono must resolve distinct font file");
        let w_i = ef.measure_width("iii", 14.0, 2.0);
        let w_m = ef.measure_width("mmm", 14.0, 2.0);
        assert_eq!(w_i, w_m, "Monospace font must have equal advance for iii and mmm");
    }
}
