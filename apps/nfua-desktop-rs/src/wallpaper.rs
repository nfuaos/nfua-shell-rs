//! Zero-bloat 4K Wallpaper Loader (streaming PNG + lazy `gdk-pixbuf` JPEG/WebP/BMP fallback),
//! Slideshow controller, and R18 Luminance-Preserving Rodrigues RGB Hue-Shift (Q14 Fixed-Point).

use std::f64::consts::PI;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::BufReader;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use nfua_common_rs::shm_surface::{self, ShmSurface};

// ---------------------------------------------------------------------------
// R18 Luminance-Preserving Rodrigues RGB Hue Rotation (Q14 Fixed-Point!)
// ---------------------------------------------------------------------------

/// 3×3 luminance-preserving Rodrigues rotation matrix around `(1/√3, 1/√3, 1/√3)`
/// scaled by `16384` (Q14 fixed-point) for blazing-fast integer 4K execution.
#[derive(Debug, Clone, Copy)]
pub struct HueMatrixQ14 {
    m: [[i32; 3]; 3],
}

impl HueMatrixQ14 {
    pub fn from_degrees(deg: f64) -> Self {
        let rad = deg * PI / 180.0;
        let cos_a = rad.cos();
        let sin_a = rad.sin();
        let one_third: f64 = 1.0 / 3.0;
        let sqrt_one_third = one_third.sqrt();
        let a00 = cos_a + (1.0 - cos_a) * one_third;
        let a01 = one_third * (1.0 - cos_a) - sqrt_one_third * sin_a;
        let a02 = one_third * (1.0 - cos_a) + sqrt_one_third * sin_a;
        let q = |v: f64| (v * 16384.0).round() as i32;
        Self {
            m: [
                [q(a00), q(a01), q(a02)],
                [q(a02), q(a00), q(a01)],
                [q(a01), q(a02), q(a00)],
            ],
        }
    }

    #[inline(always)]
    #[allow(dead_code)]
    pub fn rotate_rgb(&self, r: u8, g: u8, b: u8) -> (u8, u8, u8) {
        let ri = r as i32;
        let gi = g as i32;
        let bi = b as i32;
        let nr = ((self.m[0][0] * ri + self.m[0][1] * gi + self.m[0][2] * bi + 8192) >> 14)
            .clamp(0, 255) as u8;
        let ng = ((self.m[1][0] * ri + self.m[1][1] * gi + self.m[1][2] * bi + 8192) >> 14)
            .clamp(0, 255) as u8;
        let nb = ((self.m[2][0] * ri + self.m[2][1] * gi + self.m[2][2] * bi + 8192) >> 14)
            .clamp(0, 255) as u8;
        (nr, ng, nb)
    }
}

/// Compact RGB24 slice of ONLY the non-black bounding box (`bbox`) of a 4K wallpaper
/// so R18 hue-shift rotates minimal pixels and keeps RAM razor-low.
pub struct HueBboxCache {
    pub x0: u32,
    pub y0: u32,
    pub w: u32,
    pub h: u32,
    /// The bbox's pixels as R, G, B; empty when `solid` says they are all one colour.
    rgb24: Vec<u8>,
    /// Every bbox pixel is this R, G, B: nothing to keep but the colour.
    solid: Option<[u8; 3]>,
}

impl HueBboxCache {
    /// Extract non-black bounding box (any pixel with R|G|B >= 2) from a BGRA32 surface.
    pub fn extract_from_bgra(bgra: &[u8], full_w: u32, full_h: u32) -> Option<Self> {
        let mut min_x = full_w;
        let mut min_y = full_h;
        let mut max_x = 0u32;
        let mut max_y = 0u32;
        let stride = (full_w as usize) * 4;
        for y in 0..full_h {
            let row = &bgra[(y as usize) * stride..(y as usize + 1) * stride];
            for x in 0..full_w {
                let off = (x as usize) * 4;
                if row[off] >= 2 || row[off + 1] >= 2 || row[off + 2] >= 2 {
                    if x < min_x {
                        min_x = x;
                    }
                    if x > max_x {
                        max_x = x;
                    }
                    if y < min_y {
                        min_y = y;
                    }
                    if y > max_y {
                        max_y = y;
                    }
                }
            }
        }
        if min_x > max_x || min_y > max_y {
            return None;
        }
        let bw = max_x - min_x + 1;
        let bh = max_y - min_y + 1;
        let first = (min_y as usize) * stride + (min_x as usize) * 4;
        let first_px = [bgra[first], bgra[first + 1], bgra[first + 2]];
        let is_solid = (min_y..=max_y).all(|y| {
            let row = &bgra[(y as usize) * stride + (min_x as usize) * 4..(y as usize) * stride + (max_x as usize + 1) * 4];
            row.as_chunks::<4>().0.iter().all(|p| p[..3] == first_px)
        });
        if is_solid {
            return Some(Self {
                x0: min_x,
                y0: min_y,
                w: bw,
                h: bh,
                rgb24: Vec::new(),
                solid: Some([first_px[2], first_px[1], first_px[0]]),
            });
        }
        let mut rgb24 = Vec::with_capacity((bw as usize) * (bh as usize) * 3);
        for y in min_y..=max_y {
            let row_off = (y as usize) * stride;
            for x in min_x..=max_x {
                let off = row_off + (x as usize) * 4;
                rgb24.push(bgra[off + 2]);
                rgb24.push(bgra[off + 1]);
                rgb24.push(bgra[off]);
            }
        }
        Some(Self {
            x0: min_x,
            y0: min_y,
            w: bw,
            h: bh,
            rgb24,
            solid: None,
        })
    }

