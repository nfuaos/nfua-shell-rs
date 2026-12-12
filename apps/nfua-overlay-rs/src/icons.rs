//! Slot-first icon loader with crisp SVG vector icons matching `nfua_overlay/ui/icons.py`.
//!
//! Resolves user-assigned PNG slots via `nfua_common_rs::assets::resolve_slot_png` first,
//! falling back to crisp 24x24 geometric SVG vectors rasterized cleanly at exact HiDPI pixel
//! sizes via `nfua_common_rs::icon_loader::decode_svg_bytes`.

use std::collections::HashMap;

use nfua_common_rs::assets;
use nfua_common_rs::icon_loader::{self, IconPixmap};

use crate::theme::Rgb;

pub struct OverlayIcons {
    cache: HashMap<(String, u32, Rgb), IconPixmap>,
}

impl OverlayIcons {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
        }
    }

    pub fn get(&mut self, kind: &str, size_px: u32, colour: Rgb) -> Option<&IconPixmap> {
        let sz = size_px.clamp(12, 128);
        let key = (kind.to_string(), sz, colour);
        if !self.cache.contains_key(&key) {
            let pm = render_icon(kind, sz, colour)?;
            self.cache.insert(key.clone(), pm);
        }
        self.cache.get(&key)
    }
}

fn slot_for(kind: &str) -> Option<&'static str> {
    match kind {
        "replay" => Some("overlay.nav.replay"),
        "record" => Some("overlay.nav.recording"),
        "fps_cap" => Some("overlay.nav.fps"),
        "vsync" => Some("symbol.refresh"),
        "hud" => Some("overlay.nav.perf"),
        "clips" | "folder" => Some("symbol.folder"),
        "settings" => Some("overlay.settings"),
        "chevron" => Some("symbol.chevron-down"),
        _ => None,
    }
}

fn tint_pixmap(mut pm: IconPixmap, colour: Rgb) -> IconPixmap {
    for px in pm.rgba.as_chunks_mut::<4>().0 {
        if px[3] > 0 {
            px[0] = colour.0;
            px[1] = colour.1;
            px[2] = colour.2;
        }
    }
    pm
}

fn render_icon(kind: &str, size_px: u32, colour: Rgb) -> Option<IconPixmap> {
    // Respect user-assigned slot PNGs first (matching nfua_common.assets).
    if let Some(slot) = slot_for(kind) {
        if let Some(resolved) = assets::resolve_slot_png(slot, size_px, true) {
            if let Some(pm) = icon_loader::decode_icon_file(&resolved.path, size_px) {
                return Some(if resolved.tint {
                    tint_pixmap(pm, colour)
                } else {
                    pm
                });
            }
        }
    }

    let hex = format!("#{:02x}{:02x}{:02x}", colour.0, colour.1, colour.2);
    let slash_hex = "#ef4444";
    let svg = match kind {
        // Bold hero Instant Replay glyph: two symmetric clockwise arcs + center disc
        "hero_replay" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none">
  <path d="M 5.59 15.70 A 7.4 7.4 0 0 1 10.8 4.70" stroke="{hex}" stroke-width="2.5" stroke-linecap="round"/>
  <polygon points="10.2,2.2 14.5,5.0 10.2,7.2" fill="{hex}"/>
  <path d="M 18.41 8.30 A 7.4 7.4 0 0 1 13.2 19.30" stroke="{hex}" stroke-width="2.5" stroke-linecap="round"/>
  <polygon points="13.8,21.8 9.5,19.0 13.8,16.8" fill="{hex}"/>
  <circle cx="12" cy="12" r="3.4" fill="{hex}"/>
</svg>"##
        ),
        // Bold hero Record glyph: crisp outer ring + solid record disc
        "hero_record" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none">
  <circle cx="12" cy="12" r="8.2" stroke="{hex}" stroke-width="2.3"/>
  <circle cx="12" cy="12" r="4.5" fill="{hex}"/>
</svg>"##
        ),
        // Bold hero Perf HUD glyph: esports speedometer gauge + needle
        "hero_hud" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
  <path d="M 4.4 17.5 A 8.6 8.6 0 1 1 19.6 17.5"/>
  <line x1="12" y1="6.3" x2="12" y2="8.4"/>
  <line x1="6.8" y1="9.0" x2="8.2" y2="10.4"/>
  <line x1="17.2" y1="9.0" x2="15.8" y2="10.4"/>
  <line x1="4.8" y1="14.0" x2="6.7" y2="14.0"/>
  <line x1="19.2" y1="14.0" x2="17.3" y2="14.0"/>
  <line x1="12" y1="14.2" x2="16.4" y2="9.4" stroke-width="2.4"/>
  <circle cx="12" cy="14.2" r="1.9" fill="{hex}" stroke="none"/>
</svg>"##
        ),
        // Counterclockwise history arrow + clock hands (matching Fluent history)
        "replay" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
  <path d="M4.2 12a7.8 7.8 0 1 0 2.3-5.5L4 9"/>
  <polyline points="4 4.5 4 9 8.5 9"/>
  <polyline points="12 7.5 12 12.2 15.2 14"/>
