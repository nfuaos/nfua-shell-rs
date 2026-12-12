//! Crisp 200% HiDPI icons, monochrome system glyphs, SNI pixmap caching,
//! and anti-aliased vector UI primitives (toggle pills, chevrons, window icon).

use nfua_common_rs::assets;
use nfua_common_rs::icon_loader::{IconLoader, IconPixmap};
use nfua_common_rs::paths::{self, XdgKind};
use nfua_common_rs::shm_surface::ShmSurface;
use std::fs;
use std::path::{Path, PathBuf};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, PropMode, Window};
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

/// Return the icon cache directory (`$XDG_CACHE_HOME/nfua/tray/icons`).
pub fn icon_cache_dir() -> PathBuf {
    paths::cache_dir("tray")
        .unwrap_or_else(|_| paths::xdg_base(XdgKind::Cache).join("nfua").join("tray"))
        .join("icons")
}

/// Sanitize a tray item ID for use as a cached PNG filename (exact match with `app.py:_safe`).
pub fn safe_filename(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(80)
        .collect();
    if cleaned.is_empty() {
        "_".to_string()
    } else {
        cleaned
    }
}

/// Map legacy icon names and NFUA slot ids to canonical slot identifiers (`app.py:SYSTEM_SLOTS`).
pub fn canonical_system_slot(name: &str) -> Option<&'static str> {
    match name {
        "symbol.ethernet" | "network-wired" => Some("symbol.ethernet"),
        "symbol.volume-3" | "audio-volume-high" => Some("symbol.volume-3"),
        "symbol.keyboard" | "input-keyboard" => Some("symbol.keyboard"),
        "symbol.date-time" | "preferences-system-time" => Some("symbol.date-time"),
        "symbol.brightness" | "weather-clear" => Some("symbol.brightness"),
        "symbol.battery" | "battery-full" => Some("symbol.battery"),
        "nfua:actioncenter" | "preferences-desktop-notification" => Some("nfua:actioncenter"),
        _ => None,
    }
}

/// Recolour a monochrome `IconPixmap` preserving its alpha channel.
pub fn tint_pixmap(src: &IconPixmap, rgb: (u8, u8, u8)) -> IconPixmap {
    let mut out = src.rgba.clone();
    for px in out.as_chunks_mut::<4>().0 {
        px[0] = rgb.0;
        px[1] = rgb.1;
        px[2] = rgb.2;
    }
    IconPixmap {
        w: src.w,
        h: src.h,
        rgba: out,
    }
}

