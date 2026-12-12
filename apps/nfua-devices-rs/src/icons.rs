//! Device & overlay icon rasterizer matching `nfua_devices/app.py` (`Pictures`) & `assets/slots.json`.
//!
//! Resolution priority:
//! 1. User-assigned slot PNG from `~/.config/nfua/shell/icons.json` via `nfua_common_rs::assets`.
//! 2. Exact Fluent icon glyph from `FluentSystemIcons-Regular.ttf` via `dlopen("libfreetype.so.6")`.
//! 3. Crisp anti-aliased pure-Rust geometric fallback outlines for all 20 slots.
//!
//! Supports lower-left overlay marks: default printer (`#16a34a`) and problem (`#e8a400`).

use nfua_common_rs::assets;
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};
use std::collections::HashMap;
use std::env;
use std::ffi::CString;
use std::path::{Path, PathBuf};

// Verified FreeType x86_64 Linux ABI offsets (matching `nfua_common_rs::text`)
const FT_FACE_GLYPH_OFFSET: usize = 152;
const FT_SLOT_BITMAP_OFFSET: usize = 152;
const FT_SLOT_BITMAP_LEFT_OFFSET: usize = 192;
const FT_SLOT_BITMAP_TOP_OFFSET: usize = 196;
const FT_LOAD_DEFAULT: i32 = 0;
const FT_RENDER_MODE_NORMAL: u32 = 0;
const FT_PIXEL_MODE_GRAY: u8 = 2;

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

/// Exact FluentSystemIcons-Regular codepoints matching `assets/slots.json`.
pub fn slot_codepoint(slot: &str) -> u32 {
    match slot {
        "devices.app" | "devices.printer" => 0xf62c,
        "devices.computer" => 0xf011b,
        "devices.monitor" => 0xf083d,
        "devices.keyboard" => 0xf4b9,
        "devices.mouse" => 0xe446,
        "devices.gamepad" => 0xe68d,
        "devices.webcam" => 0xedf4,
        "devices.headset" => 0xe6f0,
        "devices.speakers" => 0xeb46,
        "devices.microphone" => 0xe7fd,
        "devices.storage" => 0xf840,
        "devices.phone" => 0xefa2,
        "devices.camera" => 0xf256,
        "devices.network" => 0xf0f5,
        "devices.bluetooth" => 0xf670,
        "devices.printer_pdf" => 0xe528,
        "devices.unknown" => 0xf640,
        "devices.overlay.default" => 0xf29a,
        "devices.overlay.problem" => 0xf03cf,
        _ => 0xf640,
    }
}

fn find_fluent_font() -> Option<PathBuf> {
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Ok(p) = env::var("NFUA_FLUENT_FONT") {
        if !p.is_empty() {
            cands.push(PathBuf::from(p));
        }
    }
    if let Ok(common) = env::var("NFUA_COMMON") {
        if !common.is_empty() {
            cands.push(
                Path::new(&common)
                    .join("nfua_common")
                    .join("data")
                    .join("fluent")
                    .join("FluentSystemIcons-Regular.ttf"),
            );
        }
    }
    for root in assets::source_roots() {
        cands.push(root.join("FluentSystemIcons-Regular.ttf"));
        cands.push(root.join("fluent").join("FluentSystemIcons-Regular.ttf"));
    }
    cands.push(PathBuf::from(
        "/usr/lib/nfua/nfua-common/nfua_common/data/fluent/FluentSystemIcons-Regular.ttf",
    ));
    cands.push(PathBuf::from(
        "/usr/share/nfua/fluent/FluentSystemIcons-Regular.ttf",
    ));
    let user = paths::xdg_base(XdgKind::Data).join(paths::ROOT);
    for sub in ["fluent", "nfua-devices/fluent", "devices/fluent", "nfua-devices/assets"] {
        cands.push(user.join(sub).join("FluentSystemIcons-Regular.ttf"));
    }
    // Relative sibling discovery from executable / cwd (works in worktrees & dev checkouts without hardcoded paths)
    for start in [
        env::current_exe().ok(),
        env::current_dir().ok(),
    ]
    .into_iter()
    .flatten()
    {
        let mut cur = start.as_path();
        for _ in 0..6 {
            let cand = cur
                .join("nfua-common")
                .join("nfua_common")
                .join("data")
                .join("fluent")
                .join("FluentSystemIcons-Regular.ttf");
            cands.push(cand);
            match cur.parent() {
                Some(p) => cur = p,
                None => break,
            }
        }
    }

    cands.into_iter().find(|p| p.is_file())
}