    /// Whole-screen cache of one solid colour, built straight from the configured colour
    /// (never from screen pixels, so desktop icons can never end up in it). Black is kept
    /// too: unlike `extract_from_bgra`, which returns `None` on an all-black screen.
    pub fn from_solid(full_w: u32, full_h: u32, rgb: (u8, u8, u8)) -> Self {
        Self {
            x0: 0,
            y0: 0,
            w: full_w,
            h: full_h,
            rgb24: Vec::new(),
            solid: Some([rgb.0, rgb.1, rgb.2]),
        }
    }

    /// Bytes of source pixels this cache keeps on the heap.
    pub fn heap_bytes(&self) -> usize {
        self.rgb24.capacity()
    }

    /// Apply Rodrigues hue rotation ONLY inside `bbox` directly onto `dst_bgra`.
    pub fn apply_hue_to_bgra(&self, dst_bgra: &mut [u8], full_w: u32, deg: f64) {
        let mat = HueMatrixQ14::from_degrees(deg);
        let (m00, m01, m02) = (mat.m[0][0], mat.m[0][1], mat.m[0][2]);
        let (m10, m11, m12) = (mat.m[1][0], mat.m[1][1], mat.m[1][2]);
        let (m20, m21, m22) = (mat.m[2][0], mat.m[2][1], mat.m[2][2]);
        let dst_stride = (full_w as usize) * 4;
        if let Some([r, g, b]) = self.solid {
            let (r, g, b) = (r as i32, g as i32, b as i32);
            let ch = |a: i32, bb: i32, c: i32| ((a * r + bb * g + c * b + 8192) >> 14).clamp(0, 255) as u8;
            let px = [ch(m20, m21, m22), ch(m10, m11, m12), ch(m00, m01, m02), 255u8];
            let x0 = (self.x0 as usize) * 4;
            let x1 = x0 + (self.w as usize) * 4;
            for y in self.y0 as usize..(self.y0 + self.h) as usize {
                for d in dst_bgra[y * dst_stride + x0..y * dst_stride + x1].as_chunks_mut::<4>().0 {
                    d.copy_from_slice(&px);
                }
            }
            return;
        }
        let src_stride = (self.w as usize) * 3;
        let x0_bytes = (self.x0 as usize) * 4;
        let row_dst_bytes = (self.w as usize) * 4;

        let process_band = |dst_band: &mut [u8], src_band: &[u8]| {
            for (dst_full_row, src_row) in dst_band
                .chunks_exact_mut(dst_stride)
                .zip(src_band.chunks_exact(src_stride))
            {
                let dst_row = &mut dst_full_row[x0_bytes..x0_bytes + row_dst_bytes];
                for (dpx, spx) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(src_row.as_chunks::<3>().0.iter()) {
                    let r = spx[0] as i32;
                    let g = spx[1] as i32;
                    let b = spx[2] as i32;
                    let nr = (m00 * r + m01 * g + m02 * b + 8192) >> 14;
                    let ng = (m10 * r + m11 * g + m12 * b + 8192) >> 14;
                    let nb = (m20 * r + m21 * g + m22 * b + 8192) >> 14;
                    dpx[0] = nb.clamp(0, 255) as u8;
                    dpx[1] = ng.clamp(0, 255) as u8;
                    dpx[2] = nr.clamp(0, 255) as u8;
                    dpx[3] = 255;
                }
            }
        };

        let y0 = self.y0 as usize;
        let bh = self.h as usize;
        let dst_active = &mut dst_bgra[y0 * dst_stride..(y0 + bh) * dst_stride];
        if bh < 256 {
            process_band(dst_active, &self.rgb24);
            return;
        }
        let workers = 4usize;
        let band_rows = bh.div_ceil(workers);
        std::thread::scope(|s| {
            let mut dst_rem = dst_active;
            let mut src_rem = self.rgb24.as_slice();
            let mut rows_left = bh;
            while rows_left > 0 {
                let take = rows_left.min(band_rows);
                let (dst_chunk, dst_rest) = dst_rem.split_at_mut(take * dst_stride);
                let (src_chunk, src_rest) = src_rem.split_at(take * src_stride);
                dst_rem = dst_rest;
                src_rem = src_rest;
                rows_left -= take;
                if rows_left == 0 {
                    process_band(dst_chunk, src_chunk);
                } else {
                    s.spawn(move || process_band(dst_chunk, src_chunk));
                }
            }
        });
    }
}