/// Save a straight RGBA8 `IconPixmap` to disk as a valid uncompressed PNG (zero extra crates).
pub fn save_rgba_png(path: &Path, pm: &IconPixmap) -> std::io::Result<()> {
    if pm.w == 0 || pm.h == 0 || pm.rgba.len() < (pm.w as usize) * (pm.h as usize) * 4 {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    // Build raw filtered scanlines (filter byte 0 = None per row).
    let row_bytes = (pm.w as usize) * 4;
    let mut raw = Vec::with_capacity((row_bytes + 1) * pm.h as usize);
    for y in 0..pm.h as usize {
        raw.push(0u8);
        let start = y * row_bytes;
        raw.extend_from_slice(&pm.rgba[start..start + row_bytes]);
    }

    // Wrap raw bytes in a valid zlib stream using uncompressed DEFLATE store blocks.
    let mut zlib = Vec::with_capacity(raw.len() + 64);
    zlib.push(0x78); // CMF: deflate, 32K window
    zlib.push(0x01); // FLG: no preset dict, FCHECK
    let mut pos = 0usize;
    while pos < raw.len() {
        let take = (raw.len() - pos).min(65535);
        let is_final = if pos + take >= raw.len() { 1u8 } else { 0u8 };
        zlib.push(is_final);
        let len = take as u16;
        let nlen = !len;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&nlen.to_le_bytes());
        zlib.extend_from_slice(&raw[pos..pos + take]);
        pos += take;
    }
    if raw.is_empty() {
        zlib.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    let adler = adler32(&raw);
    zlib.extend_from_slice(&adler.to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 128);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&pm.w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&pm.h.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // RGBA
    write_png_chunk(&mut png, *b"IHDR", &ihdr);
    write_png_chunk(&mut png, *b"IDAT", &zlib);
    write_png_chunk(&mut png, *b"IEND", &[]);

    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, &png)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn write_png_chunk(out: &mut Vec<u8>, tag: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(&tag);
    out.extend_from_slice(data);
    let c = crc32(&out[crc_start..]);
    out.extend_from_slice(&c.to_be_bytes());
}

// ---------------------------------------------------------------------------
// Crisp anti-aliased 2D SDF vector canvas (in 16x16 logical glyph coordinates)
// ---------------------------------------------------------------------------

struct GlyphCanvas {
    size: u32,
    alpha: Vec<f32>,
}

impl GlyphCanvas {
    fn new(size: u32) -> Self {
        let s = size.max(8);
        Self {
            size: s,
            alpha: vec![0.0; (s as usize) * (s as usize)],
        }
    }

    fn raster_sdf(&mut self, mut dist_fn: impl FnMut(f32, f32) -> f32) {
        let s = self.size as f32;
        let inv = 16.0 / s;
        // 4x4 stratified supersampling in pixel space -> crisp AA strokes at any DPI!
        const SUB: usize = 4;
        let step = 1.0 / (SUB as f32);
        let weight = 1.0 / ((SUB * SUB) as f32);
        for py in 0..self.size {
            let row_off = (py as usize) * (self.size as usize);
            for px in 0..self.size {
                let mut cov = 0.0f32;
                for sy in 0..SUB {
                    let ly = (py as f32 + (sy as f32 + 0.5) * step) * inv;
                    for sx in 0..SUB {
                        let lx = (px as f32 + (sx as f32 + 0.5) * step) * inv;
                        if dist_fn(lx, ly) <= 0.0 {
                            cov += weight;
                        }
                    }
                }
                if cov > 0.0 {
                    let dst = &mut self.alpha[row_off + px as usize];
                    *dst = (*dst + cov * (1.0 - *dst)).min(1.0);
                }
            }
        }
    }

    fn stroke_segment(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32) {
        let hw = width * 0.5;
        self.raster_sdf(|x, y| sd_segment(x, y, x0, y0, x1, y1) - hw);
    }

    fn stroke_polyline(&mut self, pts: &[(f32, f32)], width: f32, closed: bool) {
        if pts.len() < 2 {
            return;
        }
        let hw = width * 0.5;
        self.raster_sdf(|x, y| {
            let mut d = f32::MAX;
            for pair in pts.windows(2) {
                d = d.min(sd_segment(x, y, pair[0].0, pair[0].1, pair[1].0, pair[1].1));
            }
            if closed {
                let last = pts[pts.len() - 1];
                let first = pts[0];
                d = d.min(sd_segment(x, y, last.0, last.1, first.0, first.1));
            }
            d - hw
        });
    }

    fn stroke_round_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, width: f32) {
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        let bx = w * 0.5;
        let by = h * 0.5;
        let hw = width * 0.5;
        self.raster_sdf(|px, py| sd_round_box(px - cx, py - cy, bx, by, r).abs() - hw);
    }

    fn fill_round_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32) {
        let cx = x + w * 0.5;
        let cy = y + h * 0.5;
        let bx = w * 0.5;
        let by = h * 0.5;
        self.raster_sdf(|px, py| sd_round_box(px - cx, py - cy, bx, by, r));
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32) {
        self.raster_sdf(|x, y| ((x - cx).hypot(y - cy)) - r);
    }

    fn stroke_circle(&mut self, cx: f32, cy: f32, r: f32, width: f32) {
        let hw = width * 0.5;
        self.raster_sdf(|x, y| ((x - cx).hypot(y - cy) - r).abs() - hw);
    }

    fn stroke_arc(&mut self, cx: f32, cy: f32, r: f32, a0: f32, a1: f32, width: f32) {
        let hw = width * 0.5;
        self.raster_sdf(|x, y| {
            let ang = (y - cy).atan2(x - cx);
            if ang >= a0 && ang <= a1 {
                ((x - cx).hypot(y - cy) - r).abs() - hw
            } else {
                let d0 = (x - (cx + r * a0.cos())).hypot(y - (cy + r * a0.sin()));
                let d1 = (x - (cx + r * a1.cos())).hypot(y - (cy + r * a1.sin()));
                d0.min(d1) - hw
            }
        });
    }

    fn into_pixmap(self, rgb: (u8, u8, u8)) -> IconPixmap {
        let mut rgba = vec![0u8; self.alpha.len() * 4];
        for (a, dst) in self.alpha.iter().zip(rgba.as_chunks_mut::<4>().0) {
            let av = (a.clamp(0.0, 1.0) * 255.0).round() as u8;
            if av > 0 {
                dst[0] = rgb.0;
                dst[1] = rgb.1;
                dst[2] = rgb.2;
                dst[3] = av;
            }
        }
        IconPixmap {
            w: self.size,
            h: self.size,
            rgba,
        }
    }
}

fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-8 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (pax - bax * h).hypot(pay - bay * h)
}

fn sd_round_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let r = r.min(bx).min(by);
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// Draw one of the monochrome system / fallback glyphs in `rgb` at exact `dev_px`.
pub fn render_system_glyph(slot_id: &str, dev_px: u32, rgb: (u8, u8, u8)) -> IconPixmap {
    let mut c = GlyphCanvas::new(dev_px);
    match slot_id {
        "symbol.ethernet" => {
            // Monitor on right + ethernet plug/cable on left (1:1 with NFUA system icon)
            c.stroke_round_rect(5.2, 2.6, 8.8, 7.2, 1.0, 1.05);
            c.stroke_segment(9.6, 9.8, 9.6, 12.6, 1.05);
            c.stroke_segment(7.2, 12.6, 12.0, 12.6, 1.05);
            // Ethernet connector on left
            c.stroke_round_rect(1.8, 5.2, 3.0, 4.4, 0.5, 0.95);
            c.stroke_segment(3.3, 9.6, 3.3, 12.8, 0.95);
            c.stroke_segment(3.3, 12.8, 6.2, 12.8, 0.95);
        }
        "symbol.volume-3" => {
            // Speaker cone + 2 crisp arcs matching shot_py_dark.png
            c.stroke_polyline(
                &[
                    (2.0, 6.0),
                    (4.5, 6.0),
                    (7.8, 3.2),
                    (7.8, 12.8),
                    (4.5, 10.0),
                    (2.0, 10.0),
                ],
                1.05,
                true,
            );
            c.stroke_arc(7.8, 8.0, 2.8, -0.78, 0.78, 1.05);
            c.stroke_arc(7.8, 8.0, 5.2, -0.82, 0.82, 1.05);
        }
        "symbol.keyboard" => {
            // Rounded keyboard body + 2 rows of keys + spacebar
            c.stroke_round_rect(1.5, 3.6, 13.0, 8.8, 1.4, 1.05);
            for &kx in &[3.6, 5.8, 8.0, 10.2, 12.4] {
                c.fill_circle(kx, 6.2, 0.55);
            }
            for &kx in &[4.4, 6.8, 9.2, 11.6] {
                c.fill_circle(kx, 8.2, 0.55);
            }
            c.stroke_segment(5.2, 10.2, 10.8, 10.2, 0.95);
        }
        "symbol.date-time" => {
            // Calendar outline + clock badge bottom-right (matching shot_py_dark.png)
            let mut c2 = GlyphCanvas::new(dev_px);
            c2.stroke_round_rect(1.8, 2.5, 11.2, 10.6, 1.4, 1.05);
            c2.stroke_segment(1.8, 5.8, 13.0, 5.8, 1.0);
            for py in 0..c2.size {
                let ly = (py as f32 + 0.5) * 16.0 / (c2.size as f32);
                for px in 0..c2.size {
                    let lx = (px as f32 + 0.5) * 16.0 / (c2.size as f32);
                    if (lx - 11.2).hypot(ly - 11.2) < 3.4 {
                        c2.alpha[(py as usize) * (c2.size as usize) + px as usize] = 0.0;
                    }
                }
            }
            c2.stroke_circle(11.2, 11.2, 2.9, 1.05);
            c2.stroke_segment(11.2, 11.2, 11.2, 9.5, 0.95);
            c2.stroke_segment(11.2, 11.2, 12.5, 11.9, 0.95);
            return c2.into_pixmap(rgb);
        }
        "symbol.brightness" => {
            // Sun circle + 8 rays
            c.stroke_circle(8.0, 8.0, 3.0, 1.1);
            for i in 0..8 {
                let a = (i as f32) * std::f32::consts::FRAC_PI_4;
                c.stroke_segment(
                    8.0 + 4.7 * a.cos(),
                    8.0 + 4.7 * a.sin(),
                    8.0 + 6.3 * a.cos(),
                    8.0 + 6.3 * a.sin(),
                    1.0,
                );
            }
        }
        "symbol.battery" => {
            c.stroke_round_rect(1.8, 4.4, 11.2, 7.2, 1.2, 1.05);
            c.fill_round_rect(3.5, 6.1, 6.2, 3.8, 0.5);
            c.fill_round_rect(13.3, 6.3, 1.3, 3.4, 0.4);
        }
        "nfua:actioncenter" => {
            // Exact 16x16 logical speech bubble from `app.py:_drawn_actioncenter`
            c.stroke_polyline(
                &[
                    (2.75, 2.5),
                    (13.25, 2.5),
                    (14.25, 3.5),
                    (14.25, 10.5),
                    (13.25, 11.5),
                    (11.75, 11.5),
                    (11.75, 13.75),
                    (9.0, 11.5),
                    (2.75, 11.5),
                    (1.75, 10.5),
                    (1.75, 3.5),
                ],
                1.1,
                true,
            );
            c.stroke_segment(4.5, 5.75, 11.5, 5.75, 1.05);
            c.stroke_segment(4.5, 8.25, 9.5, 8.25, 1.05);
        }
        _ => {
            // Exact 16x16 logical generic app icon from `app.py:_drawn_generic_app`
            c.stroke_round_rect(2.0, 2.5, 12.0, 11.0, 1.4, 1.05);
            c.stroke_segment(2.0, 5.75, 14.0, 5.75, 1.0);
            c.stroke_segment(4.5, 8.4, 9.5, 8.4, 0.95);
            c.stroke_segment(4.5, 10.6, 11.5, 10.6, 0.95);
        }
    }
    c.into_pixmap(rgb)
}

