//! Crisp vector SVG icons matching the Fluent-style glyphs of `nfua-security`
//! rasterized at exact physical pixels via `nfua_common_rs::icon_loader::decode_svg_bytes`.

use nfua_common_rs::icon_loader::{decode_svg_bytes, IconPixmap};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconKind {
    Home,
    Firewall,
    Updates,
    Restore,
    Backup,
    Encryption,
    SecureBoot,
    Account,
    Firmware,
    Antivirus,
    Mitigations,
    StateGood,
    StateWarn,
    StateBad,
    StateOff,
    StateUnknown,
    AppShield,
    ChevronRight,
    Refresh,
}

impl IconKind {
    pub fn for_area(area: &str) -> Self {
        match area {
            "home" => Self::Home,
            "firewall" => Self::Firewall,
            "updates" => Self::Updates,
            "restore" => Self::Restore,
            "backup" => Self::Backup,
            "encryption" => Self::Encryption,
            "secureboot" => Self::SecureBoot,
            "account" => Self::Account,
            "firmware" => Self::Firmware,
            "antivirus" => Self::Antivirus,
            "mitigations" => Self::Mitigations,
            _ => Self::AppShield,
        }
    }

    pub fn for_state(state: &str) -> Self {
        match state {
            "good" => Self::StateGood,
            "warn" => Self::StateWarn,
            "bad" => Self::StateBad,
            "off" => Self::StateOff,
            _ => Self::StateUnknown,
        }
    }
}