/// Exact cadence matching Python `hueshift.py`:
/// `slow` = 2.0° / 1667 ms (~5 min), `medium` = 2.0° / 667 ms (~2 min), `fast` = 2.0° / 333 ms (~1 min).
pub fn hue_interval_and_step(mode: &str) -> Option<(Duration, f64)> {
    match mode {
        "slow" => Some((Duration::from_millis(1667), 2.0)),
        "medium" => Some((Duration::from_millis(667), 2.0)),
        "fast" => Some((Duration::from_millis(333), 2.0)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Slideshow Controller
// ---------------------------------------------------------------------------

pub const PICTURE_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "bmp", "gif", "webp", "tif", "tiff", "ppm",
];

pub fn is_picture_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| PICTURE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

#[derive(Debug, Default)]
pub struct SlideshowState {
    pub folder: String,
    pub interval_min: u32,
    pub shuffle: bool,
    pub list: Vec<PathBuf>,
    pub index: usize,
    pub last_switch: Option<Instant>,
}

impl SlideshowState {
    pub fn configure(&mut self, folder: &str, interval_min: u32, shuffle: bool) {
        let changed = self.folder != folder || self.shuffle != shuffle;
        self.folder = folder.to_string();
        self.interval_min = interval_min.clamp(1, 1440);
        self.shuffle = shuffle;
        if changed {
            self.rescan();
        }
    }

    pub fn rescan(&mut self) {
        self.list.clear();
        self.index = 0;
        if self.folder.is_empty() {
            return;
        }
        let root = Path::new(&self.folder);
        if !root.is_dir() {
            return;
        }
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else {
                continue;
            };
            for ent in rd.flatten() {
                let p = ent.path();
                let nm = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if nm.starts_with('.') {
                    continue;
                }
                if p.is_dir() {
                    if stack.len() < 64 {
                        stack.push(p);
                    }
                } else if is_picture_path(&p) {
                    self.list.push(p);
                    if self.list.len() >= 2000 {
                        break;
                    }
                }
            }
            if self.list.len() >= 2000 {
                break;
            }
        }
        self.list.sort();
        if self.shuffle && self.list.len() > 1 {
            // Deterministic lightweight LCG shuffle seeded by time
            let mut seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x9e37_79b9_7f4a_7c15);
            for i in (1..self.list.len()).rev() {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let j = ((seed >> 32) as usize) % (i + 1);
                self.list.swap(i, j);
            }
        }
        self.last_switch = Some(Instant::now());
    }

    pub fn current(&self) -> Option<&Path> {
        self.list.get(self.index).map(|p| p.as_path())
    }

    pub fn advance(&mut self) -> bool {
        if self.list.is_empty() {
            return false;
        }
        self.index = (self.index + 1) % self.list.len();
        self.last_switch = Some(Instant::now());
        true
    }

    pub fn tick(&mut self) -> bool {
        if self.list.len() <= 1 {
            return false;
        }
        let iv = Duration::from_secs(self.interval_min.max(1) as u64 * 60);
        if self.last_switch.map(|t| t.elapsed() >= iv).unwrap_or(true) {
            return self.advance();
        }
        false
    }
}

// ---------------------------------------------------------------------------
// Zero-Bloat Image Loading (Streaming PNG + Lazy gdk-pixbuf for JPEG/WebP/BMP)
// ---------------------------------------------------------------------------

/// Bytes gdk-pixbuf really owns for a `w` x `h` image with `nc` channels and row stride `rs`:
/// every row but the last is `rs` long, the last only `w * nc` (it is not padded).
fn pixbuf_data_len(rs: usize, w: u32, h: u32, nc: usize) -> usize {
    if h == 0 {
        return 0;
    }
    rs.saturating_mul(h as usize - 1)
        .saturating_add((w as usize).saturating_mul(nc))
}