/// Resolve an icon for a tray item following the exact priority chain of `app.py:item_icon`:
/// 1. System icon -> user slot override (`icons.json`) -> crisp monochrome NFUA glyph in `text_rgb`
/// 2. Live SNI pixmap -> cache to `~/.cache/nfua/tray/icons/<safe_id>.png` -> return pixmap
/// 3. `icon` / `desktop_icon` -> absolute path -> `icon_path` -> XDG icon theme (PNG/SVG) -> `/usr/share/pixmaps`
/// 4. Disk cache `~/.cache/nfua/tray/icons/<safe_id>.png`
/// 5. Generic app fallback (`symbol.app` override or drawn monochrome generic window glyph)
#[allow(clippy::too_many_arguments)]
pub fn resolve_item_icon(
    loader: &mut IconLoader,
    id: &str,
    is_system: bool,
    sni_pixmap: Option<&IconPixmap>,
    icon_name: Option<&str>,
    icon_path: Option<&str>,
    desktop_icon: Option<&str>,
    dev_px: u32,
    text_rgb: (u8, u8, u8),
) -> IconPixmap {
    let target = dev_px.clamp(16, 128);

    if is_system {
        if let Some(name) = icon_name {
            if let Some(slot) = canonical_system_slot(name) {
                let override_slot = if slot == "nfua:actioncenter" {
                    "symbol.alert"
                } else {
                    slot
                };
                if let Some(res) = assets::resolve_slot_png(override_slot, target, true) {
                    if let Some(pm) = loader.load(&res.path.to_string_lossy(), target).cloned() {
                        return if res.tint {
                            tint_pixmap(&pm, text_rgb)
                        } else {
                            pm
                        };
                    }
                }
                return render_system_glyph(slot, target, text_rgb);
            }
        }
    }

    if let Some(pm) = sni_pixmap {
        let cache_file = icon_cache_dir().join(format!("{}.png", safe_filename(id)));
        let _ = save_rgba_png(&cache_file, pm);
        return pm.clone();
    }

    for cand_opt in [icon_name, desktop_icon] {
        let Some(name) = cand_opt.map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let as_path = Path::new(name);
        if as_path.is_absolute() && as_path.is_file() {
            if let Some(pm) = loader.load(name, target).cloned() {
                return pm;
            }
        }
        if let Some(dir) = icon_path.filter(|s| !s.is_empty()) {
            for ext in [".png", ".svg", ""] {
                let fp = Path::new(dir).join(format!("{name}{ext}"));
                if fp.is_file() {
                    if let Some(pm) = loader.load(&fp.to_string_lossy(), target).cloned() {
                        return pm;
                    }
                }
            }
        }
        if let Some(pm) = loader.load(name, target).cloned() {
            return pm;
        }
        for ext in [".png", ".svg"] {
            let fp = Path::new("/usr/share/pixmaps").join(format!("{name}{ext}"));
            if fp.is_file() {
                if let Some(pm) = loader.load(&fp.to_string_lossy(), target).cloned() {
                    return pm;
                }
            }
        }
    }

    let cached = icon_cache_dir().join(format!("{}.png", safe_filename(id)));
    if cached.is_file() {
        if let Some(pm) = loader.load(&cached.to_string_lossy(), target).cloned() {
            return pm;
        }
    }

    if let Some(res) = assets::resolve_slot_png("symbol.app", target, true) {
        if let Some(pm) = loader.load(&res.path.to_string_lossy(), target).cloned() {
            return if res.tint {
                tint_pixmap(&pm, text_rgb)
            } else {
                pm
            };
        }
    }

    render_system_glyph("symbol.app", target, text_rgb)
}

