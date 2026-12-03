//! Crisp 200% HiDPI Desktop icon resolution & rendering (1:1 parity with Python `view.py`):
//! - Resolves NFUA Explorer icon PNGs (`this_pc`, `home`, `trash_empty`/`trash_full`,
//!   `folder`, `file_<ext>`, `file_exe`, `file`) and `.desktop` `Icon=` via `IconLoader`.
//! - Renders translucent selection/hover/drop frames (`SEL_FILL`, `SELHOT_FILL`, `HOT_FILL`,
//!   `DIM_FILL`) with crisp 1-logical-px border and dotted keyboard focus outline.
//! - Renders the exact cyan `#00b7c3` 45°-beveled shortcut arrow badge on `.desktop` launchers
//!   and symlinks (`s = round(icon_size * 0.34 * scale)`).
//! - Renders 3-pass `rgba(0, 0, 0, 150)` soft drop shadows at `(1, 1)`, `(2, 2)`, `(0, 2)`
//!   device pixels matching Python `view.py` pixel-for-pixel!

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

static VIDEO_THUMB_GEN: AtomicU64 = AtomicU64::new(0);

pub fn video_thumb_generation() -> u64 {
    VIDEO_THUMB_GEN.load(Ordering::Relaxed)
}

use nfua_common_rs::config;
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};

// Exact colors from Python `view.py` (lines 131-135)
pub const SEL_FILL: ((u8, u8, u8), u8) = ((204, 232, 255), 77);
pub const SEL_EDGE: ((u8, u8, u8), u8) = ((153, 209, 255), 166);
pub const SELHOT_FILL: ((u8, u8, u8), u8) = ((204, 232, 255), 102);
pub const SELHOT_EDGE: ((u8, u8, u8), u8) = ((153, 209, 255), 204);
pub const HOT_FILL: ((u8, u8, u8), u8) = ((229, 243, 255), 38);
pub const HOT_EDGE: ((u8, u8, u8), u8) = ((229, 243, 255), 77);
pub const DIM_FILL: ((u8, u8, u8), u8) = ((217, 217, 217), 51);
pub const DIM_EDGE: ((u8, u8, u8), u8) = ((217, 217, 217), 102);
pub const BAND_FILL: ((u8, u8, u8), u8) = ((0, 120, 215), 102);
pub const BAND_EDGE: (u8, u8, u8) = (0, 120, 215);

/// Available discrete PNG sizes in NFUA Explorer's icon pack.
const PACK_SIZES: &[u32] = &[16, 20, 24, 32, 40, 48, 64, 96, 128, 192, 256];

/// Discover NFUA Explorer's icon directory cleanly (zero hardcoded personal paths).
pub fn discover_explorer_icons_dir() -> Option<PathBuf> {
    if let Ok(d) = env::var("NFUA_DESKTOP_EXPLORER") {
        let p = PathBuf::from(d).join("icons");
        if p.is_dir() {
            return Some(p);
        }
    }
    for cand in [
        paths::xdg_base(XdgKind::Data).join("nfua/explorer/icons"),
        PathBuf::from("/usr/share/nfua/explorer/icons"),
        PathBuf::from("/usr/local/share/nfua/explorer/icons"),
        PathBuf::from("/usr/share/nfua-explorer/icons"),
    ] {
        if cand.is_dir() {
            return Some(cand);
        }
    }
    if let Ok(exe) = env::current_exe() {
        for anc in exe.ancestors().take(5) {
            let p = anc.join("nfua-explorer").join("icons");
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    None
}

/// Read the Explorer's folder icon theme (`"classic"` or `"esports"`).
pub fn explorer_folder_style() -> String {
    let p = paths::app_dir(XdgKind::Config, "explorer")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Config).join("nfua").join("explorer"))
        .join("config.json");
    let raw = config::read(&p);
    let style = config::get_in(&raw, "folder_icons")
        .and_then(|v| v.as_str())
        .unwrap_or("classic");
    if style == "esports" {
        "esports".into()
    } else {
        "classic".into()
    }
}

/// Check if the local freedesktop Trash has any items (`~/.local/share/Trash/files`).
pub fn local_trash_has_items() -> bool {
    let dir = paths::xdg_base(XdgKind::Data).join("Trash").join("files");
    if let Ok(mut rd) = fs::read_dir(&dir) {
        return rd.next().is_some();
    }
    false
}