fn blit_rgb_styled(
    surface: &mut ShmSurface,
    sw: u32,
    sh: u32,
    stride_bytes: usize,
    bpp: usize,
    bytes: &[u8],
    style: &str,
) {
    let dw = surface.width();
    let dh = surface.height();
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return;
    }
    let sample = |sx: u32, sy: u32| -> (u8, u8, u8) {
        let sx = sx.min(sw - 1) as usize;
        let sy = sy.min(sh - 1) as usize;
        let off = sy * stride_bytes + sx * bpp;
        match bpp {
            3 | 4 => (bytes[off], bytes[off + 1], bytes[off + 2]),
            1 | 2 => (bytes[off], bytes[off], bytes[off]),
            _ => (0, 0, 0),
        }
    };

    let dst = surface.pixels_mut();
    let dst_stride = (dw as usize) * 4;
    match style {
        "tile" => {
            for y in 0..dh {
                let row_off = (y as usize) * dst_stride;
                for x in 0..dw {
                    let (r, g, b) = sample(x % sw, y % sh);
                    let off = row_off + (x as usize) * 4;
                    dst[off] = b;
                    dst[off + 1] = g;
                    dst[off + 2] = r;
                    dst[off + 3] = 255;
                }
            }
        }
        "center" => {
            let ox = (dw as i32 - sw as i32) / 2;
            let oy = (dh as i32 - sh as i32) / 2;
            for y in 0..dh as i32 {
                let sy = y - oy;
                if sy < 0 || sy >= sh as i32 {
                    continue;
                }
                let row_off = (y as usize) * dst_stride;
                for x in 0..dw as i32 {
                    let sx = x - ox;
                    if sx < 0 || sx >= sw as i32 {
                        continue;
                    }
                    let (r, g, b) = sample(sx as u32, sy as u32);
                    let off = row_off + (x as usize) * 4;
                    dst[off] = b;
                    dst[off + 1] = g;
                    dst[off + 2] = r;
                    dst[off + 3] = 255;
                }
            }
        }
        "stretch" => {
            for y in 0..dh {
                let sy = ((y as u64) * (sh as u64) / (dh as u64)) as u32;
                let row_off = (y as usize) * dst_stride;
                for x in 0..dw {
                    let sx = ((x as u64) * (sw as u64) / (dw as u64)) as u32;
                    let (r, g, b) = sample(sx, sy);
                    let off = row_off + (x as usize) * 4;
                    dst[off] = b;
                    dst[off + 1] = g;
                    dst[off + 2] = r;
                    dst[off + 3] = 255;
                }
            }
        }
        "fit" => {
            let k = (dw as f64 / sw as f64).min(dh as f64 / sh as f64);
            let rw = ((sw as f64 * k).round() as u32).clamp(1, dw);
            let rh = ((sh as f64 * k).round() as u32).clamp(1, dh);
            let ox = (dw - rw) / 2;
            let oy = (dh - rh) / 2;
            for y in 0..rh {
                let sy = ((y as u64) * (sh as u64) / (rh as u64)) as u32;
                let row_off = ((oy + y) as usize) * dst_stride;
                for x in 0..rw {
                    let sx = ((x as u64) * (sw as u64) / (rw as u64)) as u32;
                    let (r, g, b) = sample(sx, sy);
                    let off = row_off + ((ox + x) as usize) * 4;
                    dst[off] = b;
                    dst[off + 1] = g;
                    dst[off + 2] = r;
                    dst[off + 3] = 255;
                }
            }
        }
        _ => {
            // "fill" / "span" (cover center crop)
            let k = (dw as f64 / sw as f64).max(dh as f64 / sh as f64);
            let crop_w = (dw as f64 / k).min(sw as f64);
            let crop_h = (dh as f64 / k).min(sh as f64);
            let ox = (sw as f64 - crop_w) * 0.5;
            let oy = (sh as f64 - crop_h) * 0.5;
            for y in 0..dh {
                let sy = (oy + (y as f64) * crop_h / (dh as f64)) as u32;
                let row_off = (y as usize) * dst_stride;
                for x in 0..dw {
                    let sx = (ox + (x as f64) * crop_w / (dw as f64)) as u32;
                    let (r, g, b) = sample(sx, sy);
                    let off = row_off + (x as usize) * 4;
                    dst[off] = b;
                    dst[off + 1] = g;
                    dst[off + 2] = r;
                    dst[off + 3] = 255;
                }
            }
        }
    }
}

/// Decode any gdk-pixbuf-supported image (`jpg`, `jpeg`, `webp`, `bmp`, `gif`, `tiff`, etc.)
/// into a crisp aspect-preserving RGBA8888 thumbnail scaled to fit within `target_px × target_px`.
pub fn decode_thumbnail_rgba(path: &Path, target_px: u32) -> Option<(u32, u32, Vec<u8>)> {
    decode_thumbnail_rgba_box(path, target_px, target_px)
}