// ---------------------------------------------------------------------------
// Surface drawing helpers: anti-aliased pills, circles, chevrons, clipped icons
// ---------------------------------------------------------------------------

/// Alpha-blend a single pixel `(r, g, b)` with coverage `cov` in `[0.0, 1.0]` onto `surf`.
#[inline]
fn blend_pixel(buf: &mut [u8], stride: usize, px: i32, py: i32, rgb: (u8, u8, u8), cov: f32) {
    let a = (cov.clamp(0.0, 1.0) * 255.0).round() as u32;
    if a == 0 {
        return;
    }
    let off = ((py as usize) * stride + px as usize) * 4;
    if off + 3 >= buf.len() {
        return;
    }
    if a == 255 {
        buf[off] = rgb.2;
        buf[off + 1] = rgb.1;
        buf[off + 2] = rgb.0;
        buf[off + 3] = 255;
    } else {
        let inv = 255 - a;
        buf[off] = ((u32::from(rgb.2) * a + u32::from(buf[off]) * inv + 127) / 255) as u8;
        buf[off + 1] = ((u32::from(rgb.1) * a + u32::from(buf[off + 1]) * inv + 127) / 255) as u8;
        buf[off + 2] = ((u32::from(rgb.0) * a + u32::from(buf[off + 2]) * inv + 127) / 255) as u8;
        buf[off + 3] = 255;
    }
}

/// Draw an anti-aliased filled rounded rectangle inside clip `[clip_y0, clip_y1)`.
#[allow(clippy::too_many_arguments)]
pub fn fill_round_rect_aa(
    surf: &mut ShmSurface,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    rgb: (u8, u8, u8),
    clip_y0: i32,
    clip_y1: i32,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = (x.floor() as i32 - 1).max(0);
    let x1 = ((x + w).ceil() as i32 + 1).min(bw);
    let y0 = (y.floor() as i32 - 1).max(clip_y0.max(0));
    let y1 = ((y + h).ceil() as i32 + 1).min(clip_y1.min(bh));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let bx = w * 0.5;
    let by = h * 0.5;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let d = sd_round_box(fx - cx, fy - cy, bx, by, r);
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, stride, px, py, rgb, cov);
            }
        }
    }
}

