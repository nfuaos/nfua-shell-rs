//! Embedded & disk-override PNG asset loader + smooth bilinear RGBA resizer.

use nfua_common_rs::paths::{self, XdgKind};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use tiny_skia::{Pixmap, PixmapPaint, Transform};

const BRAND_ICON_64: &[u8] = include_bytes!("../assets/nfua-bench-64.png");

const PART_CPU_SINGLE: &[u8] = include_bytes!("../assets/parts/png64/cpu-single.png");
const PART_CPU_MULTI: &[u8] = include_bytes!("../assets/parts/png64/cpu-multi.png");
const PART_MEMORY: &[u8] = include_bytes!("../assets/parts/png64/memory-ram.png");
const PART_GPU: &[u8] = include_bytes!("../assets/parts/png64/graphics-3d.png");
const PART_STORAGE: &[u8] = include_bytes!("../assets/parts/png64/primary-storage.png");
const PART_MEDIA: &[u8] = include_bytes!("../assets/parts/png64/desktop-media.png");

const TIER_POTATO: &[u8] = include_bytes!("../assets/tiers/png256/potato-pc.png");
const TIER_WOODEN: &[u8] = include_bytes!("../assets/tiers/png256/wooden-pc.png");
const TIER_TOASTER: &[u8] = include_bytes!("../assets/tiers/png256/toaster.png");
const TIER_OFFICE: &[u8] = include_bytes!("../assets/tiers/png256/office-pc.png");
const TIER_GAMING: &[u8] = include_bytes!("../assets/tiers/png256/gaming-pc.png");
const TIER_ESPORTS: &[u8] = include_bytes!("../assets/tiers/png256/esports-pc.png");
const TIER_SUPER: &[u8] = include_bytes!("../assets/tiers/png256/supercomputer.png");

#[derive(Clone)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    /// Straight (unpremultiplied) RGBA8 bytes (`width * height * 4`).
    pub rgba: Vec<u8>,
}

impl RgbaImage {
    pub fn to_pixmap(&self) -> Option<Pixmap> {
        let mut pm = Pixmap::new(self.width, self.height)?;
        let dst = pm.data_mut();
        for (src_px, dst_px) in self.rgba.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0.iter_mut()) {
            let a = src_px[3] as u16;
            dst_px[0] = ((src_px[0] as u16 * a + 127) / 255) as u8;
            dst_px[1] = ((src_px[1] as u16 * a + 127) / 255) as u8;
            dst_px[2] = ((src_px[2] as u16 * a + 127) / 255) as u8;
            dst_px[3] = src_px[3];
        }
        Some(pm)
    }

    pub fn to_net_wm_icon(&self) -> Vec<u32> {
        let mut out = Vec::with_capacity(2 + (self.width as usize) * (self.height as usize));
        out.push(self.width);
        out.push(self.height);
        for px in self.rgba.as_chunks::<4>().0 {
            let argb = ((px[3] as u32) << 24)
                | ((px[0] as u32) << 16)
                | ((px[1] as u32) << 8)
                | (px[2] as u32);
            out.push(argb);
        }
        out
    }
}

pub fn decode_png(bytes: &[u8]) -> Option<RgbaImage> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..info.buffer_size()];
    let mut rgba = Vec::with_capacity((info.width as usize) * (info.height as usize) * 4);
    match info.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(raw),
        png::ColorType::Rgb => {
            for px in raw.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for px in raw.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in raw {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        _ => return None,
    }
    Some(RgbaImage {
        width: info.width,
        height: info.height,
        rgba,
    })
}

fn asset_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(d) = env::var("NFUA_BENCH_ASSETS_DIR") {
        if !d.is_empty() {
            dirs.push(PathBuf::from(d));
        }
    }
    if let Ok(exe) = env::current_exe() {
        if let Some(p) = exe.parent() {
            dirs.push(p.join("assets"));
            dirs.push(p.join("../../apps/nfua-bench-rs/assets"));
        }
    }
    let user = paths::xdg_base(XdgKind::Data).join(paths::ROOT);
    dirs.push(user.join("nfua-bench/assets"));
    dirs.push(user.join("bench/assets"));
    dirs.push(PathBuf::from("/usr/lib/nfua/nfua-bench/assets"));
    dirs.push(PathBuf::from("/usr/share/nfua/nfua-bench/assets"));
    dirs
}