/// [`decode_thumbnail_rgba`] fitting a `max_w × max_h` box instead of a square (aspect ratio kept,
/// no cropping): wide desktop image previews use the full cell width.
pub fn decode_thumbnail_rgba_box(path: &Path, max_w: u32, max_h: u32) -> Option<(u32, u32, Vec<u8>)> {
    let bw = max_w.clamp(16, 512) as libc::c_int;
    let bh = max_h.clamp(16, 512) as libc::c_int;
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    unsafe {
        let flags = libc::RTLD_LAZY | libc::RTLD_NODELETE;
        let lib = libc::dlopen(c"libgdk_pixbuf-2.0.so.0".as_ptr(), flags);
        if lib.is_null() {
            return None;
        }
        let gobj = libc::dlopen(c"libgobject-2.0.so.0".as_ptr(), flags);
        let glib = libc::dlopen(c"libglib-2.0.so.0".as_ptr(), flags);

        type NewAtScaleFn = unsafe extern "C" fn(
            *const libc::c_char,
            libc::c_int,
            libc::c_int,
            libc::c_int,
            *mut *mut libc::c_void,
        ) -> *mut libc::c_void;
        type GetIntFn = unsafe extern "C" fn(*const libc::c_void) -> libc::c_int;
        type GetPixelsFn = unsafe extern "C" fn(*const libc::c_void) -> *const u8;
        type UnrefFn = unsafe extern "C" fn(*mut libc::c_void);

        let p_new = libc::dlsym(lib, c"gdk_pixbuf_new_from_file_at_scale".as_ptr());
        let p_w = libc::dlsym(lib, c"gdk_pixbuf_get_width".as_ptr());
        let p_h = libc::dlsym(lib, c"gdk_pixbuf_get_height".as_ptr());
        let p_rs = libc::dlsym(lib, c"gdk_pixbuf_get_rowstride".as_ptr());
        let p_nc = libc::dlsym(lib, c"gdk_pixbuf_get_n_channels".as_ptr());
        let p_px = libc::dlsym(lib, c"gdk_pixbuf_get_pixels".as_ptr());
        let p_unref = if !gobj.is_null() {
            libc::dlsym(gobj, c"g_object_unref".as_ptr())
        } else {
            libc::dlsym(lib, c"g_object_unref".as_ptr())
        };
        let p_err_free = if !glib.is_null() {
            libc::dlsym(glib, c"g_error_free".as_ptr())
        } else {
            std::ptr::null_mut()
        };

        if p_new.is_null()
            || p_w.is_null()
            || p_h.is_null()
            || p_rs.is_null()
            || p_nc.is_null()
            || p_px.is_null()
        {
            return None;
        }
        let f_new: NewAtScaleFn = std::mem::transmute(p_new);
        let f_w: GetIntFn = std::mem::transmute(p_w);
        let f_h: GetIntFn = std::mem::transmute(p_h);
        let f_rs: GetIntFn = std::mem::transmute(p_rs);
        let f_nc: GetIntFn = std::mem::transmute(p_nc);
        let f_px: GetPixelsFn = std::mem::transmute(p_px);

        let mut gerr: *mut libc::c_void = std::ptr::null_mut();
        let pixbuf = f_new(c_path.as_ptr(), bw, bh, 1, &mut gerr);
        if pixbuf.is_null() {
            if !gerr.is_null() && !p_err_free.is_null() {
                let f_ef: UnrefFn = std::mem::transmute(p_err_free);
                f_ef(gerr);
            }
            return None;
        }
        let sw = f_w(pixbuf).max(0) as u32;
        let sh = f_h(pixbuf).max(0) as u32;
        let rs = f_rs(pixbuf).max(0) as usize;
        let nc = f_nc(pixbuf).max(0) as usize;
        let ptr = f_px(pixbuf);
        let out = if sw > 0 && sh > 0 && (nc == 3 || nc == 4) && !ptr.is_null() && rs >= (sw as usize) * nc {
            // gdk-pixbuf does not pad the last row: never span `rs * sh` bytes.
            let slice = std::slice::from_raw_parts(ptr, pixbuf_data_len(rs, sw, sh, nc));
            let mut rgba = Vec::with_capacity((sw as usize) * (sh as usize) * 4);
            for y in 0..sh as usize {
                let row = &slice[y * rs..y * rs + (sw as usize) * nc];
                for x in 0..sw as usize {
                    let o = x * nc;
                    rgba.push(row[o]);
                    rgba.push(row[o + 1]);
                    rgba.push(row[o + 2]);
                    rgba.push(if nc == 4 { row[o + 3] } else { 255 });
                }
            }
            Some((sw, sh, rgba))
        } else {
            None
        };
        if !p_unref.is_null() {
            let f_unref: UnrefFn = std::mem::transmute(p_unref);
            f_unref(pixbuf);
        }
        out
    }
}