/// Draw an anti-aliased stroked rounded rectangle inside clip `[clip_y0, clip_y1)`.
#[allow(clippy::too_many_arguments)]
pub fn stroke_round_rect_aa(
    surf: &mut ShmSurface,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    stroke_w: f32,
    rgb: (u8, u8, u8),
    clip_y0: i32,
    clip_y1: i32,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let pad = stroke_w.ceil() as i32 + 1;
    let x0 = (x.floor() as i32 - pad).max(0);
    let x1 = ((x + w).ceil() as i32 + pad).min(bw);
    let y0 = (y.floor() as i32 - pad).max(clip_y0.max(0));
    let y1 = ((y + h).ceil() as i32 + pad).min(clip_y1.min(bh));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let bx = w * 0.5;
    let by = h * 0.5;
    let hw = stroke_w * 0.5;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let d = sd_round_box(fx - cx, fy - cy, bx, by, r).abs() - hw;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, stride, px, py, rgb, cov);
            }
        }
    }
}

/// Draw an anti-aliased filled circle inside clip `[clip_y0, clip_y1)`.
#[allow(clippy::too_many_arguments)]
pub fn fill_circle_aa(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    r: f32,
    rgb: (u8, u8, u8),
    clip_y0: i32,
    clip_y1: i32,
) {
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let x0 = ((cx - r).floor() as i32 - 1).max(0);
    let x1 = ((cx + r).ceil() as i32 + 1).min(bw);
    let y0 = ((cy - r).floor() as i32 - 1).max(clip_y0.max(0));
    let y1 = ((cy + r).ceil() as i32 + 1).min(clip_y1.min(bh));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let d = (fx - cx).hypot(fy - cy) - r;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, stride, px, py, rgb, cov);
            }
        }
    }
}

/// Draw a crisp anti-aliased downward chevron `v` matching `app.py:836`.
#[allow(clippy::too_many_arguments)]
pub fn draw_chevron_down(
    surf: &mut ShmSurface,
    cx: f32,
    cy: f32,
    scale: f32,
    rgb: (u8, u8, u8),
    clip_y0: i32,
    clip_y1: i32,
) {
    let dx = 4.0 * scale;
    let dy = 2.0 * scale;
    let hw = (1.4 * scale) * 0.5;
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let pad = (hw + 2.0).ceil() as i32;
    let x0 = ((cx - dx).floor() as i32 - pad).max(0);
    let x1 = ((cx + dx).ceil() as i32 + pad).min(bw);
    let y0 = ((cy - dy).floor() as i32 - pad).max(clip_y0.max(0));
    let y1 = ((cy + dy).ceil() as i32 + pad).min(clip_y1.min(bh));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let p0 = (cx - dx, cy - dy);
    let p1 = (cx, cy + dy);
    let p2 = (cx + dx, cy - dy);
    for py in y0..y1 {
        let fy = py as f32 + 0.5;
        for px in x0..x1 {
            let fx = px as f32 + 0.5;
            let d = sd_segment(fx, fy, p0.0, p0.1, p1.0, p1.1)
                .min(sd_segment(fx, fy, p1.0, p1.1, p2.0, p2.1))
                - hw;
            let cov = (0.5 - d).clamp(0.0, 1.0);
            if cov > 0.0 {
                blend_pixel(buf, stride, px, py, rgb, cov);
            }
        }
    }
}