fn try_disk_png(sub_paths: &[&str]) -> Option<RgbaImage> {
    for dir in asset_dirs() {
        for sp in sub_paths {
            let p = dir.join(sp);
            if p.is_file() {
                if let Ok(bytes) = fs::read(&p) {
                    if let Some(img) = decode_png(&bytes) {
                        return Some(img);
                    }
                }
            }
        }
    }
    None
}

pub fn load_brand_icon() -> Option<RgbaImage> {
    try_disk_png(&["icons/nfua-bench-64.png", "nfua-bench-64.png"])
        .or_else(|| decode_png(BRAND_ICON_64))
}

pub fn load_part_icon(filename: &str, want_px: u32) -> Option<RgbaImage> {
    let cands: [&str; 2] = if want_px > 64 {
        ["png256", "png64"]
    } else {
        ["png64", "png256"]
    };
    let s1 = format!("parts/{}/{}", cands[0], filename);
    let s2 = format!("parts/{}/{}", cands[1], filename);
    if let Some(img) = try_disk_png(&[&s1, &s2]) {
        return Some(img);
    }
    let embedded = match filename {
        "cpu-single.png" => PART_CPU_SINGLE,
        "cpu-multi.png" => PART_CPU_MULTI,
        "memory-ram.png" => PART_MEMORY,
        "graphics-3d.png" => PART_GPU,
        "primary-storage.png" => PART_STORAGE,
        "desktop-media.png" => PART_MEDIA,
        _ => return None,
    };
    decode_png(embedded)
}

pub fn load_tier_icon(filename: &str) -> Option<RgbaImage> {
    let s1 = format!("tiers/png256/{filename}");
    let s2 = format!("tiers/png64/{filename}");
    if let Some(img) = try_disk_png(&[&s1, &s2]) {
        return Some(img);
    }
    let embedded = match filename {
        "potato-pc.png" => TIER_POTATO,
        "wooden-pc.png" => TIER_WOODEN,
        "toaster.png" => TIER_TOASTER,
        "office-pc.png" => TIER_OFFICE,
        "gaming-pc.png" => TIER_GAMING,
        "esports-pc.png" => TIER_ESPORTS,
        "supercomputer.png" => TIER_SUPER,
        _ => return None,
    };
    decode_png(embedded)
}

/// Draw a decoded `RgbaImage` scaled smoothly into a `tiny-skia` `Pixmap` at `(x, y, w, h)`.
pub fn draw_image_scaled(
    dst: &mut Pixmap,
    src: &Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) {
    if src.width() == 0 || src.height() == 0 || w <= 0.0 || h <= 0.0 {
        return;
    }
    // KeepAspectRatio centered inside (x, y, w, h)
    let sx = w / (src.width() as f32);
    let sy = h / (src.height() as f32);
    let s = sx.min(sy);
    let dw = (src.width() as f32) * s;
    let dh = (src.height() as f32) * s;
    let ox = x + (w - dw) * 0.5;
    let oy = y + (h - dh) * 0.5;

    let paint = PixmapPaint {
        quality: tiny_skia::FilterQuality::Bicubic,
        ..PixmapPaint::default()
    };
    let tx = Transform::from_row(s, 0.0, 0.0, s, ox, oy);
    dst.draw_pixmap(0, 0, src.as_ref(), &paint, tx, None);
}

/// Cached decoded pixmaps for the UI so icons are never re-decoded on repaint.
#[derive(Default)]
pub struct AssetCache {
    pixmaps: HashMap<String, Pixmap>,
}

impl AssetCache {
    pub fn brand(&mut self) -> Option<&Pixmap> {
        let key = "brand".to_string();
        if !self.pixmaps.contains_key(&key) {
            if let Some(pm) = load_brand_icon().and_then(|i| i.to_pixmap()) {
                self.pixmaps.insert(key.clone(), pm);
            }
        }
        self.pixmaps.get(&key)
    }

    pub fn part(&mut self, filename: &str, want_px: u32) -> Option<&Pixmap> {
        let key = format!("part:{filename}");
        if !self.pixmaps.contains_key(&key) {
            if let Some(pm) = load_part_icon(filename, want_px).and_then(|i| i.to_pixmap()) {
                self.pixmaps.insert(key.clone(), pm);
            }
        }
        self.pixmaps.get(&key)
    }

    pub fn tier(&mut self, filename: &str) -> Option<&Pixmap> {
        let key = format!("tier:{filename}");
        if !self.pixmaps.contains_key(&key) {
            if let Some(pm) = load_tier_icon(filename).and_then(|i| i.to_pixmap()) {
                self.pixmaps.insert(key.clone(), pm);
            }
        }
        self.pixmaps.get(&key)
    }
}