/// Lazy `dlopen("libgdk_pixbuf-2.0.so.0")` decoder ONLY for non-PNG images (JPEG/WebP/BMP/GIF/etc.)
/// so PNG 4K wallpapers incur ZERO glib/gdk-pixbuf RAM overhead!
fn decode_via_gdk_pixbuf(surface: &mut ShmSurface, path: &Path, style: &str) -> Result<bool, String> {
    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| "bad path".to_string())?;
    unsafe {
        let flags = libc::RTLD_LAZY | libc::RTLD_NODELETE;
        let lib = libc::dlopen(c"libgdk_pixbuf-2.0.so.0".as_ptr(), flags);
        if lib.is_null() {
            return Err("libgdk_pixbuf-2.0.so.0 not available".into());
        }
        let gobj = libc::dlopen(c"libgobject-2.0.so.0".as_ptr(), flags);
        let glib = libc::dlopen(c"libglib-2.0.so.0".as_ptr(), flags);

        type NewFromFileFn =
            unsafe extern "C" fn(*const libc::c_char, *mut *mut libc::c_void) -> *mut libc::c_void;
        type GetIntFn = unsafe extern "C" fn(*const libc::c_void) -> libc::c_int;
        type GetPixelsFn = unsafe extern "C" fn(*const libc::c_void) -> *const u8;
        type UnrefFn = unsafe extern "C" fn(*mut libc::c_void);

        let p_new = libc::dlsym(lib, c"gdk_pixbuf_new_from_file".as_ptr());
        let p_w = libc::dlsym(lib, c"gdk_pixbuf_get_width".as_ptr());
        let p_h = libc::dlsym(lib, c"gdk_pixbuf_get_height".as_ptr());
        let p_rs = libc::dlsym(lib, c"gdk_pixbuf_get_rowstride".as_ptr());
        let p_nc = libc::dlsym(lib, c"gdk_pixbuf_get_n_channels".as_ptr());
        let p_px = libc::dlsym(lib, c"gdk_pixbuf_get_pixels".as_ptr());
        let p_unref = if !gobj.is_null() {
            libc::dlsym(gobj, c"g_object_unref".as_ptr())
        } else {
            libc::dlsym(lib, c"g_object_unref".as_ptr())
        };
        let p_err_free = if !glib.is_null() {
            libc::dlsym(glib, c"g_error_free".as_ptr())
        } else {
            std::ptr::null_mut()
        };

        if p_new.is_null() || p_w.is_null() || p_h.is_null() || p_rs.is_null() || p_nc.is_null() || p_px.is_null() {
            return Err("gdk-pixbuf symbols missing".into());
        }
        let f_new: NewFromFileFn = std::mem::transmute(p_new);
        let f_w: GetIntFn = std::mem::transmute(p_w);
        let f_h: GetIntFn = std::mem::transmute(p_h);
        let f_rs: GetIntFn = std::mem::transmute(p_rs);
        let f_nc: GetIntFn = std::mem::transmute(p_nc);
        let f_px: GetPixelsFn = std::mem::transmute(p_px);

        let mut gerr: *mut libc::c_void = std::ptr::null_mut();
        let pixbuf = f_new(c_path.as_ptr(), &mut gerr);
        if pixbuf.is_null() {
            if !gerr.is_null() && !p_err_free.is_null() {
                let f_ef: UnrefFn = std::mem::transmute(p_err_free);
                f_ef(gerr);
            }
            return Err("gdk_pixbuf_new_from_file failed".into());
        }
        let sw = f_w(pixbuf).max(0) as u32;
        let sh = f_h(pixbuf).max(0) as u32;
        let rs = f_rs(pixbuf).max(0) as usize;
        let nc = f_nc(pixbuf).max(0) as usize;
        let ptr = f_px(pixbuf);
        if sw > 0 && sh > 0 && (nc == 3 || nc == 4) && !ptr.is_null() && rs >= (sw as usize) * nc {
            // gdk-pixbuf does not pad the last row: never span `rs * sh` bytes.
            let slice = std::slice::from_raw_parts(ptr, pixbuf_data_len(rs, sw, sh, nc));
            blit_rgb_styled(surface, sw, sh, rs, nc, slice, style);
        }
        if !p_unref.is_null() {
            let f_unref: UnrefFn = std::mem::transmute(p_unref);
            f_unref(pixbuf);
        }
    }
    shm_surface::trim_heap();
    Ok(true)
}