/// Blit a straight RGBA8 `IconPixmap` scaled into `(dst_x, dst_y, dst_w, dst_h)` with `opacity`
/// and vertical viewport clip `[clip_y0, clip_y1)`.
#[allow(clippy::too_many_arguments)]
pub fn blit_icon_scaled(
    surf: &mut ShmSurface,
    pm: &IconPixmap,
    dst_x: i32,
    dst_y: i32,
    dst_w: u32,
    dst_h: u32,
    opacity: f32,
    clip_y0: i32,
    clip_y1: i32,
) {
    if pm.w == 0 || pm.h == 0 || dst_w == 0 || dst_h == 0 || opacity <= 0.0 {
        return;
    }
    let bw = surf.width() as i32;
    let bh = surf.height() as i32;
    let stride = surf.width() as usize;
    let buf = surf.pixels_mut();
    let src = &pm.rgba;
    let sw = pm.w as usize;
    let sh = pm.h as usize;
    let op = (opacity.clamp(0.0, 1.0) * 255.0).round() as u32;

    let sx_scale = pm.w as f32 / dst_w as f32;
    let sy_scale = pm.h as f32 / dst_h as f32;

    for dy in 0..dst_h as i32 {
        let py = dst_y + dy;
        if py < clip_y0.max(0) || py >= clip_y1.min(bh) {
            continue;
        }
        let sy0 = ((dy as f32) * sy_scale).floor() as usize;
        let sy1 = ((((dy + 1) as f32) * sy_scale).ceil() as usize)
            .max(sy0 + 1)
            .min(sh);
        let row_off = (py as usize) * stride;

        for dx in 0..dst_w as i32 {
            let px = dst_x + dx;
            if px < 0 || px >= bw {
                continue;
            }
            let sx0 = ((dx as f32) * sx_scale).floor() as usize;
            let sx1 = ((((dx + 1) as f32) * sx_scale).ceil() as usize)
                .max(sx0 + 1)
                .min(sw);

            let mut acc_r = 0u64;
            let mut acc_g = 0u64;
            let mut acc_b = 0u64;
            let mut acc_a = 0u64;
            let mut cnt = 0u64;
            let step_y = ((sy1 - sy0) / 4).max(1);
            let step_x = ((sx1 - sx0) / 4).max(1);

            let mut sy = sy0;
            while sy < sy1 {
                let srow = sy * sw;
                let mut sx = sx0;
                while sx < sx1 {
                    let off = (srow + sx) * 4;
                    if off + 3 < src.len() {
                        let r = src[off] as u64;
                        let g = src[off + 1] as u64;
                        let b = src[off + 2] as u64;
                        let a = src[off + 3] as u64;
                        acc_r += r * a;
                        acc_g += g * a;
                        acc_b += b * a;
                        acc_a += a;
                        cnt += 1;
                    }
                    sx += step_x;
                }
                sy += step_y;
            }
            if cnt == 0 || acc_a == 0 {
                continue;
            }
            let avg_a = ((acc_a / cnt).min(255) as u32 * op + 127) / 255;
            if avg_a == 0 {
                continue;
            }
            let sr = (acc_r / acc_a).min(255) as u32;
            let sg = (acc_g / acc_a).min(255) as u32;
            let sb = (acc_b / acc_a).min(255) as u32;

            let doff = (row_off + px as usize) * 4;
            if avg_a >= 255 {
                buf[doff] = sb as u8;
                buf[doff + 1] = sg as u8;
                buf[doff + 2] = sr as u8;
                buf[doff + 3] = 255;
            } else {
                let inv = 255 - avg_a;
                buf[doff] = ((sb * avg_a + u32::from(buf[doff]) * inv + 127) / 255) as u8;
                buf[doff + 1] = ((sg * avg_a + u32::from(buf[doff + 1]) * inv + 127) / 255) as u8;
                buf[doff + 2] = ((sr * avg_a + u32::from(buf[doff + 2]) * inv + 127) / 255) as u8;
                buf[doff + 3] = 255;
            }
        }
    }
}

