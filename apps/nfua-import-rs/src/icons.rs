//! Crisp Fluent-style vector slot icons + `assets::resolve_slot_png` override cache.
//!
//! Re-tints cleanly whenever Dark <-> Light mode or accent changes.

use nfua_common_rs::assets;
use nfua_common_rs::icon_loader::{self, IconPixmap};
use std::collections::HashMap;

type IconCacheKey = (String, u32, (u8, u8, u8));

pub struct SlotIcons {
    cache: HashMap<IconCacheKey, IconPixmap>,
}

impl Default for SlotIcons {
    fn default() -> Self {
        Self::new()
    }
}

impl SlotIcons {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
        }
    }

    pub fn clear(&mut self) {
        self.cache.clear();
    }

    pub fn get(&mut self, slot: &str, size_px: u32, rgb: (u8, u8, u8)) -> Option<IconPixmap> {
        let sz = size_px.clamp(12, 256);
        let key = (slot.to_string(), sz, rgb);
        if let Some(hit) = self.cache.get(&key) {
            return Some(hit.clone());
        }
        let pix = load_slot_pixmap(slot, sz, rgb)?;
        self.cache.insert(key, pix.clone());
        Some(pix)
    }
}

fn tint_pixmap(mut pix: IconPixmap, rgb: (u8, u8, u8)) -> IconPixmap {
    for px in pix.rgba.as_chunks_mut::<4>().0 {
        if px[3] > 0 {
            px[0] = rgb.0;
            px[1] = rgb.1;
            px[2] = rgb.2;
        }
    }
    pix
}

pub fn load_slot_pixmap(slot: &str, size_px: u32, rgb: (u8, u8, u8)) -> Option<IconPixmap> {
    let default_tint = slot != "import.app";
    if let Some(resolved) = assets::resolve_slot_png(slot, size_px, default_tint) {
        if let Some(pix) = icon_loader::decode_icon_file(&resolved.path, size_px) {
            return Some(if resolved.tint {
                tint_pixmap(pix, rgb)
            } else {
                pix
            });
        }
    }

    let hex = format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2);
    let svg = fallback_svg(slot, &hex);
    icon_loader::decode_svg_bytes(svg.as_bytes(), size_px)
}

fn fallback_svg(slot: &str, color: &str) -> String {
    match slot {
        "import.phone" | "import.iphone" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="6" y="2.2" width="12" height="19.6" rx="2" fill="none" stroke="{color}" stroke-width="1.6"/>
  <line x1="10.2" y1="18.6" x2="13.8" y2="18.6" stroke="{color}" stroke-width="1.6" stroke-linecap="round"/>
</svg>"##
        ),
        "import.camera" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <path d="M4.5 7.2h3l1.4-2.2h6.2l1.4 2.2h3A2 2 0 0 1 21.5 9.2v9a2 2 0 0 1-2 2h-15a2 2 0 0 1-2-2v-9a2 2 0 0 1 2-2Z"
        fill="none" stroke="{color}" stroke-width="1.6" stroke-linejoin="round"/>
  <circle cx="12" cy="13.5" r="3.6" fill="none" stroke="{color}" stroke-width="1.6"/>
</svg>"##
        ),
        "import.card" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="8.2" y="2.2" width="7.6" height="5.2" rx="0.6" fill="none" stroke="{color}" stroke-width="1.6"/>
  <rect x="6.2" y="7.4" width="11.6" height="14.4" rx="2" fill="none" stroke="{color}" stroke-width="1.6"/>
</svg>"##
        ),
        "import.folder" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <path d="M2.8 6.5a2 2 0 0 1 2-2h4.6l2 2h7.8a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2h-14.4a2 2 0 0 1-2-2v-11Z"
        fill="none" stroke="{color}" stroke-width="1.6" stroke-linejoin="round"/>
</svg>"##
        ),
        "import.photo" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="3" y="3" width="18" height="18" rx="2.6" fill="none" stroke="{color}" stroke-width="1.7"/>
  <circle cx="15.7" cy="8.7" r="1.8" fill="none" stroke="{color}" stroke-width="1.6"/>
  <path d="M4.2 18.6l5.8-6.4 3.4 3.6 2.5-2.5 3.9 5.3" fill="none" stroke="{color}" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/>
</svg>"##
        ),
        "import.video" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="2.6" y="5.5" width="13.2" height="13" rx="2.4" fill="none" stroke="{color}" stroke-width="1.7"/>
  <path d="M15.8 10.4l5.4-3.2a0.8 0.8 0 0 1 1.2 0.7v8.2a0.8 0.8 0 0 1-1.2 0.7l-5.4-3.2Z"
        fill="none" stroke="{color}" stroke-width="1.7" stroke-linejoin="round"/>
</svg>"##
        ),
        "import.locked" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <path d="M8 10V7.5a4 4 0 0 1 8 0V10" fill="none" stroke="{color}" stroke-width="1.7" stroke-linecap="round"/>
  <rect x="4.6" y="10" width="14.8" height="11.4" rx="2.4" fill="none" stroke="{color}" stroke-width="1.7"/>
  <circle cx="12" cy="15.7" r="1.3" fill="{color}"/>
</svg>"##
        ),
        "import.done" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <circle cx="12" cy="12" r="9.4" fill="none" stroke="{color}" stroke-width="1.7"/>
  <path d="M8.1 12.2l2.6 2.7 5.4-5.7" fill="none" stroke="{color}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>
</svg>"##
        ),
        // import.app: clean sharp-corner image + arrow emblem
        _ => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24">
  <rect x="2.5" y="3.5" width="15" height="15" fill="none" stroke="{color}" stroke-width="1.8"/>
  <circle cx="13" cy="8" r="1.6" fill="{color}"/>
  <path d="M3.5 17l4.2-4.6 2.8 3 2-2 4 3.6" fill="none" stroke="{color}" stroke-width="1.7" stroke-linejoin="round"/>
  <path d="M14 19h7.5m-2.8-2.8L21.5 19l-2.8 2.8" fill="none" stroke="{color}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>
</svg>"##
        ),
    }
}

/// Convert `IconPixmap` to X11 `_NET_WM_ICON` `[w, h, ARGB...]` array.
pub fn to_net_wm_icon(pix: &IconPixmap) -> Vec<u32> {
    let mut out = Vec::with_capacity(2 + (pix.w as usize) * (pix.h as usize));
    out.push(pix.w);
    out.push(pix.h);
    for ch in pix.rgba.as_chunks::<4>().0 {
        let a = ch[3] as u32;
        let r = ch[0] as u32;
        let g = ch[1] as u32;
        let b = ch[2] as u32;
        out.push((a << 24) | (r << 16) | (g << 8) | b);
    }
    out
}