</svg>"##
        ),
        // Concentric outer ring + solid inner circle (matching Fluent record)
        "record" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none">
  <circle cx="12" cy="12" r="8.2" stroke="{hex}" stroke-width="1.8"/>
  <circle cx="12" cy="12" r="5.0" fill="{hex}"/>
</svg>"##
        ),
        // Speedometer gauge with ticks and needle (matching Fluent top_speed)
        "fps_cap" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
  <path d="M4.2 16.5a8.5 8.5 0 1 1 15.6 0"/>
  <line x1="12" y1="6.3" x2="12" y2="8.2"/>
  <line x1="7.2" y1="8.6" x2="8.4" y2="9.9"/>
  <line x1="16.8" y1="8.6" x2="15.6" y2="9.9"/>
  <line x1="5.3" y1="13.2" x2="7.0" y2="13.2"/>
  <line x1="18.7" y1="13.2" x2="17.0" y2="13.2"/>
  <line x1="12" y1="15.2" x2="16.0" y2="10.2"/>
  <circle cx="12" cy="15.2" r="1.4" fill="{hex}"/>
</svg>"##
        ),
        // Circular refresh arrow (matching Fluent refresh)
        "vsync" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
  <path d="M19.5 12a7.5 7.5 0 1 1-2.0-5.1L19.5 9"/>
  <polyline points="19.5 4.2 19.5 9 14.8 9"/>
</svg>"##
        ),
        // 3-node connected data line chart (matching Fluent data_line)
        "hud" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
  <circle cx="5.5" cy="16.2" r="2.1"/>
  <circle cx="11.2" cy="13.0" r="2.1"/>
  <circle cx="15.5" cy="14.2" r="2.1"/>
  <circle cx="18.8" cy="7.2" r="2.1"/>
  <line x1="7.3" y1="15.1" x2="9.4" y2="14.0"/>
  <line x1="13.2" y1="13.5" x2="13.5" y2="13.6"/>
  <line x1="16.4" y1="12.3" x2="17.9" y2="9.1"/>
</svg>"##
        ),
        // Folder outline (matching Fluent folder)
        "clips" | "folder" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
  <path d="M3.5 6.8a2 2 0 0 1 2-2h4.2l2 2.4h6.8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-13a2 2 0 0 1-2-2z"/>
</svg>"##
        ),
        // Microphone capsule + cradle + stand (matching icons.py QPainter fallback)
        "mic" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
  <rect x="8.8" y="3.4" width="6.4" height="10.0" rx="3.2"/>
  <path d="M6.2 10.6a5.8 5.8 0 0 0 11.6 0"/>
  <line x1="12" y1="16.4" x2="12" y2="20.2"/>
  <line x1="8.2" y1="20.2" x2="15.8" y2="20.2"/>
</svg>"##
        ),
        // Muted microphone with diagonal red slash
        "mic_off" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
  <rect x="8.8" y="3.4" width="6.4" height="10.0" rx="3.2"/>
  <path d="M6.2 10.6a5.8 5.8 0 0 0 11.6 0"/>
  <line x1="12" y1="16.4" x2="12" y2="20.2"/>
  <line x1="8.2" y1="20.2" x2="15.8" y2="20.2"/>
  <line x1="4.8" y1="4.8" x2="19.2" y2="19.2" stroke="{slash_hex}" stroke-width="2.2"/>
</svg>"##
        ),
        // Camera viewfinder (matching icons.py QPainter fallback)
        "shot" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
  <rect x="3.4" y="6.4" width="17.2" height="12.4" rx="2.1"/>
  <circle cx="12" cy="12.7" r="3.5"/>
  <path d="M8.2 6.4L9.6 4.2h4.8l1.4 2.2"/>
</svg>"##
        ),
        // 8-tooth settings gear (matching Fluent settings)
        "settings" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">
  <circle cx="12" cy="12" r="3.2"/>
  <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51h.01a1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/>
</svg>"##
        ),
        // Downward chevron (matching Presets pill & collapsed drawer indicator)
        "chevron" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
  <polyline points="5.5 8.8 12 15.2 18.5 8.8"/>
</svg>"##
        ),
        // Upward chevron (open drawer indicator)
        "chevron_up" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
  <polyline points="5.5 15.2 12 8.8 18.5 15.2"/>
</svg>"##
        ),
        // Close X
        "close" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="2.2" stroke-linecap="round">
  <line x1="6.5" y1="6.5" x2="17.5" y2="17.5"/>
  <line x1="17.5" y1="6.5" x2="6.5" y2="17.5"/>
</svg>"##
        ),
        // Keyboard / Global Hotkeys icon
        "hotkeys" => format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
  <rect x="2.8" y="5.8" width="18.4" height="12.4" rx="2.2"/>
  <line x1="6.4" y1="9.6" x2="8.0" y2="9.6"/>
  <line x1="11.2" y1="9.6" x2="12.8" y2="9.6"/>
  <line x1="16.0" y1="9.6" x2="17.6" y2="9.6"/>
  <line x1="7.2" y1="14.2" x2="16.8" y2="14.2"/>
</svg>"##
        ),
        _ => return None,
    };
    icon_loader::decode_svg_bytes(svg.as_bytes(), size_px)
}