/// Set `_NET_WM_ICON` on `win` with crisp 32x32 and 48x48 bell+tray window icons
/// matching `nfua-tray/icons/nfua-tray.svg`.
pub fn set_window_icon<C: Connection>(conn: &C, win: Window) {
    let Ok(atom_cookie) = conn.intern_atom(false, b"_NET_WM_ICON") else {
        return;
    };
    let Ok(atom_rep) = atom_cookie.reply() else {
        return;
    };
    let mut data: Vec<u32> = Vec::new();
    for &sz in &[32u32, 48u32] {
        data.push(sz);
        data.push(sz);
        let s = sz as f32;
        for py in 0..sz {
            let fy = (py as f32 + 0.5) * 48.0 / s;
            for px in 0..sz {
                let fx = (px as f32 + 0.5) * 48.0 / s;
                let bg_d = sd_round_box(fx - 24.0, fy - 24.0, 20.0, 20.0, 8.0);
                if bg_d > 0.5 {
                    data.push(0);
                    continue;
                }
                let alpha = ((0.5 - bg_d).clamp(0.0, 1.0) * 255.0).round() as u32;
                // Base blue #0078d7
                let (mut r, mut g, mut b) = (0x00u8, 0x78u8, 0xd7u8);
                // Bottom tray strip #103860
                if sd_round_box(fx - 24.0, fy - 35.5, 18.0, 6.5, 4.0) <= 0.0 {
                    (r, g, b) = (0x10, 0x38, 0x60);
                }
                // Bell body white
                let in_bell = ((17.5..=30.5).contains(&fx) && (16.0..=23.5).contains(&fy))
                    || ((fx - 24.0).hypot(fy - 16.5) <= 6.5)
                    || ((15.5..=32.5).contains(&fx) && (22.0..=24.2).contains(&fy))
                    || ((fx - 24.0).hypot(fy - 25.5) <= 2.0);
                if in_bell {
                    (r, g, b) = (0xff, 0xff, 0xff);
                }
                // Notification dot #ffd24a
                if (fx - 32.5).hypot(fy - 13.5) <= 3.5 {
                    (r, g, b) = (0xff, 0xd2, 0x4a);
                }
                // Tray dots
                if (fx - 25.0).hypot(fy - 35.5) <= 2.0 || (fx - 37.5).hypot(fy - 35.5) <= 2.0 {
                    (r, g, b) = (0xff, 0xff, 0xff);
                } else if (fx - 31.5).hypot(fy - 35.5) <= 2.0 {
                    (r, g, b) = (0x66, 0xb8, 0xff);
                }
                // Overflow chevron ^
                let chev = sd_segment(fx, fy, 11.5, 37.0, 15.0, 33.5)
                    .min(sd_segment(fx, fy, 15.0, 33.5, 18.5, 37.0));
                if chev <= 1.2 {
                    (r, g, b) = (0xff, 0xff, 0xff);
                }
                data.push((alpha << 24) | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b));
            }
        }
    }
    let _ = conn.change_property32(
        PropMode::REPLACE,
        win,
        atom_rep.atom,
        AtomEnum::CARDINAL,
        &data,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_system_glyphs_non_empty_and_retint() {
        let slots = [
            "symbol.ethernet",
            "symbol.volume-3",
            "symbol.keyboard",
            "symbol.date-time",
            "symbol.brightness",
            "symbol.battery",
            "nfua:actioncenter",
            "symbol.app",
        ];
        for slot in slots {
            let dark = render_system_glyph(slot, 64, (255, 255, 255));
            let light = render_system_glyph(slot, 64, (0, 0, 0));
            assert_eq!((dark.w, dark.h), (64, 64));
            assert!(
                dark.rgba.as_chunks::<4>().0.iter().any(|p| p[3] > 128),
                "{slot} dark empty"
            );
            assert_ne!(dark.rgba, light.rgba, "{slot} did not re-tint");
        }
    }

    #[test]
    fn test_save_rgba_png_valid_signature() {
        let dir = std::env::temp_dir().join(format!("nfua-tray-png-{}", std::process::id()));
        let p = dir.join("test.png");
        let pm = render_system_glyph("nfua:actioncenter", 32, (255, 255, 255));
        save_rgba_png(&p, &pm).unwrap();
        let bytes = fs::read(&p).unwrap();
        assert_eq!(&bytes[0..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        let mut loader = IconLoader::new();
        let decoded = loader.load(&p.to_string_lossy(), 32).unwrap();
        assert_eq!((decoded.w, decoded.h), (32, 32));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_safe_filename() {
        assert_eq!(safe_filename("org.foo/bar baz"), "org.foo_bar_baz");
        assert_eq!(safe_filename(""), "_");
    }
}