pub fn render_wallpaper_into_surface(
    surface: &mut ShmSurface,
    wp_mode: &str,
    wp_image: &str,
    wp_style: &str,
    wp_color: (u8, u8, u8),
) -> Result<bool, String> {
    surface.clear(wp_color);
    let use_picture = match wp_mode {
        "color" => false,
        "picture" | "slideshow" | "" => !wp_image.is_empty(),
        _ => !wp_image.is_empty(),
    };
    if !use_picture {
        return Ok(false);
    }
    let path = Path::new(wp_image);
    if !path.is_file() {
        return Ok(false);
    }

    // Sniff magic bytes to pick zero-overhead streaming PNG vs gdk-pixbuf fallback
    let mut magic = [0u8; 8];
    let is_png = File::open(path)
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut magic))
        .map(|()| &magic == b"\x89PNG\r\n\x1a\n")
        .unwrap_or(false);

    if !is_png {
        return decode_via_gdk_pixbuf(surface, path, wp_style);
    }

    let file = File::open(path).map_err(|e| format!("open wallpaper: {e}"))?;
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("png info: {e}"))?;
    let info = reader.info();
    let sw = info.width;
    let sh = info.height;
    // EXPAND turns palette / tRNS images into RGB(A) / gray+alpha: match the output format.
    let color_type = reader.output_color_type().0;
    let dw = surface.width();
    let dh = surface.height();
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return Ok(false);
    }

    // Fast 1:1 streaming zero-extra-RAM path when wallpaper matches 4K screen size!
    if sw == dw
        && sh == dh
        && matches!(wp_style, "fill" | "fit" | "stretch" | "center" | "span")
    {
        let dst = surface.pixels_mut();
        let stride = (dw as usize) * 4;
        for y in 0..dh {
            let Ok(Some(row)) = reader.next_row() else {
                break;
            };
            let src = row.data();
            let dst_row = &mut dst[(y as usize) * stride..(y as usize + 1) * stride];
            match color_type {
                png::ColorType::Rgb => {
                    for (d, s) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<3>().0.iter()) {
                        d[0] = s[2];
                        d[1] = s[1];
                        d[2] = s[0];
                        d[3] = 255;
                    }
                }
                png::ColorType::Rgba => {
                    for (d, s) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
                        d[0] = s[2];
                        d[1] = s[1];
                        d[2] = s[0];
                        d[3] = 255;
                    }
                }
                png::ColorType::Grayscale => {
                    for (d, &v) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(src.iter()) {
                        d[0] = v;
                        d[1] = v;
                        d[2] = v;
                        d[3] = 255;
                    }
                }
                png::ColorType::GrayscaleAlpha => {
                    for (d, s) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(src.as_chunks::<2>().0.iter()) {
                        d[0] = s[0];
                        d[1] = s[0];
                        d[2] = s[0];
                        d[3] = 255;
                    }
                }
                _ => {}
            }
        }
        drop(reader);
        shm_surface::trim_heap();
        return Ok(true);
    }

    // General scaled/cropped fit path (drops temp image immediately + malloc_trim)
    let mut img_buf = vec![0u8; reader.output_buffer_size()];
    let frame = reader
        .next_frame(&mut img_buf)
        .map_err(|e| format!("png frame: {e}"))?;
    let bytes = &img_buf[..frame.buffer_size()];
    let bpp = match color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        _ => return Ok(false),
    };
    blit_rgb_styled(surface, sw, sh, (sw as usize) * bpp, bpp, bytes, wp_style);
    drop(img_buf);
    shm_surface::trim_heap();
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("nfua-desktop-wp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn pixbuf_len_never_spans_the_unpadded_last_row() {
        // 3 rows of 5 RGB pixels with a 16-byte stride: 16 + 16 + 15 bytes, not 48.
        assert_eq!(pixbuf_data_len(16, 5, 3, 3), 47);
        assert_eq!(pixbuf_data_len(20, 5, 1, 4), 20);
        assert_eq!(pixbuf_data_len(16, 5, 0, 3), 0);
    }

    #[test]
    fn palette_png_wallpaper_uses_its_real_colour() {
        let dir = tmp_dir("palette");
        let p = dir.join("pal.png");
        {
            let f = std::fs::File::create(&p).unwrap();
            let mut enc = png::Encoder::new(std::io::BufWriter::new(f), 4, 4);
            enc.set_color(png::ColorType::Indexed);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_palette(vec![10u8, 200, 30]);
            enc.write_header().unwrap().write_image_data(&[0u8; 16]).unwrap();
        }
        for (w, h) in [(4, 4), (8, 6)] {
            let mut surf = ShmSurface::new_offscreen(w, h);
            let drawn = render_wallpaper_into_surface(&mut surf, "picture", p.to_str().unwrap(), "fill", (0, 0, 0));
            assert_eq!(drawn, Ok(true), "{w}x{h}");
            let px = &surf.pixels()[..4];
            assert_eq!((px[2], px[1], px[0]), (10, 200, 30), "{w}x{h}: BGRA of the palette colour");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn broken_wallpaper_files_never_panic() {
        let dir = tmp_dir("broken");
        let empty = dir.join("empty.png");
        std::fs::write(&empty, b"").unwrap();
        let trunc = dir.join("trunc.png");
        std::fs::write(&trunc, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0").unwrap();
        let missing = dir.join("missing.png");
        let mut surf = ShmSurface::new_offscreen(8, 8);
        for p in [&empty, &trunc, &missing, &dir] {
            let r = render_wallpaper_into_surface(&mut surf, "picture", p.to_str().unwrap(), "fit", (1, 2, 3));
            assert_ne!(r, Ok(true), "{}", p.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_rodrigues_hue_matrix_identity_and_luminance_preservation() {
        let id = HueMatrixQ14::from_degrees(0.0);
        assert_eq!(id.rotate_rgb(200, 80, 40), (200, 80, 40));
        let rot120 = HueMatrixQ14::from_degrees(120.0);
        let (r, g, b) = rot120.rotate_rgb(200, 50, 50);
        let sum_in = 200i32 + 50 + 50;
        let sum_out = r as i32 + g as i32 + b as i32;
        assert!((sum_in - sum_out).abs() <= 2);
        let rot73 = HueMatrixQ14::from_degrees(73.0);
        assert_eq!(rot73.rotate_rgb(128, 128, 128), (128, 128, 128));
    }

    /// A `w × h` BGRA buffer with `f(x, y) -> (r, g, b)`.
    fn bgra(w: u32, h: u32, f: impl Fn(u32, u32) -> (u8, u8, u8)) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let (r, g, b) = f(x, y);
                v.extend_from_slice(&[b, g, r, 255]);
            }
        }
        v
    }

    #[test]
    fn solid_colour_hue_cache_keeps_no_frame_copy_and_matches_the_full_path() {
        let (w, h) = (64u32, 40u32);
        let src = bgra(w, h, |_, _| (200, 60, 30));
        let solid = HueBboxCache::extract_from_bgra(&src, w, h).unwrap();
        assert_eq!(solid.heap_bytes(), 0, "a 4K solid colour used to keep 24.9 MB of RGB24");
        // The same pixels through the general RGB24 path must give identical bytes.
        let full = HueBboxCache {
            x0: 0,
            y0: 0,
            w,
            h,
            rgb24: src.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0]]).collect(),
            solid: None,
        };
        for deg in [0.0, 2.0, 73.0, 180.0, 359.0] {
            let mut a = vec![0u8; src.len()];
            let mut b = vec![0u8; src.len()];
            solid.apply_hue_to_bgra(&mut a, w, deg);
            full.apply_hue_to_bgra(&mut b, w, deg);
            assert_eq!(a, b, "{deg}°");
        }
    }

    #[test]
    fn picture_hue_cache_is_rgb24_of_the_bbox_only_and_identity_at_zero() {
        let (w, h) = (300u32, 270u32); // >= 256 rows: the banded 4-thread path runs too
        let src = bgra(w, h, |x, y| {
            if x < 10 || y < 5 { (0, 0, 0) } else { ((x * 3) as u8, (y * 5) as u8, (x ^ y) as u8 | 9) }
        });
        let hc = HueBboxCache::extract_from_bgra(&src, w, h).unwrap();
        assert_eq!((hc.x0, hc.y0, hc.w, hc.h), (10, 5, 290, 265));
        assert_eq!(hc.heap_bytes(), 290 * 265 * 3, "3 bytes per bbox pixel, not 4 per screen pixel");
        let mut out = vec![0u8; src.len()];
        for p in out.as_chunks_mut::<4>().0 {
            p[3] = 255;
        }
        hc.apply_hue_to_bgra(&mut out, w, 0.0);
        assert_eq!(out, src, "0° gives the wallpaper back bit for bit");
    }

    #[test]
    fn test_bbox_extract_skips_black_margins() {
        let mut bgra = vec![0u8; 10 * 10 * 4];
        bgra[(4 * 10 + 3) * 4 + 2] = 200;
        bgra[(7 * 10 + 6) * 4] = 180;
        let hc = HueBboxCache::extract_from_bgra(&bgra, 10, 10).unwrap();
        assert_eq!((hc.x0, hc.y0, hc.w, hc.h), (3, 4, 4, 4));
    }
}
