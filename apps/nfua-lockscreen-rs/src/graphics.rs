//! Pure-Rust 1:1 Lock Screen graphics, wallpaper/avatar loading, acrylic blur, and vector icons.
//!
//! Zero external image crate dependencies: decodes PNG/JPEG/WebP/BMP via `dlopen("libgdk_pixbuf-2.0.so.0")`
//! with fallback to `nfua_common_rs::icon_loader::decode_icon_file`, and renders the exact
//! deep-blue light-beam default picture, 1/8-scale Gaussian-like acrylic blur, circular avatars,
//! beveled tactical fallback avatar, Ethernet/Power/Accessibility/Arrow vector glyphs, and
//! software cursor matching `ui/lockui.py` 1:1.

use crate::settings::{self, LockConfig, LockTheme, Rgb};
use nfua_common_rs::config;
use nfua_common_rs::icon_loader;
use nfua_common_rs::modern_ui;
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::theme;
use nfua_common_rs::themes_gallery::{self, WallpaperPresetHint};
use serde_json::Value;
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};

const PICTURE_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "bmp"];
const AVATAR_MAX_BYTES: u64 = 4 * 1024 * 1024;
const AVATAR_MAX_DIM: u32 = 4096;

/// Opaque BGRA32 image layer matching `ShmSurface` pixel layout `[B, G, R, A]`.
#[derive(Clone)]
pub struct BgraImage {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

/// Straight RGBA8 image (used for alpha-clipped avatars).
#[derive(Clone)]
pub struct RgbaImage {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Wallpaper selection matching `lockui.py:picture_for`
// ---------------------------------------------------------------------------

/// Resolved backdrop layer source for curtain and blurred sign-in screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackdropSource {
    Picture(PathBuf),
    Solid(Rgb),
    DefaultBlue,
}

pub fn desktop_wallpaper_file() -> Option<PathBuf> {
    let cfg = config::read(&settings::desktop_config_path());
    let img = cfg
        .get("wallpaper")
        .and_then(Value::as_object)
        .and_then(|m| m.get("image"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if !img.is_empty() {
        let p = settings::expand_user(img);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn preset_backdrop_hint(lock_theme: &LockTheme) -> Option<BackdropSource> {
    let preset_id = lock_theme.active_preset.as_deref()?;
    let preset = themes_gallery::find_theme(preset_id)?;
    match preset.wallpaper_hint {
        WallpaperPresetHint::SolidColor(rgb) => Some(BackdropSource::Solid(rgb)),
        WallpaperPresetHint::StaticAsset(asset) => {
            let p = PathBuf::from(themes_gallery::resolve_static_wallpaper_path(asset));
            if p.is_file() {
                Some(BackdropSource::Picture(p))
            } else {
                None
            }
        }
        WallpaperPresetHint::LiveScene { .. } => None,
    }
}

/// Inspect active `desktop/config.json` wallpaper mode (picture, solid color, live preset).
pub fn desktop_backdrop_for(lock_theme: &LockTheme) -> Option<BackdropSource> {
    let cfg = config::read(&settings::desktop_config_path());
    let wp = cfg.get("wallpaper").and_then(Value::as_object)?;
    let mode = wp
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match mode.as_str() {
        "color" => {
            if let Some(rgb) = wp
                .get("color")
                .and_then(Value::as_str)
                .and_then(theme::hex_to_rgb)
            {
                return Some(BackdropSource::Solid(rgb));
            }
            preset_backdrop_hint(lock_theme)
        }
        "live" => preset_backdrop_hint(lock_theme)
            .or_else(|| settings::resolve_fallback_picture().map(BackdropSource::Picture)),
        "picture" | "" => {
            if let Some(img) = wp.get("image").and_then(Value::as_str) {
                if !img.trim().is_empty() {
                    let p = settings::expand_user(img);
                    if p.is_file() {
                        return Some(BackdropSource::Picture(p));
                    }
                }
            }
            if mode == "picture" {
                preset_backdrop_hint(lock_theme)
                    .or_else(|| settings::resolve_fallback_picture().map(BackdropSource::Picture))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Resolve effective lock backdrop honoring `LockConfig`, `desktop/config.json`, active
/// `LockTheme` preset hints, and `nfua-crimson-chevron-4k` fallback before `DefaultBlue`.
pub fn backdrop_for(
    cfg: &LockConfig,
    now_unix: Option<u64>,
    explicit_bg: bool,
    lock_theme: &LockTheme,
) -> BackdropSource {
    match cfg.background.as_str() {
        "picture" => picture_for(cfg, now_unix)
            .or_else(settings::resolve_fallback_picture)
            .map(BackdropSource::Picture)
            .unwrap_or(BackdropSource::DefaultBlue),
        "wallpaper" => desktop_backdrop_for(lock_theme)
            .or_else(|| preset_backdrop_hint(lock_theme))
            .or_else(|| settings::resolve_fallback_picture().map(BackdropSource::Picture))
            .unwrap_or(BackdropSource::DefaultBlue),
        "slideshow" => picture_for(cfg, now_unix)
            .or_else(settings::resolve_fallback_picture)
            .map(BackdropSource::Picture)
            .unwrap_or(BackdropSource::DefaultBlue),
        _ => {
            if explicit_bg {
                BackdropSource::DefaultBlue
            } else {
                desktop_backdrop_for(lock_theme)
                    .or_else(|| preset_backdrop_hint(lock_theme))
                    .or_else(|| settings::resolve_fallback_picture().map(BackdropSource::Picture))
                    .unwrap_or(BackdropSource::DefaultBlue)
            }
        }
    }
}

pub fn slideshow_files(folder: &str) -> Vec<PathBuf> {
    let dir = settings::expand_user(folder);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| PICTURE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
                    .unwrap_or(false)
        })
        .collect();
    files.sort();
    files
}

pub fn picture_for(cfg: &LockConfig, now_unix: Option<u64>) -> Option<PathBuf> {
    match cfg.background.as_str() {
        "picture" => {
            if cfg.picture.is_empty() {
                return None;
            }
            let p = settings::expand_user(&cfg.picture);
            if p.is_file() { Some(p) } else { None }
        }
        "wallpaper" => desktop_wallpaper_file(),
        "slideshow" => {
            let files = slideshow_files(&cfg.slideshow_folder);
            if files.is_empty() {
                return None;
            }
            let now = now_unix.unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            });
            let mins = cfg.slideshow_minutes.max(1) as u64;
            let slot = now / (60 * mins);
            // Deterministic hash of slot (stable within each slideshow interval)
            let h = slot.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let idx = ((h >> 33) as usize) % files.len();
            files.into_iter().nth(idx)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Image decoding via dlopen("libgdk_pixbuf-2.0.so.0") + icon_loader fallback
// ---------------------------------------------------------------------------

struct GdkPixbufApi {
    new_from_file:
        unsafe extern "C" fn(*const libc::c_char, *mut *mut libc::c_void) -> *mut libc::c_void,
    get_w: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    get_h: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    get_stride: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    get_nch: unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int,
    get_pixels: unsafe extern "C" fn(*mut libc::c_void) -> *const u8,
    unref: unsafe extern "C" fn(*mut libc::c_void),
    free_err: Option<unsafe extern "C" fn(*mut libc::c_void)>,
}

fn gdk_pixbuf_api() -> Option<&'static GdkPixbufApi> {
    static API: std::sync::OnceLock<Option<GdkPixbufApi>> = std::sync::OnceLock::new();
    API.get_or_init(|| unsafe {
        // GLib/GObject registers permanent GTypes; never dlclose libgdk_pixbuf!
        let h = libc::dlopen(
            c"libgdk_pixbuf-2.0.so.0".as_ptr(),
            libc::RTLD_LAZY | libc::RTLD_NODELETE,
        );
        if h.is_null() {
            return None;
        }
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let p = libc::dlsym(h, $name.as_ptr());
                if p.is_null() {
                    return None;
                }
                std::mem::transmute::<*mut libc::c_void, $ty>(p)
            }};
        }
        let free_err_ptr = libc::dlsym(h, c"g_error_free".as_ptr());
        let free_err = if free_err_ptr.is_null() {
            None
        } else {
            Some(std::mem::transmute::<
                *mut libc::c_void,
                unsafe extern "C" fn(*mut libc::c_void),
            >(free_err_ptr))
        };
        Some(GdkPixbufApi {
            new_from_file: sym!(
                c"gdk_pixbuf_new_from_file",
                unsafe extern "C" fn(*const libc::c_char, *mut *mut libc::c_void) -> *mut libc::c_void
            ),
            get_w: sym!(
                c"gdk_pixbuf_get_width",
                unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int
            ),
            get_h: sym!(
                c"gdk_pixbuf_get_height",
                unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int
            ),
            get_stride: sym!(
                c"gdk_pixbuf_get_rowstride",
                unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int
            ),
            get_nch: sym!(
                c"gdk_pixbuf_get_n_channels",
                unsafe extern "C" fn(*mut libc::c_void) -> libc::c_int
            ),
            get_pixels: sym!(
                c"gdk_pixbuf_get_pixels",
                unsafe extern "C" fn(*mut libc::c_void) -> *const u8
            ),
            unref: sym!(
                c"g_object_unref",
                unsafe extern "C" fn(*mut libc::c_void)
            ),
            free_err,
        })
    })
    .as_ref()
}

fn decode_with_gdk_pixbuf(path: &Path) -> Option<RgbaImage> {
    let api = gdk_pixbuf_api()?;
    let c_path = CString::new(path.to_string_lossy().as_bytes()).ok()?;
    unsafe {
        let mut gerr: *mut libc::c_void = std::ptr::null_mut();
        let pb = (api.new_from_file)(c_path.as_ptr(), &mut gerr);
        if !gerr.is_null() {
            if let Some(free_err) = api.free_err {
                free_err(gerr);
            }
        }
        if pb.is_null() {
            return None;
        }
        let w = (api.get_w)(pb);
        let ht = (api.get_h)(pb);
        let stride = (api.get_stride)(pb);
        let nch = (api.get_nch)(pb);
        let pixels = (api.get_pixels)(pb);

        let result = if w > 0
            && ht > 0
            && w <= 16384
            && ht <= 16384
            && stride > 0
            && !pixels.is_null()
            && (nch == 3 || nch == 4)
        {
            let wu = w as usize;
            let hu = ht as usize;
            let su = stride as usize;
            let mut out = vec![0u8; wu * hu * 4];
            for y in 0..hu {
                let src_row = std::slice::from_raw_parts(pixels.add(y * su), wu * nch as usize);
                let dst_row = &mut out[y * wu * 4..(y + 1) * wu * 4];
                if nch == 4 {
                    dst_row.copy_from_slice(src_row);
                } else {
                    for x in 0..wu {
                        dst_row[x * 4] = src_row[x * 3];
                        dst_row[x * 4 + 1] = src_row[x * 3 + 1];
                        dst_row[x * 4 + 2] = src_row[x * 3 + 2];
                        dst_row[x * 4 + 3] = 255;
                    }
                }
            }
            Some(RgbaImage {
                w: w as u32,
                h: ht as u32,
                data: out,
            })
        } else {
            None
        };

        (api.unref)(pb);
        result
    }
}

pub fn decode_image_rgba(path: &Path) -> Option<RgbaImage> {
    if !path.is_file() {
        return None;
    }
    if let Some(img) = decode_with_gdk_pixbuf(path) {
        return Some(img);
    }
    // Fallback for PNG/SVG via nfua-common-rs icon_loader
    let pix = icon_loader::decode_icon_file(path, 512)?;
    Some(RgbaImage {
        w: pix.w,
        h: pix.h,
        data: pix.rgba,
    })
}

/// Center-crop cover resize of an RGBA image into an opaque BGRA32 buffer `(dst_w, dst_h)`.
pub fn cover_scale_rgba_to_bgra(src: &RgbaImage, dst_w: u32, dst_h: u32) -> BgraImage {
    let dw = dst_w.max(1) as usize;
    let dh = dst_h.max(1) as usize;
    let sw = src.w.max(1) as usize;
    let sh = src.h.max(1) as usize;
    let scale = (dw as f32 / sw as f32).max(dh as f32 / sh as f32);
    let scaled_w = (sw as f32 * scale).max(dw as f32);
    let scaled_h = (sh as f32 * scale).max(dh as f32);
    let off_x = (scaled_w - dw as f32) * 0.5;
    let off_y = (scaled_h - dh as f32) * 0.5;

    let mut out = vec![0u8; dw * dh * 4];
    for y in 0..dh {
        let fy = (((y as f32 + off_y + 0.5) / scale) - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = fy - y0 as f32;
        let iy0 = y0 * sw;
        let iy1 = y1 * sw;
        let drow = y * dw;
        for x in 0..dw {
            let fx = (((x as f32 + off_x + 0.5) / scale) - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = fx - x0 as f32;

            let i00 = (iy0 + x0) * 4;
            let i10 = (iy0 + x1) * 4;
            let i01 = (iy1 + x0) * 4;
            let i11 = (iy1 + x1) * 4;

            let w00 = (1.0 - wx) * (1.0 - wy);
            let w10 = wx * (1.0 - wy);
            let w01 = (1.0 - wx) * wy;
            let w11 = wx * wy;

            let r = w00 * src.data[i00] as f32
                + w10 * src.data[i10] as f32
                + w01 * src.data[i01] as f32
                + w11 * src.data[i11] as f32;
            let g = w00 * src.data[i00 + 1] as f32
                + w10 * src.data[i10 + 1] as f32
                + w01 * src.data[i01 + 1] as f32
                + w11 * src.data[i11 + 1] as f32;
            let b = w00 * src.data[i00 + 2] as f32
                + w10 * src.data[i10 + 2] as f32
                + w01 * src.data[i01 + 2] as f32
                + w11 * src.data[i11 + 2] as f32;

            let di = (drow + x) * 4;
            out[di] = b.round().clamp(0.0, 255.0) as u8;
            out[di + 1] = g.round().clamp(0.0, 255.0) as u8;
            out[di + 2] = r.round().clamp(0.0, 255.0) as u8;
            out[di + 3] = 255;
        }
    }
    BgraImage {
        w: dst_w.max(1),
        h: dst_h.max(1),
        data: out,
    }
}

// ---------------------------------------------------------------------------
// 1:1 Default Blue Lock Screen Wallpaper (exact port of `lockui.py:default_picture`)
// ---------------------------------------------------------------------------

#[inline]
fn lerp_u8(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn blend_over(dst: &mut [f32; 3], sr: f32, sg: f32, sb: f32, alpha_01: f32) {
    let a = alpha_01.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    dst[0] = sr * a + dst[0] * inv;
    dst[1] = sg * a + dst[1] * inv;
    dst[2] = sb * a + dst[2] * inv;
}

/// Exact port of `ui/lockui.py:default_picture(w, h)`:
/// Deep blue diagonal gradient `#020b1f -> #03215a -> #010a1c`, 6 radial light beams from
/// `(0.58*w, 0.42*h)`, and soft bright radial glow.
pub fn default_picture(w: u32, h: u32) -> BgraImage {
    let wu = w.max(1) as usize;
    let hu = h.max(1) as usize;
    let wf = wu as f32;
    let hf = hu as f32;
    let inv_diag2 = 1.0 / (wf * wf + hf * hf).max(1.0);
    let cx = wf * 0.58;
    let cy = hf * 0.42;
    let inv_beam_r = 1.0 / (wf * 0.75).max(1.0);
    let glow_r = (hf * 0.30).max(1.0);
    let glow_r2 = glow_r * glow_r;
    let inv_glow_r = 1.0 / glow_r;
    let inv_y_squash = 1.0 / 0.55f32;

    // Precompute beam angular boundaries in the (dx, dy/0.55) plane.
    // Original angles: 180 + ang +/- spread -> all lie in (135°, 225°), so dx < 0!
    // In that half-plane, slope s = (-dy_s) / (-dx) = dy_s / dx = tan(ang).
    struct Beam {
        s_lo: f32,
        s_hi: f32,
        a0: f32,
        a1: f32,
    }
    const RAW_BEAMS: &[(f32, f32, f32)] = &[
        (-28.0, 7.0, 70.0),
        (-12.0, 5.0, 90.0),
        (4.0, 6.0, 80.0),
        (19.0, 4.0, 60.0),
        (33.0, 6.0, 45.0),
        (-40.0, 4.0, 40.0),
    ];
    let beams: Vec<Beam> = RAW_BEAMS
        .iter()
        .map(|&(ang, spread, alpha)| {
            let lo = (ang - spread).to_radians().tan();
            let hi = (ang + spread).to_radians().tan();
            Beam {
                s_lo: lo.min(hi),
                s_hi: lo.max(hi),
                a0: (alpha + 60.0) / 255.0,
                a1: alpha / 255.0,
            }
        })
        .collect();

    let mut out = vec![0u8; wu * hu * 4];
    for y in 0..hu {
        let yf = y as f32;
        let dy = yf - cy;
        let dy2 = dy * dy;
        let dy_s = dy * inv_y_squash;
        let row_off = y * wu;
        let y_grad = yf * hf;

        for x in 0..wu {
            let xf = x as f32;
            // 1. Diagonal background linear gradient
            let t = ((xf * wf + y_grad) * inv_diag2).clamp(0.0, 1.0);
            let mut rgb = if t <= 0.55 {
                let u = t / 0.55;
                [
                    lerp_u8(2.0, 3.0, u),
                    lerp_u8(11.0, 33.0, u),
                    lerp_u8(31.0, 90.0, u),
                ]
            } else {
                let u = (t - 0.55) / 0.45;
                [
                    lerp_u8(3.0, 1.0, u),
                    lerp_u8(33.0, 10.0, u),
                    lerp_u8(90.0, 28.0, u),
                ]
            };

            let dx = xf - cx;
            let dist2 = dx * dx + dy2;

            // 2. Six radial light beams (only in left half-plane dx < 0)
            if dx < -0.5 {
                let slope = dy_s / dx; // note: both dx and dy are negated relative to 180°, so ratio is +tan(ang)
                let neg_dx = -dx;
                let mut dist_opt: Option<f32> = None;
                for b in &beams {
                    // Anti-alias edge width ~ 1.2 px in slope space
                    let eps = 1.2 / neg_dx;
                    if slope >= b.s_lo - eps && slope <= b.s_hi + eps {
                        let cov = ((slope - (b.s_lo - eps)) / (2.0 * eps)).clamp(0.0, 1.0)
                            * (((b.s_hi + eps) - slope) / (2.0 * eps)).clamp(0.0, 1.0);
                        let dist = *dist_opt.get_or_insert_with(|| dist2.sqrt());
                        let u = (dist * inv_beam_r).clamp(0.0, 1.0);
                        if u < 1.0 {
                            let (sr, sg, sb, sa) = if u <= 0.35 {
                                let k = u / 0.35;
                                (
                                    lerp_u8(120.0, 40.0, k),
                                    lerp_u8(190.0, 120.0, k),
                                    lerp_u8(255.0, 230.0, k),
                                    lerp_u8(b.a0, b.a1, k),
                                )
                            } else {
                                let k = (u - 0.35) / 0.65;
                                (
                                    lerp_u8(40.0, 10.0, k),
                                    lerp_u8(120.0, 40.0, k),
                                    lerp_u8(230.0, 120.0, k),
                                    lerp_u8(b.a1, 0.0, k),
                                )
                            };
                            blend_over(&mut rgb, sr, sg, sb, sa * cov);
                        }
                    }
                }
            }

            // 3. Central radial bright point glow
            if dist2 < glow_r2 {
                let u = dist2.sqrt() * inv_glow_r;
                let (sr, sg, sb, sa) = if u <= 0.08 {
                    let k = u / 0.08;
                    (
                        lerp_u8(210.0, 120.0, k),
                        lerp_u8(235.0, 190.0, k),
                        255.0,
                        lerp_u8(230.0 / 255.0, 160.0 / 255.0, k),
                    )
                } else {
                    let k = (u - 0.08) / 0.92;
                    (
                        lerp_u8(120.0, 20.0, k),
                        lerp_u8(190.0, 70.0, k),
                        lerp_u8(255.0, 180.0, k),
                        lerp_u8(160.0 / 255.0, 0.0, k),
                    )
                };
                blend_over(&mut rgb, sr, sg, sb, sa);
            }

            let di = (row_off + x) * 4;
            out[di] = rgb[2].round().clamp(0.0, 255.0) as u8;
            out[di + 1] = rgb[1].round().clamp(0.0, 255.0) as u8;
            out[di + 2] = rgb[0].round().clamp(0.0, 255.0) as u8;
            out[di + 3] = 255;
        }
    }
    BgraImage {
        w: w.max(1),
        h: h.max(1),
        data: out,
    }
}

pub fn load_lock_picture(path: Option<&Path>, w: u32, h: u32) -> BgraImage {
    if let Some(p) = path {
        if let Some(rgba) = decode_image_rgba(p) {
            return cover_scale_rgba_to_bgra(&rgba, w, h);
        }
    }
    default_picture(w, h)
}

pub fn solid_bgra(rgb: Rgb, w: u32, h: u32) -> BgraImage {
    let wu = w.max(1) as usize;
    let hu = h.max(1) as usize;
    let mut out = vec![0u8; wu * hu * 4];
    for px in out.as_chunks_mut::<4>().0 {
        px[0] = rgb.2;
        px[1] = rgb.1;
        px[2] = rgb.0;
        px[3] = 255;
    }
    BgraImage {
        w: w.max(1),
        h: h.max(1),
        data: out,
    }
}

pub fn render_backdrop(source: &BackdropSource, w: u32, h: u32) -> BgraImage {
    match source {
        BackdropSource::Picture(p) => load_lock_picture(Some(p.as_path()), w, h),
        BackdropSource::Solid(rgb) => solid_bgra(*rgb, w, h),
        BackdropSource::DefaultBlue => default_picture(w, h),
    }
}

/// True when the sampled average luminance of `img` indicates a light backdrop
/// (e.g. Cozy Warm Cream / Sakura Pastel), so foreground text uses dark ink.
pub fn backdrop_is_light(img: &BgraImage) -> bool {
    let w = img.w as usize;
    let h = img.h as usize;
    if w == 0 || h == 0 || img.data.len() < w * h * 4 {
        return false;
    }
    let cols = w.min(16);
    let rows = h.min(16);
    let mut lum_sum = 0.0f64;
    let mut count = 0u32;
    for ry in 0..rows {
        let y = (ry * h) / rows;
        for rx in 0..cols {
            let x = (rx * w) / cols;
            let idx = (y * w + x) * 4;
            let r = f64::from(img.data[idx + 2]) / 255.0;
            let g = f64::from(img.data[idx + 1]) / 255.0;
            let b = f64::from(img.data[idx]) / 255.0;
            lum_sum += 0.2126 * r + 0.7152 * g + 0.0722 * b;
            count += 1;
        }
    }
    count > 0 && (lum_sum / f64::from(count)) >= 0.45
}

pub fn plain_signin_bg_themed(lock_theme: &LockTheme, w: u32, h: u32) -> BgraImage {
    let tint = modern_ui::mix_rgb(
        lock_theme.canvas,
        lock_theme.accent,
        if lock_theme.is_light { 0.14 } else { 0.24 },
    );
    solid_bgra(tint, w, h)
}

#[allow(dead_code)]
pub fn plain_signin_bg(w: u32, h: u32) -> BgraImage {
    solid_bgra((0x00, 0x63, 0xb1), w, h)
}

// ---------------------------------------------------------------------------
// Acrylic blur (1:1 with `lockui.py:acrylic`: 1/8 downscale -> blur -> upscale -> dim 56/255)
// ---------------------------------------------------------------------------

fn resize_bgra_bilinear(src: &BgraImage, dst_w: u32, dst_h: u32) -> BgraImage {
    let dw = dst_w.max(1) as usize;
    let dh = dst_h.max(1) as usize;
    let sw = src.w.max(1) as usize;
    let sh = src.h.max(1) as usize;
    let mut out = vec![0u8; dw * dh * 4];
    let sx_ratio = sw as f32 / dw as f32;
    let sy_ratio = sh as f32 / dh as f32;
    for y in 0..dh {
        let fy = ((y as f32 + 0.5) * sy_ratio - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = fy - y0 as f32;
        let iy0 = y0 * sw;
        let iy1 = y1 * sw;
        let drow = y * dw;
        for x in 0..dw {
            let fx = ((x as f32 + 0.5) * sx_ratio - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let wx = fx - x0 as f32;
            let i00 = (iy0 + x0) * 4;
            let i10 = (iy0 + x1) * 4;
            let i01 = (iy1 + x0) * 4;
            let i11 = (iy1 + x1) * 4;
            let w00 = (1.0 - wx) * (1.0 - wy);
            let w10 = wx * (1.0 - wy);
            let w01 = (1.0 - wx) * wy;
            let w11 = wx * wy;
            let di = (drow + x) * 4;
            for c in 0..3 {
                let v = w00 * src.data[i00 + c] as f32
                    + w10 * src.data[i10 + c] as f32
                    + w01 * src.data[i01 + c] as f32
                    + w11 * src.data[i11 + c] as f32;
                out[di + c] = v.round().clamp(0.0, 255.0) as u8;
            }
            out[di + 3] = 255;
        }
    }
    BgraImage {
        w: dst_w.max(1),
        h: dst_h.max(1),
        data: out,
    }
}

pub(crate) fn box_blur_bgra(img: &mut BgraImage, radius: usize) {
    let w = img.w as usize;
    let h = img.h as usize;
    // `w as isize - 1` would make `clamp(0, -1)` panic on an empty image, and a
    // short buffer would index out of bounds: leave such images untouched.
    if radius == 0 || w == 0 || h == 0 || img.data.len() < w * h * 4 {
        return;
    }
    let mut tmp = vec![0u8; img.data.len()];
    let r = radius as isize;
    let span = (2 * radius + 1) as u32;

    // Horizontal pass
    for y in 0..h {
        let row = y * w;
        let mut acc = [0u32; 3];
        for k in -r..=r {
            let x = k.clamp(0, w as isize - 1) as usize;
            let idx = (row + x) * 4;
            acc[0] += img.data[idx] as u32;
            acc[1] += img.data[idx + 1] as u32;
            acc[2] += img.data[idx + 2] as u32;
        }
        for x in 0..w {
            let di = (row + x) * 4;
            tmp[di] = (acc[0] / span) as u8;
            tmp[di + 1] = (acc[1] / span) as u8;
            tmp[di + 2] = (acc[2] / span) as u8;
            tmp[di + 3] = 255;
            let x_out = (x as isize - r).clamp(0, w as isize - 1) as usize;
            let x_in = (x as isize + r + 1).clamp(0, w as isize - 1) as usize;
            let io = (row + x_out) * 4;
            let ii = (row + x_in) * 4;
            for c in 0..3 {
                acc[c] = acc[c] + img.data[ii + c] as u32 - img.data[io + c] as u32;
            }
        }
    }

    // Vertical pass
    for x in 0..w {
        let mut acc = [0u32; 3];
        for k in -r..=r {
            let y = k.clamp(0, h as isize - 1) as usize;
            let idx = (y * w + x) * 4;
            acc[0] += tmp[idx] as u32;
            acc[1] += tmp[idx + 1] as u32;
            acc[2] += tmp[idx + 2] as u32;
        }
        for y in 0..h {
            let di = (y * w + x) * 4;
            img.data[di] = (acc[0] / span) as u8;
            img.data[di + 1] = (acc[1] / span) as u8;
            img.data[di + 2] = (acc[2] / span) as u8;
            img.data[di + 3] = 255;
            let y_out = (y as isize - r).clamp(0, h as isize - 1) as usize;
            let y_in = (y as isize + r + 1).clamp(0, h as isize - 1) as usize;
            let io = (y_out * w + x) * 4;
            let ii = (y_in * w + x) * 4;
            for c in 0..3 {
                acc[c] = acc[c] + tmp[ii + c] as u32 - tmp[io + c] as u32;
            }
        }
    }
}

pub fn acrylic_blur(pic: &BgraImage, radius_px: f32) -> BgraImage {
    let sw = (pic.w / 8).max(1);
    let sh = (pic.h / 8).max(1);
    let mut small = resize_bgra_bilinear(pic, sw, sh);
    let r = ((radius_px / 8.0) * 0.45).round().max(2.0) as usize;
    for _ in 0..3 {
        box_blur_bgra(&mut small, r);
    }
    let mid = resize_bgra_bilinear(&small, (pic.w / 2).max(1), (pic.h / 2).max(1));
    let mut big = resize_bgra_bilinear(&mid, pic.w, pic.h);
    // Apply exact QColor(0, 0, 0, 56) dim scrim -> multiply by (255 - 56) / 255 = 199 / 255
    for px in big.data.as_chunks_mut::<4>().0 {
        px[0] = ((px[0] as u32 * 199) / 255) as u8;
        px[1] = ((px[1] as u32 * 199) / 255) as u8;
        px[2] = ((px[2] as u32 * 199) / 255) as u8;
        px[3] = 255;
    }
    big
}

// ---------------------------------------------------------------------------
// User Avatar (configured ~/.face -> shipped NFUA default avatar -> tactical octagon fallback)
// ---------------------------------------------------------------------------

fn default_avatar_candidates(user_picture: &str) -> Vec<PathBuf> {
    let mut cands = Vec::new();
    if !user_picture.trim().is_empty() {
        cands.push(settings::expand_user(user_picture));
    }
    cands.push(PathBuf::from("/usr/share/nfua/avatars/nfua-default-avatar.png"));
    cands.push(PathBuf::from("/usr/share/pixmaps/nfua-default-avatar.png"));
    // Check sibling nfua-backgrounds checkout relative to executable or CWD (never hardcoded user path)
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent();
        for _ in 0..5 {
            if let Some(dir) = cur {
                let p = dir.join("nfua-backgrounds/avatars/default/nfua-default-avatar.png");
                if p.is_file() {
                    cands.push(p);
                    break;
                }
                cur = dir.parent();
            }
        }
    }
    cands
}

fn load_valid_avatar_file(user_picture: &str) -> Option<RgbaImage> {
    for cand in default_avatar_candidates(user_picture) {
        let Ok(md) = fs::metadata(&cand) else {
            continue;
        };
        if !md.is_file() || md.len() == 0 || md.len() > AVATAR_MAX_BYTES {
            continue;
        }
        if let Some(img) = decode_image_rgba(&cand) {
            if img.w > 0 && img.h > 0 && img.w <= AVATAR_MAX_DIM && img.h <= AVATAR_MAX_DIM {
                return Some(img);
            }
        }
    }
    None
}

/// Render a circularly-cropped user avatar (or beveled tactical octagon fallback) of `size x size` RGBA8.
pub fn render_avatar(user_picture: &str, size: u32) -> RgbaImage {
    let sz = size.max(8) as usize;
    if let Some(face) = load_valid_avatar_file(user_picture) {
        let bgra = cover_scale_rgba_to_bgra(&face, sz as u32, sz as u32);
        let mut out = vec![0u8; sz * sz * 4];
        let c = (sz as f32) * 0.5;
        let rad = c - 0.5;
        for y in 0..sz {
            let dy = (y as f32 + 0.5) - c;
            for x in 0..sz {
                let dx = (x as f32 + 0.5) - c;
                let dist = (dx * dx + dy * dy).sqrt();
                let cov = (rad + 0.5 - dist).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }
                let si = (y * sz + x) * 4;
                out[si] = bgra.data[si + 2];
                out[si + 1] = bgra.data[si + 1];
                out[si + 2] = bgra.data[si];
                out[si + 3] = (cov * 255.0).round() as u8;
            }
        }
        return RgbaImage {
            w: sz as u32,
            h: sz as u32,
            data: out,
        };
    }

    // Fallback: beveled tactical octagon with rim glow and geometric visor silhouette
    // (1:1 port of `lockui.py:_default_avatar`)
    render_tactical_fallback_avatar(sz as u32)
}

fn oct_sdf(px: f32, py: f32, half: f32, chamfer: f32) -> f32 {
    let ax = px.abs();
    let ay = py.abs();
    let d_box = (ax - half).max(ay - half);
    let d_diag = (ax + ay - (2.0 * half - chamfer)) * std::f32::consts::FRAC_1_SQRT_2;
    d_box.max(d_diag)
}

pub(crate) fn point_in_poly(px: f32, py: f32, pts: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let n = pts.len();
    if n < 3 {
        return false;
    }
    let mut j = n - 1;
    for i in 0..n {
        let (xi, yi) = pts[i];
        let (xj, yj) = pts[j];
        if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi + 1e-9) + xi) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn render_tactical_fallback_avatar(size: u32) -> RgbaImage {
    let sz = size.max(8) as usize;
    let s = sz as f32;
    let cx = s * 0.5;
    let cy = s * 0.5;
    let outer_half = s * 0.455;
    let outer_ch = outer_half * 0.36;
    let inner_half = s * 0.402;
    let inner_ch = inner_half * 0.36;

    let shoulders = [
        (cx - s * 0.35, cy + s * 0.44),
        (cx - s * 0.32, cy + s * 0.25),
        (cx - s * 0.19, cy + s * 0.145),
        (cx - s * 0.085, cy + s * 0.145),
        (cx, cy + s * 0.195),
        (cx + s * 0.085, cy + s * 0.145),
        (cx + s * 0.19, cy + s * 0.145),
        (cx + s * 0.32, cy + s * 0.25),
        (cx + s * 0.35, cy + s * 0.44),
    ];
    let helm = [
        (cx - s * 0.085, cy - s * 0.27),
        (cx + s * 0.085, cy - s * 0.27),
        (cx + s * 0.168, cy - s * 0.185),
        (cx + s * 0.168, cy - s * 0.025),
        (cx + s * 0.095, cy + s * 0.095),
        (cx, cy + s * 0.118),
        (cx - s * 0.095, cy + s * 0.095),
        (cx - s * 0.168, cy - s * 0.025),
        (cx - s * 0.168, cy - s * 0.185),
    ];
    let visor_shell = [
        (cx - s * 0.145, cy - s * 0.145),
        (cx - s * 0.035, cy - s * 0.122),
        (cx + s * 0.035, cy - s * 0.122),
        (cx + s * 0.145, cy - s * 0.145),
        (cx + s * 0.145, cy - s * 0.055),
        (cx + s * 0.045, cy - s * 0.032),
        (cx - s * 0.045, cy - s * 0.032),
        (cx - s * 0.145, cy - s * 0.055),
    ];
    let visor_core = [
        (cx - s * 0.126, cy - s * 0.122),
        (cx - s * 0.032, cy - s * 0.104),
        (cx + s * 0.032, cy - s * 0.104),
        (cx + s * 0.126, cy - s * 0.122),
        (cx + s * 0.120, cy - s * 0.072),
        (cx + s * 0.038, cy - s * 0.055),
        (cx - s * 0.038, cy - s * 0.055),
        (cx - s * 0.120, cy - s * 0.072),
    ];

    let mut out = vec![0u8; sz * sz * 4];
    for y in 0..sz {
        let py = y as f32 + 0.5;
        let dy = py - cy;
        for x in 0..sz {
            let px = x as f32 + 0.5;
            let dx = px - cx;
            let d_out = oct_sdf(dx, dy, outer_half, outer_ch);
            let d_in = oct_sdf(dx, dy, inner_half, inner_ch);

            let mut r = 0.0f32;
            let mut g = 0.0f32;
            let mut b = 0.0f32;
            let mut a = 0.0f32;

            // Outer rim glow
            if d_out > -1.0 && d_out < s * 0.045 {
                let g_a = (1.0 - (d_out / (s * 0.045)).clamp(0.0, 1.0)) * 0.25;
                r = 72.0;
                g = 184.0;
                b = 255.0;
                a = g_a;
            }

            // Outer octagon fill
            let out_cov = (0.7 - d_out).clamp(0.0, 1.0);
            if out_cov > 0.0 {
                let ty = ((py - (cy - outer_half)) / (2.0 * outer_half)).clamp(0.0, 1.0);
                let mut fr = if ty < 0.52 {
                    lerp_u8(37.0, 23.0, ty / 0.52)
                } else {
                    lerp_u8(23.0, 14.0, (ty - 0.52) / 0.48)
                };
                let mut fg = if ty < 0.52 {
                    lerp_u8(51.0, 33.0, ty / 0.52)
                } else {
                    lerp_u8(33.0, 21.0, (ty - 0.52) / 0.48)
                };
                let mut fb = if ty < 0.52 {
                    lerp_u8(68.0, 46.0, ty / 0.52)
                } else {
                    lerp_u8(46.0, 31.0, (ty - 0.52) / 0.48)
                };

                // Ambient glow inside octagon
                let ad = ((dx * dx + (dy + s * 0.14).powi(2)).sqrt() / (outer_half * 1.15)).clamp(0.0, 1.0);
                let aa = (1.0 - ad) * (42.0 / 255.0);
                fr = 96.0 * aa + fr * (1.0 - aa);
                fg = 178.0 * aa + fg * (1.0 - aa);
                fb = 245.0 * aa + fb * (1.0 - aa);

                if d_in <= 0.5 {
                    if point_in_poly(px, py, &shoulders) {
                        let k = ((py - (cy + s * 0.14)) / (s * 0.30)).clamp(0.0, 1.0);
                        fr = lerp_u8(220.0, 142.0, k);
                        fg = lerp_u8(232.0, 167.0, k);
                        fb = lerp_u8(245.0, 191.0, k);
                    }
                    if point_in_poly(px, py, &helm) {
                        let k = ((py - (cy - s * 0.27)) / (s * 0.39)).clamp(0.0, 1.0);
                        fr = lerp_u8(240.0, 179.0, k);
                        fg = lerp_u8(246.0, 200.0, k);
                        fb = lerp_u8(252.0, 222.0, k);
                    }
                    if point_in_poly(px, py, &visor_shell) {
                        fr = 16.0;
                        fg = 26.0;
                        fb = 38.0;
                    }
                    if point_in_poly(px, py, &visor_core) {
                        let k = ((px - (cx - s * 0.13)) / (s * 0.26)).clamp(0.0, 1.0);
                        let c_k = 1.0 - (k - 0.5).abs() * 2.0;
                        fr = lerp_u8(56.0, 168.0, c_k);
                        fg = lerp_u8(182.0, 236.0, c_k);
                        fb = 255.0;
                    }
                }

                // Metallic outer bevel & inner cyan accent ring
                let bevel_w = (s * 0.028).max(1.4);
                if (d_out + s * 0.012).abs() <= bevel_w * 0.5 {
                    let k = (((dx + outer_half) + (dy + outer_half)) / (4.0 * outer_half)).clamp(0.0, 1.0);
                    fr = lerp_u8(212.0, 48.0, k);
                    fg = lerp_u8(230.0, 67.0, k);
                    fb = lerp_u8(247.0, 87.0, k);
                }
                let ring_w = (s * 0.012).max(1.0);
                if (d_in - s * 0.004).abs() <= ring_w * 0.5 {
                    let ra = 200.0 / 255.0;
                    fr = 84.0 * ra + fr * (1.0 - ra);
                    fg = 194.0 * ra + fg * (1.0 - ra);
                    fb = 255.0 * ra + fb * (1.0 - ra);
                }

                r = fr * out_cov + r * (1.0 - out_cov);
                g = fg * out_cov + g * (1.0 - out_cov);
                b = fb * out_cov + b * (1.0 - out_cov);
                a = out_cov.max(a);
            }

            let di = (y * sz + x) * 4;
            out[di] = r.round().clamp(0.0, 255.0) as u8;
            out[di + 1] = g.round().clamp(0.0, 255.0) as u8;
            out[di + 2] = b.round().clamp(0.0, 255.0) as u8;
            out[di + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    RgbaImage {
        w: sz as u32,
        h: sz as u32,
        data: out,
    }
}

// ---------------------------------------------------------------------------
// Surface blitting & vector drawing helpers
// ---------------------------------------------------------------------------

/// Blit an opaque BGRA32 image onto `surf` with vertical offset `offset_y` (used for slide-up).
pub fn blit_bgra_offset(surf: &mut ShmSurface, img: &BgraImage, offset_y: i32) {
    let sw = surf.width() as usize;
    let sh = surf.height() as usize;
    let iw = img.w as usize;
    let ih = img.h as usize;
    if sw == 0 || sh == 0 || iw == 0 || ih == 0 {
        return;
    }
    let copy_w = sw.min(iw);
    let row_bytes = copy_w * 4;
    let dst = surf.pixels_mut();
    for sy in 0..ih {
        let dy = sy as i32 + offset_y;
        if dy < 0 || dy >= sh as i32 {
            continue;
        }
        let s_off = sy * iw * 4;
        let d_off = (dy as usize) * sw * 4;
        dst[d_off..d_off + row_bytes].copy_from_slice(&img.data[s_off..s_off + row_bytes]);
    }
}

/// Alpha-blend a straight RGBA8 image onto `surf` at `(dx, dy)` with global `opacity` (`0.0..=1.0`).
pub fn blit_rgba_alpha(surf: &mut ShmSurface, img: &RgbaImage, dx: i32, dy: i32, opacity: f32) {
    if opacity <= 0.001 {
        return;
    }
    let sw = surf.width() as i32;
    let sh = surf.height() as i32;
    let iw = img.w as i32;
    let ih = img.h as i32;
    let op = (opacity.clamp(0.0, 1.0) * 255.0).round() as u32;
    let stride = surf.width() as usize;
    let dst = surf.pixels_mut();
    for sy in 0..ih {
        let py = dy + sy;
        if py < 0 || py >= sh {
            continue;
        }
        let srow = (sy as usize) * (iw as usize) * 4;
        let drow = (py as usize) * stride * 4;
        for sx in 0..iw {
            let px = dx + sx;
            if px < 0 || px >= sw {
                continue;
            }
            let si = srow + (sx as usize) * 4;
            let a = (img.data[si + 3] as u32 * op + 127) / 255;
            if a == 0 {
                continue;
            }
            let di = drow + (px as usize) * 4;
            let inv = 255 - a;
            let r = img.data[si] as u32;
            let g = img.data[si + 1] as u32;
            let b = img.data[si + 2] as u32;
            dst[di] = ((b * a + dst[di] as u32 * inv + 127) / 255) as u8;
            dst[di + 1] = ((g * a + dst[di + 1] as u32 * inv + 127) / 255) as u8;
            dst[di + 2] = ((r * a + dst[di + 2] as u32 * inv + 127) / 255) as u8;
            dst[di + 3] = 255;
        }
    }
}

#[inline]
pub fn blend_pixel(surf: &mut ShmSurface, x: i32, y: i32, rgb: (u8, u8, u8), alpha: u8) {
    if alpha == 0 || x < 0 || y < 0 || x >= surf.width() as i32 || y >= surf.height() as i32 {
        return;
    }
    let idx = ((y as usize) * (surf.width() as usize) + (x as usize)) * 4;
    let dst = surf.pixels_mut();
    if alpha == 255 {
        dst[idx] = rgb.2;
        dst[idx + 1] = rgb.1;
        dst[idx + 2] = rgb.0;
        dst[idx + 3] = 255;
    } else {
        let a = alpha as u32;
        let inv = 255 - a;
        dst[idx] = ((rgb.2 as u32 * a + dst[idx] as u32 * inv + 127) / 255) as u8;
        dst[idx + 1] = ((rgb.1 as u32 * a + dst[idx + 1] as u32 * inv + 127) / 255) as u8;
        dst[idx + 2] = ((rgb.0 as u32 * a + dst[idx + 2] as u32 * inv + 127) / 255) as u8;
        dst[di_a(idx)] = 255;
    }
}

#[inline]
fn di_a(idx: usize) -> usize {
    idx + 3
}

/// Draw an anti-aliased filled circle centered at `(cx, cy)` with radius `rad`.
pub fn draw_circle_aa(surf: &mut ShmSurface, cx: f32, cy: f32, rad: f32, rgb: (u8, u8, u8), opacity: f32) {
    let x0 = (cx - rad - 1.0).floor() as i32;
    let x1 = (cx + rad + 1.0).ceil() as i32;
    let y0 = (cy - rad - 1.0).floor() as i32;
    let y1 = (cy + rad + 1.0).ceil() as i32;
    for py in y0..=y1 {
        let dy = (py as f32 + 0.5) - cy;
        for px in x0..=x1 {
            let dx = (px as f32 + 0.5) - cx;
            let cov = (rad + 0.5 - (dx * dx + dy * dy).sqrt()).clamp(0.0, 1.0);
            if cov > 0.0 {
                let a = (cov * opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
                blend_pixel(surf, px, py, rgb, a);
            }
        }
    }
}

/// Draw an anti-aliased line segment from `(x0, y0)` to `(x1, y1)` with stroke `width`.
#[allow(clippy::too_many_arguments)]
pub fn draw_line_aa(
    surf: &mut ShmSurface,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    width: f32,
    rgb: (u8, u8, u8),
    opacity: f32,
) {
    let half = (width * 0.5).max(0.5);
    let min_x = (x0.min(x1) - half - 1.0).floor() as i32;
    let max_x = (x0.max(x1) + half + 1.0).ceil() as i32;
    let min_y = (y0.min(y1) - half - 1.0).floor() as i32;
    let max_y = (y0.max(y1) + half + 1.0).ceil() as i32;
    let vx = x1 - x0;
    let vy = y1 - y0;
    let len2 = (vx * vx + vy * vy).max(1e-6);
    for py in min_y..=max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5;
            let t = (((fx - x0) * vx + (fy - y0) * vy) / len2).clamp(0.0, 1.0);
            let dx = fx - (x0 + t * vx);
            let dy = fy - (y0 + t * vy);
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (half + 0.5 - dist).clamp(0.0, 1.0);
            if cov > 0.0 {
                let a = (cov * opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
                blend_pixel(surf, px, py, rgb, a);
            }
        }
    }
}

/// Draw a stroked rectangle with alpha transparency.
#[allow(clippy::too_many_arguments)]
pub fn stroke_rect_alpha(
    surf: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    thickness: i32,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    let t = thickness.max(1);
    surf.blend_rect(x, y, w, t, rgb, alpha);
    surf.blend_rect(x, y + h - t, w, t, rgb, alpha);
    surf.blend_rect(x, y + t, t, (h - 2 * t).max(0), rgb, alpha);
    surf.blend_rect(x + w - t, y + t, t, (h - 2 * t).max(0), rgb, alpha);
}

// ---------------------------------------------------------------------------
// Exact Lock Screen Vector Glyphs (Ethernet, Power, Accessibility, Submit Arrow, Cursor)
// ---------------------------------------------------------------------------

/// Ethernet monitor glyph (`lockui.py:paint_network`), crossed with X when `net_up == false`.
pub fn draw_network_icon_col(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    s: f32,
    net_up: bool,
    col: Rgb,
    opacity: f32,
) {
    let t = s.round().max(1.0) as i32;
    let a = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    let rx = (cx - 9.0 * s).round() as i32;
    let ry = (cy - 8.0 * s).round() as i32;
    let rw = (18.0 * s).round() as i32;
    let rh = (12.0 * s).round() as i32;
    stroke_rect_alpha(surf, rx, ry, rw, rh, t, col, a);
    let stem_x = (cx - (t as f32) * 0.5).round() as i32;
    let stem_y = ry + rh;
    let stem_h = (4.0 * s).round().max(1.0) as i32;
    surf.blend_rect(stem_x, stem_y, t, stem_h, col, a);
    let base_x = (cx - 5.0 * s).round() as i32;
    let base_w = (10.0 * s).round().max(1.0) as i32;
    surf.blend_rect(base_x, stem_y + stem_h - t / 2, base_w, t, col, a);
    if !net_up {
        let qx = cx + 9.0 * s;
        let qy = cy + 7.0 * s;
        let w = (1.4 * s).round().max(1.0);
        draw_line_aa(surf, qx - 3.0 * s, qy - 3.0 * s, qx + 3.0 * s, qy + 3.0 * s, w, col, opacity);
        draw_line_aa(surf, qx - 3.0 * s, qy + 3.0 * s, qx + 3.0 * s, qy - 3.0 * s, w, col, opacity);
    }
}

#[allow(dead_code)]
pub fn draw_network_icon(surf: &mut ShmSurface, cx: f32, cy: f32, s: f32, net_up: bool, opacity: f32) {
    draw_network_icon_col(surf, cx, cy, s, net_up, (255, 255, 255), opacity);
}

/// Power button glyph (`lockui.py:paint_power`): 300° arc + top vertical stem.
pub fn draw_power_icon_col(surf: &mut ShmSurface, cx: f32, cy: f32, s: f32, col: Rgb, opacity: f32) {
    let w = (1.4 * s).round().max(1.2);
    let half = w * 0.5;
    let r = 8.0 * s;
    let ay = cy + 1.0 * s;
    let x0 = (cx - r - half - 1.0).floor() as i32;
    let x1 = (cx + r + half + 1.0).ceil() as i32;
    let y0 = (ay - r - half - 1.0).floor() as i32;
    let y1 = (ay + r + half + 1.0).ceil() as i32;
    // Gap at top +/- 30 degrees around -pi/2 (12 o'clock)
    let gap_half = 30.0f32.to_radians();
    for py in y0..=y1 {
        let dy = (py as f32 + 0.5) - ay;
        for px in x0..=x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let ring_cov = (half + 0.5 - (dist - r).abs()).clamp(0.0, 1.0);
            if ring_cov <= 0.0 {
                continue;
            }
            // Angle from 12 o'clock (0 = straight up)
            let ang_from_top = dx.atan2(-dy).abs();
            if ang_from_top >= gap_half {
                let a = (ring_cov * opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
                blend_pixel(surf, px, py, col, a);
            }
        }
    }
    draw_line_aa(surf, cx, cy - 10.0 * s, cx, cy - 1.0 * s, w, col, opacity);
}

#[allow(dead_code)]
pub fn draw_power_icon(surf: &mut ShmSurface, cx: f32, cy: f32, s: f32, opacity: f32) {
    draw_power_icon_col(surf, cx, cy, s, (255, 255, 255), opacity);
}

/// Accessibility / Ease of Access glyph: clean circular dial/ring with universal indicator mark.
pub fn draw_a11y_icon_col(surf: &mut ShmSurface, cx: f32, cy: f32, s: f32, col: Rgb, opacity: f32) {
    let w = (1.3 * s).round().max(1.2);
    let half = w * 0.5;
    let r = 8.5 * s;
    let x0 = (cx - r - half - 1.0).floor() as i32;
    let x1 = (cx + r + half + 1.0).ceil() as i32;
    let y0 = (cy - r - half - 1.0).floor() as i32;
    let y1 = (cy + r + half + 1.0).ceil() as i32;
    for py in y0..=y1 {
        let dy = (py as f32 + 0.5) - cy;
        for px in x0..=x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let ring_cov = (half + 0.5 - (dist - r).abs()).clamp(0.0, 1.0);
            if ring_cov > 0.0 {
                let a = (ring_cov * opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
                blend_pixel(surf, px, py, col, a);
            }
        }
    }
    // Universal figure inside circle (head + outstretched arms + torso + legs)
    draw_circle_aa(surf, cx, cy - 4.2 * s, 1.5 * s, col, opacity);
    draw_line_aa(surf, cx - 4.8 * s, cy - 1.2 * s, cx + 4.8 * s, cy - 1.2 * s, w, col, opacity);
    draw_line_aa(surf, cx, cy - 1.2 * s, cx, cy + 2.2 * s, w, col, opacity);
    draw_line_aa(surf, cx, cy + 2.0 * s, cx - 2.8 * s, cy + 5.8 * s, w, col, opacity);
    draw_line_aa(surf, cx, cy + 2.0 * s, cx + 2.8 * s, cy + 5.8 * s, w, col, opacity);
}

#[allow(dead_code)]
pub fn draw_a11y_icon(surf: &mut ShmSurface, cx: f32, cy: f32, s: f32, opacity: f32) {
    draw_a11y_icon_col(surf, cx, cy, s, (255, 255, 255), opacity);
}

/// Submit arrow (`lockui.py:paint_field`): crisp right arrow `→`.
pub fn draw_submit_arrow_col(surf: &mut ShmSurface, cx: f32, cy: f32, s: f32, col: Rgb, opacity: f32) {
    let w = (1.3 * s).round().max(1.2);
    draw_line_aa(surf, cx - 7.0 * s, cy, cx + 7.0 * s, cy, w, col, opacity);
    draw_line_aa(surf, cx + 1.0 * s, cy - 6.0 * s, cx + 7.0 * s, cy, w, col, opacity);
    draw_line_aa(surf, cx + 1.0 * s, cy + 6.0 * s, cx + 7.0 * s, cy, w, col, opacity);
}

#[allow(dead_code)]
pub fn draw_submit_arrow(surf: &mut ShmSurface, cx: f32, cy: f32, s: f32, opacity: f32) {
    draw_submit_arrow_col(surf, cx, cy, s, (255, 255, 255), opacity);
}

/// Software arrow cursor (`lockui.py:paint_cursor`): white arrow with black outline.
pub fn draw_software_cursor(surf: &mut ShmSurface, x: f32, y: f32, s: f32) {
    let raw = [
        (0.0, 0.0),
        (0.0, 16.0),
        (4.0, 12.0),
        (7.0, 18.5),
        (9.2, 17.5),
        (6.3, 11.2),
        (11.5, 11.2),
    ];
    let pts: Vec<(f32, f32)> = raw.iter().map(|&(px, py)| (x + px * s, y + py * s)).collect();
    let min_x = (x - 2.0 * s).floor() as i32;
    let max_x = (x + 14.0 * s).ceil() as i32;
    let min_y = (y - 2.0 * s).floor() as i32;
    let max_y = (y + 21.0 * s).ceil() as i32;
    for py in min_y..=max_y {
        let fy = py as f32 + 0.5;
        for px in min_x..=max_x {
            let fx = px as f32 + 0.5;
            if point_in_poly(fx, fy, &pts) {
                blend_pixel(surf, px, py, (255, 255, 255), 255);
            }
        }
    }
    let edge = s.max(1.0);
    for i in 0..pts.len() {
        let (x0, y0) = pts[i];
        let (x1, y1) = pts[(i + 1) % pts.len()];
        draw_line_aa(surf, x0, y0, x1, y1, edge, (0, 0, 0), 1.0);
    }
}