fn svg_markup(kind: IconKind, rgb: (u8, u8, u8)) -> String {
    let hex = format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2);
    let luma = 0.2126 * (rgb.0 as f32) + 0.7152 * (rgb.1 as f32) + 0.0722 * (rgb.2 as f32);
    let inner = if luma > 128.0 { "#25272d" } else { "#ffffff" };
    let body = match kind {
        IconKind::Home => format!(
            r#"<path d="M10.7 2.8a2 2 0 0 1 2.6 0l7 6.1a2 2 0 0 1 .7 1.5V19a2 2 0 0 1-2 2h-3.5a1.5 1.5 0 0 1-1.5-1.5V15a1 1 0 0 0-1-1h-2a1 1 0 0 0-1 1v4.5A1.5 1.5 0 0 1 8.5 21H5a2 2 0 0 1-2-2v-8.6a2 2 0 0 1 .7-1.5l7-6.1z" fill="none" stroke="{hex}" stroke-width="1.75" stroke-linejoin="round" stroke-linecap="round"/>"#
        ),
        IconKind::Firewall => format!(
            r#"<path d="M12 2.2 4.2 5.4v5.8c0 5.1 3.3 8.9 7.8 10.6 4.5-1.7 7.8-5.5 7.8-10.6V5.4L12 2.2z" fill="none" stroke="{hex}" stroke-width="1.65" stroke-linejoin="round"/>
               <circle cx="12" cy="11.4" r="4.4" fill="none" stroke="{hex}" stroke-width="1.4"/>
               <ellipse cx="12" cy="11.4" rx="2.1" ry="4.4" fill="none" stroke="{hex}" stroke-width="1.25"/>
               <line x1="7.7" y1="11.4" x2="16.3" y2="11.4" stroke="{hex}" stroke-width="1.25"/>"#
        ),
        IconKind::Updates => format!(
            r#"<path d="M19.2 10.5A7.4 7.4 0 0 0 6.2 7.2M4.8 13.5a7.4 7.4 0 0 0 13 3.3" fill="none" stroke="{hex}" stroke-width="1.8" stroke-linecap="round"/>
               <polyline points="15.8,10.5 19.4,10.5 19.4,6.9" fill="none" stroke="{hex}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>
               <polyline points="8.2,13.5 4.6,13.5 4.6,17.1" fill="none" stroke="{hex}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#
        ),
        IconKind::Restore => format!(
            r#"<path d="M4.6 12a7.4 7.4 0 1 0 2.1-5.2L4.8 8.6" fill="none" stroke="{hex}" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"/>
               <polyline points="4.6,4.8 4.6,8.7 8.5,8.7" fill="none" stroke="{hex}" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"/>
               <polyline points="12,7.8 12,12.2 15.1,13.8" fill="none" stroke="{hex}" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"/>"#
        ),
        IconKind::Backup => format!(
            r#"<ellipse cx="11" cy="5.6" rx="6.5" ry="2.6" fill="none" stroke="{hex}" stroke-width="1.65"/>
               <path d="M4.5 5.6v11c0 1.4 2.9 2.6 6.5 2.6.8 0 1.5-.1 2.2-.2" fill="none" stroke="{hex}" stroke-width="1.65" stroke-linecap="round"/>
               <path d="M17.5 5.6v6.2" fill="none" stroke="{hex}" stroke-width="1.65" stroke-linecap="round"/>
               <path d="M4.5 11.1c0 1.4 2.9 2.5 6.5 2.5" fill="none" stroke="{hex}" stroke-width="1.4" stroke-linecap="round"/>
               <circle cx="17.2" cy="17.2" r="4.3" fill="{hex}"/>
               <path d="M17.2 19.4v-4.3M15.4 16.9l1.8-1.9 1.8 1.9" fill="none" stroke="{inner}" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>"#
        ),
        IconKind::Encryption => format!(
            r#"<rect x="5" y="10.2" width="14" height="10.6" rx="2.3" fill="none" stroke="{hex}" stroke-width="1.75"/>
               <path d="M8.2 10.2V7.6a3.8 3.8 0 0 1 7.6 0v2.6" fill="none" stroke="{hex}" stroke-width="1.75" stroke-linecap="round"/>
               <circle cx="12" cy="15.3" r="1.35" fill="{hex}"/>"#
        ),
        IconKind::SecureBoot => format!(
            r#"<path d="M11.4 2.4 4.2 5.4v5.5c0 4.6 2.9 8.1 7.2 9.8 1.2-.5 2.3-1.2 3.3-2.1" fill="none" stroke="{hex}" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round"/>
               <path d="M11.4 2.4l7.2 3v5.2" fill="none" stroke="{hex}" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round"/>
               <rect x="13.2" y="14.2" width="7.4" height="6.2" rx="1.4" fill="{hex}"/>
               <path d="M14.9 14.2v-1.7a2 2 0 0 1 4 0v1.7" fill="none" stroke="{hex}" stroke-width="1.6" stroke-linecap="round"/>
               <circle cx="16.9" cy="17.2" r="0.95" fill="{inner}"/>"#
        ),
        IconKind::Account => format!(
            r#"<circle cx="12" cy="7.5" r="3.8" fill="none" stroke="{hex}" stroke-width="1.75"/>
               <path d="M4.8 19.6c0-3.4 3.2-5.6 7.2-5.6s7.2 2.2 7.2 5.6a1.4 1.4 0 0 1-1.4 1.4H6.2a1.4 1.4 0 0 1-1.4-1.4z" fill="none" stroke="{hex}" stroke-width="1.75" stroke-linejoin="round"/>"#
        ),
        IconKind::Firmware => format!(
            r#"<rect x="6.5" y="6.5" width="11" height="11" rx="2" fill="none" stroke="{hex}" stroke-width="1.75"/>
               <rect x="9.6" y="9.6" width="4.8" height="4.8" rx="0.8" fill="none" stroke="{hex}" stroke-width="1.4"/>
               <path d="M9.5 3.3v3M12 3.3v3M14.5 3.3v3M9.5 17.7v3M12 17.7v3M14.5 17.7v3M3.3 9.5h3M3.3 12h3M3.3 14.5h3M17.7 9.5h3M17.7 12h3M17.7 14.5h3" stroke="{hex}" stroke-width="1.65" stroke-linecap="round"/>"#
        ),
        IconKind::Mitigations => format!(
            r#"<path d="M12 2.4 4.5 5.4v5.5c0 4.9 3.1 8.6 7.5 10.3 4.4-1.7 7.5-5.4 7.5-10.3V5.4L12 2.4z" fill="none" stroke="{hex}" stroke-width="1.65" stroke-linejoin="round"/>
               <rect x="9" y="8.8" width="6" height="6" rx="1.1" fill="none" stroke="{hex}" stroke-width="1.45"/>
               <path d="M10.7 6.8v2M13.3 6.8v2M10.7 14.8v2M13.3 14.8v2M7 10.5h2M7 13.1h2M15 10.5h2M15 13.1h2" stroke="{hex}" stroke-width="1.35" stroke-linecap="round"/>"#
        ),
        IconKind::Antivirus => format!(
            r#"<ellipse cx="12" cy="13.2" rx="4.6" ry="5.8" fill="none" stroke="{hex}" stroke-width="1.75"/>
               <path d="M9.2 8.2a2.9 2.9 0 0 1 5.6 0" fill="none" stroke="{hex}" stroke-width="1.65"/>
               <path d="M7.4 11.2h9.2M12 11.2v7.8" fill="none" stroke="{hex}" stroke-width="1.45"/>
               <path d="M9.4 5.5 7.4 3.5M14.6 5.5l2-2M7.3 10.2 4.1 8.8M7.1 13.4H3.6M7.6 16.5 4.4 18.2M16.7 10.2l3.2-1.4M16.9 13.4h3.5M16.4 16.5l3.2 1.7" fill="none" stroke="{hex}" stroke-width="1.6" stroke-linecap="round"/>"#
        ),
        IconKind::StateGood => format!(
            r#"<path d="M12 2.2 4.2 5.4v5.8c0 5.1 3.3 8.9 7.8 10.6 4.5-1.7 7.8-5.5 7.8-10.6V5.4L12 2.2z" fill="{hex}" fill-opacity="0.16" stroke="{hex}" stroke-width="1.85" stroke-linejoin="round"/>
               <polyline points="8.3,12.1 10.9,14.8 16.0,9.4" fill="none" stroke="{hex}" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"/>"#
        ),
        IconKind::StateWarn => format!(
            r#"<path d="M12 2.2 4.2 5.4v5.8c0 5.1 3.3 8.9 7.8 10.6 4.5-1.7 7.8-5.5 7.8-10.6V5.4L12 2.2z" fill="{hex}" fill-opacity="0.16" stroke="{hex}" stroke-width="1.85" stroke-linejoin="round"/>
               <line x1="12" y1="7.8" x2="12" y2="13.2" stroke="{hex}" stroke-width="2.15" stroke-linecap="round"/>
               <circle cx="12" cy="16.4" r="1.2" fill="{hex}"/>"#
        ),
        IconKind::StateBad => format!(
            r#"<path d="M12 2.2 4.2 5.4v5.8c0 5.1 3.3 8.9 7.8 10.6 4.5-1.7 7.8-5.5 7.8-10.6V5.4L12 2.2z" fill="{hex}" fill-opacity="0.18" stroke="{hex}" stroke-width="1.85" stroke-linejoin="round"/>
               <line x1="8.9" y1="8.9" x2="15.1" y2="15.1" stroke="{hex}" stroke-width="2.1" stroke-linecap="round"/>
               <line x1="15.1" y1="8.9" x2="8.9" y2="15.1" stroke="{hex}" stroke-width="2.1" stroke-linecap="round"/>"#
        ),
        IconKind::StateOff => format!(
            r#"<path d="M12 2.2 4.2 5.4v5.8c0 5.1 3.3 8.9 7.8 10.6 4.5-1.7 7.8-5.5 7.8-10.6V5.4L12 2.2z" fill="{hex}" fill-opacity="0.12" stroke="{hex}" stroke-width="1.85" stroke-linejoin="round"/>
               <circle cx="12" cy="8.2" r="1.15" fill="{hex}"/>
               <line x1="12" y1="11.2" x2="12" y2="16.4" stroke="{hex}" stroke-width="2.0" stroke-linecap="round"/>"#
        ),
        IconKind::StateUnknown => format!(
            r#"<path d="M12 2.2 4.2 5.4v5.8c0 5.1 3.3 8.9 7.8 10.6 4.5-1.7 7.8-5.5 7.8-10.6V5.4L12 2.2z" fill="{hex}" fill-opacity="0.12" stroke="{hex}" stroke-width="1.85" stroke-linejoin="round"/>
               <path d="M9.7 9.3a2.45 2.45 0 0 1 4.7.7c0 1.4-2.4 1.7-2.4 3.3" fill="none" stroke="{hex}" stroke-width="1.9" stroke-linecap="round"/>
               <circle cx="12" cy="16.4" r="1.15" fill="{hex}"/>"#
        ),
        IconKind::AppShield => format!(
            r#"<path d="M12 2.2 4.2 5.4v5.8c0 5.1 3.3 8.9 7.8 10.6 4.5-1.7 7.8-5.5 7.8-10.6V5.4L12 2.2z" fill="{hex}" fill-opacity="0.12" stroke="{hex}" stroke-width="1.8" stroke-linejoin="round"/>
               <polyline points="8.6,12.1 10.9,14.5 15.6,9.7" fill="none" stroke="{hex}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>"#
        ),
        IconKind::ChevronRight => format!(
            r#"<polyline points="9.2,5.8 15.4,12 9.2,18.2" fill="none" stroke="{hex}" stroke-width="2.0" stroke-linecap="round" stroke-linejoin="round"/>"#
        ),
        IconKind::Refresh => format!(
            r#"<path d="M19.5 11.5A7.5 7.5 0 1 0 17.6 17" fill="none" stroke="{hex}" stroke-width="2.0" stroke-linecap="round"/>
               <polyline points="15.8,11.6 19.8,11.6 19.8,7.6" fill="none" stroke="{hex}" stroke-width="2.0" stroke-linecap="round" stroke-linejoin="round"/>"#
        ),
    };
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="24" height="24">{body}</svg>"#
    )
}

type IconCacheKey = (IconKind, u32, (u8, u8, u8));

#[derive(Default)]
pub struct SecurityIcons {
    cache: HashMap<IconCacheKey, IconPixmap>,
}

impl SecurityIcons {
    pub fn new() -> Self {
        Self {
            cache: HashMap::new(),
        }
    }

    pub fn get(&mut self, kind: IconKind, size_px: u32, rgb: (u8, u8, u8)) -> Option<&IconPixmap> {
        let sz = size_px.clamp(12, 256);
        let key = (kind, sz, rgb);
        if !self.cache.contains_key(&key) {
            if self.cache.len() > 256 {
                self.cache.clear();
            }
            let svg = svg_markup(kind, rgb);
            let pix = decode_svg_bytes(svg.as_bytes(), sz)?;
            self.cache.insert(key, pix);
        }
        self.cache.get(&key)
    }
}