/// Pick the best PNG size >= `target_px` (or largest available) from `PACK_SIZES`.
fn best_pack_file(dir: &Path, stem: &str, target_px: u32) -> Option<PathBuf> {
    // Prefer exact or smallest >= target_px
    for &sz in PACK_SIZES {
        if sz >= target_px {
            let p = dir.join(format!("{stem}_{sz}.png"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    // Fall back to largest smaller size
    for &sz in PACK_SIZES.iter().rev() {
        if sz < target_px {
            let p = dir.join(format!("{stem}_{sz}.png"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// Resolve a named NFUA Explorer icon (`this_pc`, `home`, `folder`, `trash_empty`, `trash_full`,
/// `file_txt`, `file_exe`, `file`, etc.) to an absolute PNG path when available.
pub fn resolve_explorer_pack_icon(
    explorer_icons: Option<&Path>,
    folder_style: &str,
    stem: &str,
    target_px: u32,
) -> Option<PathBuf> {
    let root = explorer_icons?;
    if matches!(stem, "folder" | "home" | "folder_open" | "folder_media" | "zip_folder") {
        let fdir = root.join("folders").join(folder_style);
        if let Some(p) = best_pack_file(&fdir, stem, target_px) {
            return Some(p);
        }
        let classic = root.join("folders").join("classic");
        if let Some(p) = best_pack_file(&classic, stem, target_px) {
            return Some(p);
        }
    }
    best_pack_file(root, stem, target_px)
}

/// Map a file extension to the matching NFUA Explorer pack icon stem (`file_<ext>`).
pub fn file_pack_stem(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "txt" | "text" => "file_txt",
        "md" | "markdown" => "file_md",
        "pdf" => "file_pdf",
        "mp3" | "wav" | "flac" | "ogg" | "opus" | "m4a" | "aac" | "wma" | "aiff" | "mid" => {
            "qa_music"
        }
        "rs" => "file_rs",
        "py" | "pyw" => "file_py",
        "js" | "mjs" | "cjs" => "file_js",
        "ts" | "tsx" => "file_ts",
        "json" => "file_json",
        "html" | "htm" => "file_html",
        "css" | "scss" => "file_css",
        "xml" => "file_xml",
        "yaml" | "yml" => "file_yaml",
        "toml" | "cfg" | "conf" => "file_cfg",
        "ini" => "file_ini",
        "log" => "file_log",
        "sh" | "bash" | "zsh" => "file_sh",
        "c" => "file_c",
        "h" | "hpp" => "file_h",
        "cpp" | "cc" | "cxx" => "file_cpp",
        "cs" => "file_cs",
        "go" => "file_go",
        "java" => "file_java",
        "jar" => "file_jar",
        "php" => "file_php",
        "sql" => "file_sql",
        "db" | "sqlite" | "sqlite3" => "file_db",
        "csv" => "file_csv",
        "doc" | "docx" | "odt" | "rtf" => "file_word",
        "xls" | "xlsx" | "ods" => "file_excel",
        "ppt" | "pptx" | "odp" => "file_ppt",
        "7z" => "file_7z",
        "rar" => "file_rar",
        "tar" | "gz" | "xz" | "bz2" | "zst" | "tgz" => "file_tar",
        "zip" => "zip_folder",
        "iso" | "img" => "disc_image",
        "exe" | "appimage" => "file_exe",
        "msi" => "file_msi",
        "bat" | "cmd" => "file_bat",
        "ps1" => "file_ps1",
        "dll" | "so" => "file_dll",
        "apk" => "file_apk",
        "deb" | "rpm" => "file_app",
        "psd" => "file_psd",
        "ttf" | "otf" | "woff" | "woff2" => "file_font",
        "epub" => "file_epub",
        "djvu" => "file_djvu",
        "srt" | "ass" | "vtt" => "file_sub",
        "torrent" => "file_torrent",
        "lnk" => "file_lnk",
        _ => "file",
    }
}

/// Blit an `IconPixmap` onto `surface` centered inside `(x, y, box_sz, box_sz)` with optional opacity (0..=255).
pub fn blit_icon_centered_alpha(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    box_sz: i32,
    icon: &IconPixmap,
    opacity: u8,
) {
    if opacity == 0 || icon.w == 0 || icon.h == 0 {
        return;
    }
    let dx0 = x + (box_sz - icon.w as i32) / 2;
    let dy0 = y + (box_sz - icon.h as i32) / 2;
    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let dst = surface.pixels_mut();
    let stride = bw as usize;

    for sy in 0..icon.h as i32 {
        let py = dy0 + sy;
        if py < 0 || py >= bh {
            continue;
        }
        let srow = (sy as usize) * (icon.w as usize);
        let drow = (py as usize) * stride;
        for sx in 0..icon.w as i32 {
            let px = dx0 + sx;
            if px < 0 || px >= bw {
                continue;
            }
            let soff = (srow + sx as usize) * 4;
            let raw_a = icon.rgba[soff + 3] as u32;
            if raw_a == 0 {
                continue;
            }
            let a = if opacity == 255 {
                raw_a
            } else {
                (raw_a * opacity as u32 + 127) / 255
            };
            if a == 0 {
                continue;
            }
            let r = icon.rgba[soff] as u32;
            let g = icon.rgba[soff + 1] as u32;
            let b = icon.rgba[soff + 2] as u32;
            let doff = (drow + px as usize) * 4;
            if a >= 255 {
                dst[doff] = b as u8;
                dst[doff + 1] = g as u8;
                dst[doff + 2] = r as u8;
                dst[doff + 3] = 255;
            } else {
                let inv = 255 - a;
                dst[doff] = ((b * a + dst[doff] as u32 * inv + 127) / 255) as u8;
                dst[doff + 1] = ((g * a + dst[doff + 1] as u32 * inv + 127) / 255) as u8;
                dst[doff + 2] = ((r * a + dst[doff + 2] as u32 * inv + 127) / 255) as u8;
                dst[doff + 3] = 255;
            }
        }
    }
}

/// Alpha-blended crisp border stroke (`thickness` pixels) matching Qt `drawRect` with alpha `QPen`.
/// [`ShmSurface::blend_rect`] with the same result, written so the compiler can vectorize it: selection
/// frames and the rubber band cover many pixels per frame.
pub fn blend_fill(surface: &mut ShmSurface, x: i32, y: i32, w: i32, h: i32, rgb: (u8, u8, u8), alpha: u8) {
    let (sw, sh) = (surface.width() as i32, surface.height() as i32);
    let (x0, y0, x1, y1) = (x.clamp(0, sw), y.clamp(0, sh), (x + w).clamp(0, sw), (y + h).clamp(0, sh));
    if alpha == 0 || x0 >= x1 || y0 >= y1 {
        return;
    }
    // `255 * 255 + 127` still fits.
    let (a, inv) = (u16::from(alpha), u16::from(255 - alpha));
    let src = [u16::from(rgb.2) * a + 127, u16::from(rgb.1) * a + 127, u16::from(rgb.0) * a + 127, 255 * a + 127];
    let stride = sw as usize * 4;
    let rows = surface.pixels_mut().chunks_exact_mut(stride);
    for row in rows.skip(y0 as usize).take((y1 - y0) as usize) {
        for px in row[x0 as usize * 4..x1 as usize * 4].chunks_exact_mut(4) {
            // The fourth byte stays 255: every surface here is opaque.
            for (d, s) in px.iter_mut().zip(src) {
                *d = ((s + u16::from(*d) * inv) / 255) as u8;
            }
        }
    }
}

pub fn blend_stroke_rect(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    thickness: i32,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    let t = thickness.max(1);
    if w <= 0 || h <= 0 || alpha == 0 {
        return;
    }
    surface.blend_rect(x, y, w, t, rgb, alpha);
    if h > t {
        surface.blend_rect(x, y + h - t, w, t, rgb, alpha);
    }
    let mid_h = (h - 2 * t).max(0);
    if mid_h > 0 {
        surface.blend_rect(x, y + t, t, mid_h, rgb, alpha);
        if w > t {
            surface.blend_rect(x + w - t, y + t, t, mid_h, rgb, alpha);
        }
    }
}

/// Dotted focus border (`rgba(255, 255, 255, 220)`) for keyboard-focused icon cell.
pub fn draw_dotted_focus_rect(
    surface: &mut ShmSurface,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    scale: f32,
) {
    let t = scale.round().max(1.0) as i32;
    let step = (t * 2).max(2);
    let col = (255, 255, 255);
    let alpha = 220;
    let mut px = x;
    while px < x + w {
        let dw = t.min(x + w - px);
        surface.blend_rect(px, y, dw, t, col, alpha);
        surface.blend_rect(px, y + h - t, dw, t, col, alpha);
        px += step;
    }
    let mut py = y + step;
    while py < y + h - t {
        let dh = t.min(y + h - t - py);
        surface.blend_rect(x, py, t, dh, col, alpha);
        surface.blend_rect(x + w - t, py, t, dh, col, alpha);
        py += step;
    }
}

/// Draw the exact NFUA shortcut badge (1:1 with `view.py::_draw_arrow`):
/// cyan `#00b7c3` tile with top-left corner cut at 45° and crisp white up-right arrow
/// placed at the bottom-right corner of the icon box `(ix, iy, isz, isz)`.
pub fn draw_shortcut_arrow(
    surface: &mut ShmSurface,
    ix: i32,
    iy: i32,
    isz: i32,
    opacity: u8,
) {
    let s = ((isz as f32) * 0.34).round().max(9.0) as i32;
    let x0 = ix + isz - s;
    let y0 = iy + isz - s;
    let cut = ((s as f32) * 0.30).round().max(2.0) as i32;

    let bw = surface.width() as i32;
    let bh = surface.height() as i32;
    let dst = surface.pixels_mut();
    let stride = bw as usize;

    let blend_px = |dst: &mut [u8], px: i32, py: i32, rgb: (u8, u8, u8), a_in: u8| {
        if px < 0 || py < 0 || px >= bw || py >= bh {
            return;
        }
        let a = if opacity == 255 {
            a_in as u32
        } else {
            (a_in as u32 * opacity as u32 + 127) / 255
        };
        if a == 0 {
            return;
        }
        let off = ((py as usize) * stride + px as usize) * 4;
        if a >= 255 {
            dst[off] = rgb.2;
            dst[off + 1] = rgb.1;
            dst[off + 2] = rgb.0;
            dst[off + 3] = 255;
        } else {
            let inv = 255 - a;
            dst[off] = ((rgb.2 as u32 * a + dst[off] as u32 * inv + 127) / 255) as u8;
            dst[off + 1] = ((rgb.1 as u32 * a + dst[off + 1] as u32 * inv + 127) / 255) as u8;
            dst[off + 2] = ((rgb.0 as u32 * a + dst[off + 2] as u32 * inv + 127) / 255) as u8;
            dst[off + 3] = 255;
        }
    };

    const CYAN: (u8, u8, u8) = (0x00, 0xb7, 0xc3);
    const WHITE: (u8, u8, u8) = (255, 255, 255);

    // 1. Cyan tile with 45-degree beveled top-left corner (`lx + ly >= cut`)
    for ly in 0..s {
        for lx in 0..s {
            let sum = lx + ly;
            if sum > cut {
                blend_px(dst, x0 + lx, y0 + ly, CYAN, 255);
            } else if sum == cut {
                blend_px(dst, x0 + lx, y0 + ly, CYAN, 180);
            }
        }
    }

    // 2. Crisp white diagonal shaft from (0.28*s, 0.74*s) to (0.66*s, 0.36*s)
    let sf = s as f32;
    let ax = sf * 0.28;
    let ay = sf * 0.74;
    let bx = sf * 0.66;
    let by = sf * 0.36;
    let half_w = (sf * 0.14).max(1.5) * 0.5;
    let abx = bx - ax;
    let aby = by - ay;
    let ab_len2 = abx * abx + aby * aby;

    // 3. White triangular arrowhead: (0.40, 0.26) -> (0.76, 0.26) -> (0.76, 0.62)
    let hx0 = sf * 0.40;
    let hx1 = sf * 0.76;
    let hy0 = sf * 0.26;
    let hy1 = sf * 0.62;

    for ly in 0..s {
        for lx in 0..s {
            let fx = lx as f32 + 0.5;
            let fy = ly as f32 + 0.5;
            // Inside upper-right triangle: fx <= hx1 && fy >= hy0 && (fx - hx0) >= (fy - hy0)
            let in_head = fx >= hx0 - 0.35
                && fx <= hx1 + 0.35
                && fy >= hy0 - 0.35
                && fy <= hy1 + 0.35
                && (fx - hx0) >= (fy - hy0) - 0.35;
            if in_head {
                blend_px(dst, x0 + lx, y0 + ly, WHITE, 255);
                continue;
            }
            if ab_len2 > 0.0 {
                let t = (((fx - ax) * abx + (fy - ay) * aby) / ab_len2).clamp(0.0, 1.0);
                let px = ax + t * abx;
                let py = ay + t * aby;
                let dist = ((fx - px) * (fx - px) + (fy - py) * (fy - py)).sqrt();
                if dist <= half_w {
                    blend_px(dst, x0 + lx, y0 + ly, WHITE, 255);
                } else if dist < half_w + 0.85 {
                    let aa = ((1.0 - (dist - half_w) / 0.85) * 255.0).round() as u8;
                    blend_px(dst, x0 + lx, y0 + ly, WHITE, aa);
                }
            }
        }
    }
}

/// Reusable scratch mask buffer for alpha-blended 3-pass soft drop shadows + ghost text!
pub struct LabelRasterScratch {
    buf: Vec<u8>,
    /// `(x, y, coverage)` of the inked pixels of the current line.
    ink: Vec<(i32, i32, u8)>,
}

impl LabelRasterScratch {
    pub fn new() -> Self {
        Self { buf: Vec::new(), ink: Vec::new() }
    }

    /// Draw a centered label line with exact Python `view.py` 3-pass `rgba(0,0,0,150)` drop shadow
    /// at device pixel offsets `(1, 1)`, `(2, 2)`, `(0, 2)` and white (or faded ghost) foreground!
    #[allow(clippy::too_many_arguments)]
    pub fn draw_shadowed_line(
        &mut self,
        surface: &mut ShmSurface,
        eng: &mut TextEngine,
        origin_x: i32,
        baseline_y: i32,
        max_clip_x: i32,
        text: &str,
        logical_px: f32,
        scale: f32,
        shadow: bool,
        fg_rgb: (u8, u8, u8),
        fg_alpha: u8,
    ) {
        if text.is_empty() {
            return;
        }
        let layout = eng.layout_line(text, logical_px, scale, FontRole::UiRegular);
        let pad = 4i32;
        let sw = (layout.width_phys + pad * 2).max(1) as u32;
        let asc = layout.ascent_phys.max(1);
        let desc = layout.descent_phys.max(1);
        let sh = (asc + desc + pad * 2).max(1) as u32;
        let need = (sw as usize) * (sh as usize) * 4;
        if self.buf.len() < need {
            self.buf.resize(need, 0);
        }
        let scratch = &mut self.buf[..need];
        scratch.fill(0);

        // Rasterize white text onto black scratch -> channel 0 (blue) is exact 0..=255 glyph alpha!
        eng.draw_line_bgra(
            scratch,
            sw,
            sh,
            pad,
            pad + asc,
            sw as i32,
            text,
            logical_px,
            scale,
            FontRole::UiRegular,
            (255, 255, 255),
        );

        let bw = surface.width() as i32;
        let bh = surface.height() as i32;
        let clip_x = max_clip_x.min(bw);
        let dst = surface.pixels_mut();
        let dstride = bw as usize;
        let base_dx = origin_x - pad;
        let base_dy = baseline_y - (pad + asc);

        // Most of the box is empty: find the ink once, then paint only that in every pass.
        self.ink.clear();
        for (sy, row) in scratch.chunks_exact(sw as usize * 4).enumerate() {
            for (sx, px) in row.chunks_exact(4).enumerate() {
                if px[0] != 0 {
                    self.ink.push((sx as i32, sy as i32, px[0]));
                }
            }
        }
        let ink = &self.ink;
        let blit_pass = |dst: &mut [u8], ox: i32, oy: i32, col: (u8, u8, u8), alpha_mul: u32| {
            let dx0 = base_dx + ox;
            let dy0 = base_dy + oy;
            for &(sx, sy, mask) in ink {
                let (px, py) = (dx0 + sx, dy0 + sy);
                if px < 0 || px >= clip_x || py < 0 || py >= bh {
                    continue;
                }
                let a = (u32::from(mask) * alpha_mul + 127) / 255;
                if a == 0 {
                    continue;
                }
                let doff = (py as usize * dstride + px as usize) * 4;
                if a >= 255 {
                    dst[doff] = col.2;
                    dst[doff + 1] = col.1;
                    dst[doff + 2] = col.0;
                    dst[doff + 3] = 255;
                } else {
                    let inv = 255 - a;
                    dst[doff] = ((col.2 as u32 * a + dst[doff] as u32 * inv + 127) / 255) as u8;
                    dst[doff + 1] =
                        ((col.1 as u32 * a + dst[doff + 1] as u32 * inv + 127) / 255) as u8;
                    dst[doff + 2] =
                        ((col.0 as u32 * a + dst[doff + 2] as u32 * inv + 127) / 255) as u8;
                    dst[doff + 3] = 255;
                }
            }
        };

        if shadow {
            for (ox, oy) in [(1, 1), (2, 2), (0, 2)] {
                blit_pass(dst, ox, oy, (0, 0, 0), 150);
            }
        }
        blit_pass(dst, 0, 0, fg_rgb, fg_alpha as u32);
    }
}

/// Resolve and load an icon into `IconLoader` (Explorer PNG pack first for built-ins/files/folders,
/// `.desktop` `Icon=` via `IconLoader` first for launchers, then fallback pack).
pub fn load_desktop_icon<'a>(
    icons: &'a mut IconLoader,
    explorer_icons: Option<&Path>,
    folder_style: &str,
    trash_full: bool,
    thumbnails: bool,
    is_special: Option<&str>,
    is_dir: bool,
    launcher_icon: Option<&str>,
    launcher_is_link: bool,
    path: Option<&Path>,
    target_px: u32,
) -> Option<&'a IconPixmap> {
    if let Some(sp) = is_special {
        let stem = match sp {
            "::pc" => "this_pc",
            "::home" => "home",
            "::trash" => if trash_full { "trash_full" } else { "trash_empty" },
            "::network" => "network",
            "::control_panel" => "control_panel",
            _ => "folder",
        };
        if let Some(pack_p) = resolve_explorer_pack_icon(explorer_icons, folder_style, stem, target_px) {
            if let Some(s) = pack_p.to_str() {
                if icons.load(s, target_px).is_some() {
                    return icons.load(s, target_px);
                }
            }
        }
        let fallback = match sp {
            "::pc" => "nfua-explorer-this-pc",
            "::home" => "user-home",
            "::trash" => if trash_full { "user-trash-full" } else { "user-trash" },
            "::network" => "network-workgroup",
            "::control_panel" => "nfua-settings-control",
            _ => "folder",
        };
        return icons.load(fallback, target_px);
    }

    if let Some(lic) = launcher_icon {
        if !lic.is_empty() && icons.load(lic, target_px).is_some() {
            return icons.load(lic, target_px);
        }
        // Try stripping extension if theme icon had one
        if let Some((stem, _)) = lic.rsplit_once('.') {
            if !stem.is_empty() && !lic.starts_with('/') && icons.load(stem, target_px).is_some() {
                return icons.load(stem, target_px);
            }
        }
        let fb_stem = if launcher_is_link { "file" } else { "file_exe" };
        if let Some(pack_p) = resolve_explorer_pack_icon(explorer_icons, folder_style, fb_stem, target_px) {
            if let Some(s) = pack_p.to_str() {
                return icons.load(s, target_px);
            }
        }
        return None;
    }

    if is_dir {
        if let Some(pack_p) = resolve_explorer_pack_icon(explorer_icons, folder_style, "folder", target_px) {
            if let Some(s) = pack_p.to_str() {
                return icons.load(s, target_px);
            }
        }
        return icons.load("folder", target_px);
    }

fn thumb_cache_path(path: &Path, target_px: u32) -> PathBuf {
    let mtime = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut h: u64 = 0xcbf29ce484222325;
    for b in path.to_string_lossy().as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let dir = paths::xdg_base(XdgKind::Cache)
        .join("nfua")
        .join("desktop")
        .join("thumbs");
    let _ = fs::create_dir_all(&dir);
    dir.join(format!("{h:016x}_{mtime}_{target_px}.png"))
}

fn write_rgba_png(out_path: &Path, w: u32, h: u32, rgba: &[u8]) -> bool {
    let tmp = out_path.with_extension("png.tmp");
    let Ok(f) = fs::File::create(&tmp) else {
        return false;
    };
    let bw = std::io::BufWriter::new(f);
    let mut enc = png::Encoder::new(bw, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let Ok(mut writer) = enc.write_header() else {
        let _ = fs::remove_file(&tmp);
        return false;
    };
    if writer.write_image_data(rgba).is_err() {
        let _ = fs::remove_file(&tmp);
        return false;
    }
    drop(writer);
    fs::rename(&tmp, out_path).is_ok()
}

fn ensure_video_thumb_async(path: &Path, out_path: PathBuf, target_px: u32) {
    static IN_FLIGHT: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let set = IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut guard) = set.lock() {
        if !guard.insert(out_path.clone()) {
            return;
        }
    }
    let src = path.to_path_buf();
    let sz = target_px.clamp(64, 256);
    let _ = std::thread::spawn(move || {
        let tmp = out_path.with_extension("png.tmp");
        let ok = Command::new("ffmpegthumbnailer")
            .args([
                "-i",
                &src.to_string_lossy(),
                "-o",
                &tmp.to_string_lossy(),
                "-s",
                &sz.to_string(),
                "-q",
                "8",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success() && tmp.is_file())
            .unwrap_or(false);
        let ok = if ok {
            true
        } else {
            let run_ffmpeg = |seek: &str| {
                Command::new("ffmpeg")
                    .args([
                        "-y",
                        "-loglevel",
                        "error",
                        "-ss",
                        seek,
                        "-i",
                        &src.to_string_lossy(),
                        "-frames:v",
                        "1",
                        "-vf",
                        &format!("scale='min({sz},iw)':'min({sz},ih)':force_original_aspect_ratio=decrease"),
                        "-f",
                        "image2",
                        "-vcodec",
                        "png",
                        &tmp.to_string_lossy(),
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success() && tmp.is_file() && fs::metadata(&tmp).map(|m| m.len() > 0).unwrap_or(false))
                    .unwrap_or(false)
            };
            run_ffmpeg("00:00:01") || run_ffmpeg("00:00:00")
        };
        if ok {
            let _ = fs::rename(&tmp, &out_path);
            VIDEO_THUMB_GEN.fetch_add(1, Ordering::Relaxed);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    });
}

    if let Some(p) = path {
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if thumbnails {
            if matches!(ext.as_str(), "png" | "svg") {
                if let Some(s) = p.to_str() {
                    if icons.load(s, target_px).is_some() {
                        return icons.load(s, target_px);
                    }
                }
            } else if matches!(
                ext.as_str(),
                "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "tif" | "tiff"
            ) {
                let cache_p = thumb_cache_path(p, target_px);
                if !cache_p.is_file() {
                    if let Some((tw, th, rgba)) =
                        crate::wallpaper::decode_thumbnail_rgba(p, target_px)
                    {
                        let _ = write_rgba_png(&cache_p, tw, th, &rgba);
                    }
                }
                if cache_p.is_file() {
                    if let Some(s) = cache_p.to_str() {
                        if icons.load(s, target_px).is_some() {
                            return icons.load(s, target_px);
                        }
                    }
                }
            } else if matches!(
                ext.as_str(),
                "mp4" | "mov" | "mkv" | "webm" | "avi" | "m4v" | "flv" | "wmv" | "mpeg" | "mpg"
            ) {
                let cache_p = thumb_cache_path(p, target_px);
                if cache_p.is_file() {
                    if let Some(s) = cache_p.to_str() {
                        if icons.load(s, target_px).is_some() {
                            return icons.load(s, target_px);
                        }
                    }
                } else {
                    ensure_video_thumb_async(p, cache_p, target_px);
                }
            }
        }
        let stem = file_pack_stem(p);
        if stem == "file" {
            let media_theme = match ext.as_str() {
                "mp4" | "mov" | "mkv" | "webm" | "avi" | "m4v" | "flv" | "wmv" | "mpeg" | "mpg" => {
                    Some("video-x-generic")
                }
                "jpg" | "jpeg" | "png" | "webp" | "bmp" | "gif" | "svg" | "tif" | "tiff" | "ico" => {
                    Some("image-x-generic")
                }
                "mp3" | "wav" | "flac" | "ogg" | "opus" | "m4a" | "aac" | "wma" => {
                    Some("audio-x-generic")
                }
                _ => None,
            };
            if let Some(mt) = media_theme {
                if icons.load(mt, target_px).is_some() {
                    return icons.load(mt, target_px);
                }
            }
        }
        if let Some(pack_p) = resolve_explorer_pack_icon(explorer_icons, folder_style, stem, target_px) {
            if let Some(s) = pack_p.to_str() {
                return icons.load(s, target_px);
            }
        }
    }
    icons.load("text-x-generic", target_px)
}

/// Pure-Rust vector fallback glyph (only used when neither Explorer pack nor XDG icons exist).
pub fn draw_fallback_glyph(
    surface: &mut ShmSurface,
    is_special: Option<&str>,
    is_dir: bool,
    is_launcher: bool,
    x: i32,
    y: i32,
    sz: i32,
) {
    let p = |frac: f32| ((sz as f32) * frac).round() as i32;
    if is_special == Some("::pc") {
        surface.fill_rect(x + p(0.08), y + p(0.12), p(0.84), p(0.58), (38, 44, 54));
        surface.stroke_rect(x + p(0.08), y + p(0.12), p(0.84), p(0.58), (sz / 24).max(2), (160, 178, 198));
        surface.fill_rect(x + p(0.14), y + p(0.18), p(0.72), p(0.46), (24, 128, 218));
        surface.fill_rect(x + p(0.42), y + p(0.70), p(0.16), p(0.12), (140, 152, 168));
        surface.fill_rect(x + p(0.28), y + p(0.82), p(0.44), p(0.08), (168, 180, 196));
    } else if is_special == Some("::trash") {
        surface.fill_rect(x + p(0.18), y + p(0.16), p(0.64), p(0.10), (176, 186, 198));
        surface.fill_rect(x + p(0.38), y + p(0.08), p(0.24), p(0.08), (150, 162, 174));
        surface.fill_rect(x + p(0.22), y + p(0.28), p(0.56), p(0.60), (206, 214, 224));
        surface.stroke_rect(x + p(0.22), y + p(0.28), p(0.56), p(0.60), (sz / 28).max(1), (124, 134, 146));
    } else if is_special == Some("::network") {
        surface.fill_rect(x + p(0.18), y + p(0.14), p(0.64), p(0.46), (24, 128, 218));
        surface.stroke_rect(x + p(0.18), y + p(0.14), p(0.64), p(0.46), (sz / 24).max(2), (160, 198, 232));
        surface.fill_rect(x + p(0.46), y + p(0.60), p(0.08), p(0.18), (160, 178, 198));
        surface.fill_rect(x + p(0.14), y + p(0.76), p(0.72), p(0.08), (160, 178, 198));
    } else if is_special == Some("::control_panel") {
        surface.fill_rect(x + p(0.10), y + p(0.16), p(0.80), p(0.68), (52, 64, 78));
        surface.stroke_rect(x + p(0.10), y + p(0.16), p(0.80), p(0.68), (sz / 24).max(2), (160, 178, 198));
        surface.fill_rect(x + p(0.20), y + p(0.32), p(0.60), p(0.08), (24, 148, 238));
        surface.fill_rect(x + p(0.20), y + p(0.54), p(0.60), p(0.08), (210, 220, 230));
    } else if is_special == Some("::home") || is_dir {
        surface.fill_rect(x + p(0.08), y + p(0.18), p(0.36), p(0.14), (214, 162, 36));
        surface.fill_rect(x + p(0.08), y + p(0.28), p(0.84), p(0.56), (244, 198, 72));
        surface.stroke_rect(x + p(0.08), y + p(0.28), p(0.84), p(0.56), (sz / 32).max(1), (186, 136, 20));
    } else if is_launcher {
        surface.fill_rect(x + p(0.12), y + p(0.12), p(0.76), p(0.76), (0, 120, 215));
        surface.stroke_rect(x + p(0.12), y + p(0.12), p(0.76), p(0.76), (sz / 24).max(2), (108, 192, 255));
        surface.fill_rect(x + p(0.32), y + p(0.32), p(0.36), p(0.36), (255, 255, 255));
    } else {
        surface.fill_rect(x + p(0.18), y + p(0.10), p(0.64), p(0.80), (242, 245, 248));
        surface.stroke_rect(x + p(0.18), y + p(0.10), p(0.64), p(0.80), (sz / 28).max(1), (140, 150, 162));
    }
}