struct FluentFace {
    handle: *mut libc::c_void,
    ft_lib: *mut libc::c_void,
    face: *mut libc::c_void,
    set_pixel_sizes: unsafe extern "C" fn(*mut libc::c_void, u32, u32) -> i32,
    get_char_index: unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> u32,
    load_glyph: unsafe extern "C" fn(*mut libc::c_void, u32, i32) -> i32,
    render_glyph: unsafe extern "C" fn(*mut libc::c_void, u32) -> i32,
    done_face: unsafe extern "C" fn(*mut libc::c_void) -> i32,
    done_freetype: unsafe extern "C" fn(*mut libc::c_void) -> i32,
}

impl FluentFace {
    fn open(path: &Path) -> Option<Self> {
        let lib_name = CString::new("libfreetype.so.6").ok()?;
        // SAFETY: `dlopen` with NUL-terminated library name.
        let handle = unsafe { libc::dlopen(lib_name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return None;
        }
        unsafe {
            let sym = |name: &[u8]| -> Option<*mut libc::c_void> {
                let p = libc::dlsym(handle, name.as_ptr().cast());
                if p.is_null() { None } else { Some(p) }
            };
            let init_ft: unsafe extern "C" fn(*mut *mut libc::c_void) -> i32 =
                std::mem::transmute(sym(b"FT_Init_FreeType\0")?);
            let new_face: unsafe extern "C" fn(
                *mut libc::c_void,
                *const libc::c_char,
                libc::c_long,
                *mut *mut libc::c_void,
            ) -> i32 = std::mem::transmute(sym(b"FT_New_Face\0")?);
            let set_pixel_sizes = std::mem::transmute::<
                *mut libc::c_void,
                unsafe extern "C" fn(*mut libc::c_void, u32, u32) -> i32,
            >(sym(b"FT_Set_Pixel_Sizes\0")?);
            let get_char_index = std::mem::transmute::<
                *mut libc::c_void,
                unsafe extern "C" fn(*mut libc::c_void, libc::c_ulong) -> u32,
            >(sym(b"FT_Get_Char_Index\0")?);
            let load_glyph = std::mem::transmute::<
                *mut libc::c_void,
                unsafe extern "C" fn(*mut libc::c_void, u32, i32) -> i32,
            >(sym(b"FT_Load_Glyph\0")?);
            let render_glyph = std::mem::transmute::<
                *mut libc::c_void,
                unsafe extern "C" fn(*mut libc::c_void, u32) -> i32,
            >(sym(b"FT_Render_Glyph\0")?);
            let done_face: unsafe extern "C" fn(*mut libc::c_void) -> i32 =
                std::mem::transmute(sym(b"FT_Done_Face\0")?);
            let done_freetype: unsafe extern "C" fn(*mut libc::c_void) -> i32 =
                std::mem::transmute(sym(b"FT_Done_FreeType\0")?);

            let mut ft_lib: *mut libc::c_void = std::ptr::null_mut();
            if init_ft(&mut ft_lib) != 0 || ft_lib.is_null() {
                libc::dlclose(handle);
                return None;
            }
            let cpath = match CString::new(path.to_string_lossy().as_bytes()) {
                Ok(c) => c,
                Err(_) => {
                    done_freetype(ft_lib);
                    libc::dlclose(handle);
                    return None;
                }
            };
            let mut face: *mut libc::c_void = std::ptr::null_mut();
            if new_face(ft_lib, cpath.as_ptr(), 0, &mut face) != 0 || face.is_null() {
                done_freetype(ft_lib);
                libc::dlclose(handle);
                return None;
            }
            Some(Self {
                handle,
                ft_lib,
                face,
                set_pixel_sizes,
                get_char_index,
                load_glyph,
                render_glyph,
                done_face,
                done_freetype,
            })
        }
    }

    fn render_codepoint(&mut self, cp: u32, size: u32, rgb: (u8, u8, u8)) -> Option<IconPixmap> {
        let px = ((size as f32) * 0.86).round().max(8.0) as u32;
        unsafe {
            if (self.set_pixel_sizes)(self.face, 0, px) != 0 {
                return None;
            }
            let gid = (self.get_char_index)(self.face, cp as libc::c_ulong);
            if gid == 0 {
                return None;
            }
            if (self.load_glyph)(self.face, gid, FT_LOAD_DEFAULT) != 0 {
                return None;
            }
            let slot_ptr = *(self.face.cast::<u8>().add(FT_FACE_GLYPH_OFFSET).cast::<*mut libc::c_void>());
            if slot_ptr.is_null() {
                return None;
            }
            if (self.render_glyph)(slot_ptr, FT_RENDER_MODE_NORMAL) != 0 {
                return None;
            }
            let bmp = *(slot_ptr.cast::<u8>().add(FT_SLOT_BITMAP_OFFSET).cast::<FtBitmapRaw>());
            let _left = *(slot_ptr.cast::<u8>().add(FT_SLOT_BITMAP_LEFT_OFFSET).cast::<i32>());
            let _top = *(slot_ptr.cast::<u8>().add(FT_SLOT_BITMAP_TOP_OFFSET).cast::<i32>());
            if bmp.width == 0 || bmp.rows == 0 || bmp.buffer.is_null() {
                return None;
            }

            let mut rgba = vec![0u8; (size as usize) * (size as usize) * 4];
            let ox = ((size as i32) - (bmp.width as i32)) / 2;
            let oy = ((size as i32) - (bmp.rows as i32)) / 2;
            let pitch = bmp.pitch.unsigned_abs() as usize;

            for row in 0..bmp.rows {
                let dy = oy + row as i32;
                if dy < 0 || dy >= size as i32 {
                    continue;
                }
                let src_row = if bmp.pitch >= 0 {
                    bmp.buffer.add(row as usize * pitch)
                } else {
                    bmp.buffer.add((bmp.rows - 1 - row) as usize * pitch)
                };
                for col in 0..bmp.width {
                    let dx = ox + col as i32;
                    if dx < 0 || dx >= size as i32 {
                        continue;
                    }
                    let a = if bmp.pixel_mode == FT_PIXEL_MODE_GRAY {
                        *src_row.add(col as usize)
                    } else {
                        let byte = *src_row.add((col / 8) as usize);
                        if (byte & (0x80 >> (col % 8))) != 0 { 255 } else { 0 }
                    };
                    if a == 0 {
                        continue;
                    }
                    let off = ((dy as usize) * (size as usize) + (dx as usize)) * 4;
                    rgba[off] = rgb.0;
                    rgba[off + 1] = rgb.1;
                    rgba[off + 2] = rgb.2;
                    rgba[off + 3] = a;
                }
            }
            Some(IconPixmap {
                w: size,
                h: size,
                rgba,
            })
        }
    }
}

impl Drop for FluentFace {
    fn drop(&mut self) {
        unsafe {
            (self.done_face)(self.face);
            (self.done_freetype)(self.ft_lib);
            libc::dlclose(self.handle);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    slot: String,
    size: u32,
    default_mark: bool,
    problem_mark: bool,
    rgb: (u8, u8, u8),
}

pub struct Pictures {
    loader: IconLoader,
    fluent: Option<FluentFace>,
    cache: HashMap<CacheKey, IconPixmap>,
}

impl Pictures {
    pub fn new() -> Self {
        let fluent = find_fluent_font().and_then(|p| FluentFace::open(&p));
        Self {
            loader: IconLoader::new(),
            fluent,
            cache: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.cache.clear();
        self.loader.clear();
    }

    pub fn get(
        &mut self,
        slot: &str,
        size: u32,
        default_mark: bool,
        problem_mark: bool,
        rgb: (u8, u8, u8),
    ) -> IconPixmap {
        let sz = size.clamp(8, 256);
        let key = CacheKey {
            slot: slot.to_string(),
            size: sz,
            default_mark,
            problem_mark,
            rgb,
        };
        if let Some(hit) = self.cache.get(&key) {
            return hit.clone();
        }

        let mut base = self.render_base(slot, sz, rgb);
        if default_mark || problem_mark {
            let mark_sz = (sz / 3).max(8);
            let (mslot, mrgb) = if default_mark {
                ("devices.overlay.default", (0x16u8, 0xa3u8, 0x4au8))
            } else {
                ("devices.overlay.problem", (0xe8u8, 0xa4u8, 0x00u8))
            };
            let overlay = self.render_base(mslot, mark_sz, mrgb);
            composite_rgba(&mut base, &overlay, 0, (sz - mark_sz) as i32);
        }

        if self.cache.len() > 256 {
            self.cache.clear();
        }
        self.cache.insert(key, base.clone());
        base
    }

    fn render_base(&mut self, slot: &str, size: u32, rgb: (u8, u8, u8)) -> IconPixmap {
        // 1. User-assigned slot PNG override
        if let Some(resolved) = assets::resolve_slot_png(slot, size, false) {
            if let Some(mut pix) = self.loader.load(&resolved.path.to_string_lossy(), size).cloned() {
                if resolved.tint {
                    tint_rgba(&mut pix, rgb);
                }
                return pix;
            }
        }

        // 2. Exact Fluent icon glyph
        if let Some(ref mut face) = self.fluent {
            if let Some(pix) = face.render_codepoint(slot_codepoint(slot), size, rgb) {
                return pix;
            }
        }

        // 3. Crisp pure-Rust vector fallback
        render_fallback(slot, size, rgb)
    }
}

fn tint_rgba(pix: &mut IconPixmap, rgb: (u8, u8, u8)) {
    for px in pix.rgba.as_chunks_mut::<4>().0 {
        if px[3] > 0 {
            px[0] = rgb.0;
            px[1] = rgb.1;
            px[2] = rgb.2;
        }
    }
}

fn composite_rgba(dst: &mut IconPixmap, src: &IconPixmap, dx: i32, dy: i32) {
    let dw = dst.w as i32;
    let dh = dst.h as i32;
    for sy in 0..src.h as i32 {
        let ty = dy + sy;
        if ty < 0 || ty >= dh {
            continue;
        }
        for sx in 0..src.w as i32 {
            let tx = dx + sx;
            if tx < 0 || tx >= dw {
                continue;
            }
            let soff = ((sy as usize) * (src.w as usize) + (sx as usize)) * 4;
            let sa = src.rgba[soff + 3] as u32;
            if sa == 0 {
                continue;
            }
            let doff = ((ty as usize) * (dst.w as usize) + (tx as usize)) * 4;
            let da = dst.rgba[doff + 3] as u32;
            let out_a = sa + (da * (255 - sa) + 127) / 255;
            if out_a == 0 {
                continue;
            }
            for c in 0..3 {
                let sc = src.rgba[soff + c] as u32;
                let dc = dst.rgba[doff + c] as u32;
                let num = sc * sa * 255 + dc * da * (255 - sa);
                dst.rgba[doff + c] = ((num + (out_a * 255) / 2) / (out_a * 255)).min(255) as u8;
            }
            dst.rgba[doff + 3] = out_a.min(255) as u8;
        }
    }
}

// =========================================================================
// Pure-Rust crisp outline fallback icons (used only if Fluent TTF is absent)
// =========================================================================

fn put_aa(buf: &mut [u8], size: u32, x: i32, y: i32, rgb: (u8, u8, u8), alpha: f32) {
    if x < 0 || y < 0 || x >= size as i32 || y >= size as i32 || alpha <= 0.0 {
        return;
    }
    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    let off = ((y as usize) * (size as usize) + (x as usize)) * 4;
    if a > buf[off + 3] {
        buf[off] = rgb.0;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.2;
        buf[off + 3] = a;
    }
}

fn draw_box_outline(
    buf: &mut [u8],
    size: u32,
    bounds: (f32, f32, f32, f32),
    stroke: f32,
    rgb: (u8, u8, u8),
) {
    let (x0, y0, x1, y1) = bounds;
    let s = size as f32;
    let px0 = (x0 * s).round() as i32;
    let py0 = (y0 * s).round() as i32;
    let px1 = (x1 * s).round() as i32;
    let py1 = (y1 * s).round() as i32;
    let t = (stroke * s).round().max(1.0) as i32;
    for y in py0..py1 {
        for x in px0..px1 {
            if x < px0 + t || x >= px1 - t || y < py0 + t || y >= py1 - t {
                put_aa(buf, size, x, y, rgb, 1.0);
            }
        }
    }
}

fn draw_box_fill(
    buf: &mut [u8],
    size: u32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    rgb: (u8, u8, u8),
) {
    let s = size as f32;
    let px0 = (x0 * s).round() as i32;
    let py0 = (y0 * s).round() as i32;
    let px1 = (x1 * s).round() as i32;
    let py1 = (y1 * s).round() as i32;
    for y in py0..py1 {
        for x in px0..px1 {
            put_aa(buf, size, x, y, rgb, 1.0);
        }
    }
}

fn draw_ring(buf: &mut [u8], size: u32, cx: f32, cy: f32, r: f32, stroke: f32, rgb: (u8, u8, u8)) {
    let s = size as f32;
    let cxp = cx * s;
    let cyp = cy * s;
    let rp = r * s;
    let half = (stroke * s * 0.5).max(0.8);
    for y in 0..size as i32 {
        for x in 0..size as i32 {
            let d = (((x as f32 + 0.5 - cxp).powi(2) + (y as f32 + 0.5 - cyp).powi(2)).sqrt() - rp).abs();
            let cov = (half + 0.6 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                put_aa(buf, size, x, y, rgb, cov);
            }
        }
    }
}

fn render_fallback(slot: &str, size: u32, rgb: (u8, u8, u8)) -> IconPixmap {
    let mut buf = vec![0u8; (size as usize) * (size as usize) * 4];
    let st = 0.065;
    match slot {
        "devices.computer" => {
            draw_box_outline(&mut buf, size, (0.14, 0.14, 0.44, 0.84), st, rgb);
            draw_box_outline(&mut buf, size, (0.36, 0.28, 0.88, 0.72), st, rgb);
            draw_box_fill(&mut buf, size, 0.56, 0.72, 0.68, 0.84, rgb);
            draw_box_fill(&mut buf, size, 0.46, 0.80, 0.78, 0.86, rgb);
        }
        "devices.monitor" => {
            draw_box_outline(&mut buf, size, (0.12, 0.18, 0.88, 0.70), st, rgb);
            draw_box_fill(&mut buf, size, 0.44, 0.70, 0.56, 0.82, rgb);
            draw_box_fill(&mut buf, size, 0.32, 0.79, 0.68, 0.85, rgb);
        }
        "devices.keyboard" => {
            draw_box_outline(&mut buf, size, (0.10, 0.28, 0.90, 0.72), st, rgb);
            for col in 0..5 {
                let x = 0.20 + col as f32 * 0.13;
                draw_box_fill(&mut buf, size, x, 0.39, x + 0.07, 0.46, rgb);
                draw_box_fill(&mut buf, size, x, 0.50, x + 0.07, 0.57, rgb);
            }
            draw_box_fill(&mut buf, size, 0.28, 0.60, 0.72, 0.65, rgb);
        }
        "devices.mouse" => {
            draw_box_outline(&mut buf, size, (0.30, 0.14, 0.70, 0.86), st, rgb);
            draw_box_fill(&mut buf, size, 0.47, 0.24, 0.53, 0.42, rgb);
        }
        "devices.gamepad" => {
            draw_box_outline(&mut buf, size, (0.12, 0.28, 0.88, 0.74), st, rgb);
            draw_box_fill(&mut buf, size, 0.28, 0.42, 0.34, 0.60, rgb);
            draw_box_fill(&mut buf, size, 0.22, 0.48, 0.40, 0.54, rgb);
            draw_ring(&mut buf, size, 0.66, 0.46, 0.05, 0.05, rgb);
            draw_ring(&mut buf, size, 0.76, 0.56, 0.05, 0.05, rgb);
        }
        "devices.headset" => {
            draw_ring(&mut buf, size, 0.50, 0.50, 0.34, st, rgb);
            draw_box_outline(&mut buf, size, (0.14, 0.50, 0.30, 0.82), st, rgb);
            draw_box_outline(&mut buf, size, (0.70, 0.50, 0.86, 0.82), st, rgb);
        }
        "devices.phone" => {
            draw_box_outline(&mut buf, size, (0.28, 0.12, 0.72, 0.88), st, rgb);
            draw_box_fill(&mut buf, size, 0.42, 0.74, 0.58, 0.79, rgb);
        }
        "devices.storage" => {
            draw_box_outline(&mut buf, size, (0.34, 0.12, 0.66, 0.34), st, rgb);
            draw_box_outline(&mut buf, size, (0.26, 0.32, 0.74, 0.88), st, rgb);
        }
        "devices.camera" | "devices.webcam" => {
            draw_box_outline(&mut buf, size, (0.12, 0.26, 0.88, 0.78), st, rgb);
            draw_ring(&mut buf, size, 0.50, 0.52, 0.16, st, rgb);
        }
        "devices.printer" | "devices.app" | "devices.printer_pdf" => {
            draw_box_outline(&mut buf, size, (0.26, 0.14, 0.74, 0.36), st, rgb);
            draw_box_outline(&mut buf, size, (0.14, 0.32, 0.86, 0.70), st, rgb);
            draw_box_outline(&mut buf, size, (0.26, 0.54, 0.74, 0.86), st, rgb);
        }
        "devices.overlay.default" => {
            draw_ring(&mut buf, size, 0.50, 0.50, 0.40, 0.12, rgb);
            draw_box_fill(&mut buf, size, 0.32, 0.50, 0.48, 0.66, rgb);
            draw_box_fill(&mut buf, size, 0.44, 0.36, 0.70, 0.56, rgb);
        }
        "devices.overlay.problem" => {
            draw_ring(&mut buf, size, 0.50, 0.50, 0.40, 0.12, rgb);
            draw_box_fill(&mut buf, size, 0.45, 0.26, 0.55, 0.56, rgb);
            draw_box_fill(&mut buf, size, 0.45, 0.64, 0.55, 0.74, rgb);
        }
        _ => {
            draw_ring(&mut buf, size, 0.50, 0.50, 0.36, st, rgb);
        }
    }
    IconPixmap {
        w: size,
        h: size,
        rgba: buf,
    }
}
