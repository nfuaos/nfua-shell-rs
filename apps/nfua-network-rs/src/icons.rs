//! Crisp HiDPI SVG icon cache for every `nfua-network` icon slot.
//!
//! Uses `nfua_common_rs::icon_loader::decode_svg_bytes` (resvg) with exact Tray-Net
//! geometry for wired/Wi-Fi/airplane/disconnected slots and matching crisp vector SVGs
//! for navigation, status diagram, toolbar, and diagnostic icons.

use crate::consts as K;
use crate::model::Device;
use crate::theme::{rgb_hex, Rgb};
use nfua_common_rs::icon_loader::{decode_svg_bytes, IconPixmap};
use std::collections::HashMap;

#[derive(Default)]
pub struct NetIconCache {
    cache: HashMap<(String, u32, Rgb), IconPixmap>,
}

impl NetIconCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.cache.clear();
    }

    pub fn get(&mut self, slot: &str, phys_px: u32, color: Rgb) -> Option<&IconPixmap> {
        let sz = phys_px.clamp(12, 256);
        let key = (slot.to_string(), sz, color);
        if !self.cache.contains_key(&key) {
            if self.cache.len() > 256 {
                self.cache.clear();
            }
            let hex = rgb_hex(color);
            let svg = build_slot_svg(slot, &hex)?;
            let pix = decode_svg_bytes(svg.as_bytes(), sz)?;
            self.cache.insert(key.clone(), pix);
        }
        self.cache.get(&key)
    }
}

pub fn device_connectivity(dev: &Device) -> u32 {
    dev.ip4_connectivity.max(dev.ip6_connectivity)
}

pub fn no_internet(dev: &Device, connectivity: Option<u32>) -> bool {
    if dev.disabled || dev.state != K::ACTIVATED {
        return false;
    }
    let c = connectivity.unwrap_or_else(|| device_connectivity(dev));
    matches!(c, K::CONN_NONE | K::CONN_PORTAL | K::CONN_LIMITED)
}

pub fn device_bars(dev: &Device) -> u32 {
    if let Some(n) = dev.networks.iter().find(|n| n.connected) {
        return n.bars.min(4);
    }
    4
}

pub fn adapter_slot(dev: &Device, connectivity: Option<u32>) -> &'static str {
    if dev.usb_tether.is_some() {
        if dev.disabled || (!dev.carrier && dev.state != K::ACTIVATED) {
            return "network.adapter-usb-tether-off";
        } else if no_internet(dev, connectivity) {
            return "network.adapter-usb-tether-warn";
        } else {
            return "network.adapter-usb-tether";
        }
    }
    match dev.kind.as_str() {
        "ethernet" => {
            if dev.disabled || !dev.carrier {
                "network.adapter-ethernet-off"
            } else if no_internet(dev, connectivity) {
                "network.adapter-ethernet-warn"
            } else {
                "network.adapter-ethernet"
            }
        }
        "wifi" => {
            if dev.disabled || dev.state <= K::UNAVAILABLE {
                "network.adapter-wifi-off"
            } else if no_internet(dev, connectivity) {
                "network.adapter-wifi-warn"
            } else {
                "network.adapter-wifi"
            }
        }
        "tun" | "wireguard" | "vpn" | "ip-tunnel" => "network.adapter-vpn",
        _ => "network.adapter-other",
    }
}

pub fn link_slot(dev: Option<&Device>, connectivity: Option<u32>) -> String {
    let Some(d) = dev else {
        return "network.status-link".to_string();
    };
    if d.disabled || d.state != K::ACTIVATED {
        return "network.status-link".to_string();
    }
    if d.usb_tether.is_some() {
        return if no_internet(d, connectivity) {
            "network.adapter-usb-tether-warn".to_string()
        } else {
            "network.adapter-usb-tether".to_string()
        };
    }
    match d.kind.as_str() {
        "ethernet" => {
            if no_internet(d, connectivity) {
                "network.adapter-ethernet-warn".to_string()
            } else {
                "network.adapter-ethernet".to_string()
            }
        }
        "wifi" => {
            let n = device_bars(d).min(4);
            if no_internet(d, connectivity) {
                format!("network.wifi-{n}-warn")
            } else {
                format!("network.wifi-{n}")
            }
        }
        _ => adapter_slot(d, connectivity).to_string(),
    }
}

pub fn wifi_slot(bars: u32, security: &str) -> String {
    let n = bars.min(4);
    if matches!(security, "open" | "owe") {
        format!("network.wifi-{n}")
    } else {
        format!("network.wifi-{n}-lock")
    }
}

fn wifi_svg(bars: u32, mode: &str, color: &str) -> String {
    let op = |level: u32| if bars >= level { "1.0" } else { "0.28" };
    let cx = if mode == "plain" { "16.0" } else { "14.4" };
    let (a1, a2, a3, a4) = if mode == "plain" {
        (
            "M 12.61,22.61 A 4.8,4.8 0 0 1 19.39,22.61",
            "M 9.49,19.49 A 9.2,9.2 0 0 1 22.51,19.49",
            "M 6.38,16.38 A 13.6,13.6 0 0 1 25.62,16.38",
            "M 3.27,13.27 A 18.0,18.0 0 0 1 28.73,13.27",
        )
    } else {
        (
            "M 11.01,22.61 A 4.8,4.8 0 0 1 17.79,22.61",
            "M 7.89,19.49 A 9.2,9.2 0 0 1 20.91,19.49",
            "M 4.78,16.38 A 13.6,13.6 0 0 1 24.02,16.38",
            "M 1.67,13.27 A 18.0,18.0 0 0 1 27.13,13.27",
        )
    };
    let extra = match mode {
        "lock" => format!(
            r##"<path d="M 20.4,21.2 H 29.6 V 28.8 H 20.4 Z M 24.1,23.8 V 26.6 H 25.9 V 23.8 Z" fill="{color}" fill-rule="evenodd"/>
<polyline points="22.4,21.2 22.4,18.0 23.8,16.6 26.2,16.6 27.6,18.0 27.6,21.2" fill="none" stroke="{color}" stroke-width="1.65" stroke-linecap="butt" stroke-linejoin="miter"/>"##
        ),
        "warn" => r##"<polygon points="24.2,17.2 30.8,29.0 17.6,29.0" fill="#f59e0b" stroke="#78350f" stroke-width="0.7" stroke-linejoin="miter"/>
<line x1="24.2" y1="20.8" x2="24.2" y2="24.8" stroke="#0f172a" stroke-width="1.7" stroke-linecap="butt"/>
<rect x="23.3" y="26.0" width="1.8" height="1.8" fill="#0f172a"/>"##
            .to_string(),
        _ => String::new(),
    };
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<circle cx="{cx}" cy="26.0" r="1.9" fill="{color}" fill-opacity="{o0}"/>
<path d="{a1}" fill="none" stroke="{color}" stroke-opacity="{o1}" stroke-width="2.1" stroke-linecap="butt"/>
<path d="{a2}" fill="none" stroke="{color}" stroke-opacity="{o2}" stroke-width="2.1" stroke-linecap="butt"/>
<path d="{a3}" fill="none" stroke="{color}" stroke-opacity="{o3}" stroke-width="2.1" stroke-linecap="butt"/>
<path d="{a4}" fill="none" stroke="{color}" stroke-opacity="{o4}" stroke-width="2.1" stroke-linecap="butt"/>
{extra}
</svg>"##,
        o0 = if bars >= 1 { "1.0" } else { "0.35" },
        o1 = op(1),
        o2 = op(2),
        o3 = op(3),
        o4 = op(4),
    )
}

fn build_slot_svg(slot: &str, color: &str) -> Option<String> {
    if let Some(rest) = slot.strip_prefix("network.wifi-") {
        if let Some(digit) = rest.chars().next().and_then(|c| c.to_digit(10)) {
            if rest.ends_with("-lock") {
                return Some(wifi_svg(digit, "lock", color));
            }
            if rest.ends_with("-warn") {
                return Some(wifi_svg(digit, "warn", color));
            }
            if rest.len() == 1 {
                return Some(wifi_svg(digit, "plain", color));
            }
        }
    }

    let raw = match slot {
        "network.nav-ethernet" | "network.adapter-ethernet" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="1.8" stroke-linecap="butt" stroke-linejoin="miter">
<polyline points="10.4,12.8 10.4,4.8 28.4,4.8 28.4,19.2 15.0,19.2"/>
<line x1="19.4" y1="19.2" x2="19.4" y2="24.2"/>
<line x1="15.6" y1="24.2" x2="23.2" y2="24.2"/>
<rect x="3.6" y="15.2" width="8.0" height="8.4"/>
<line x1="6.3" y1="15.2" x2="6.3" y2="18.2" stroke-width="1.3"/>
<line x1="8.9" y1="15.2" x2="8.9" y2="18.2" stroke-width="1.3"/>
<line x1="7.6" y1="23.6" x2="7.6" y2="28.0"/>
</g></svg>"##
        }
        "network.adapter-ethernet-warn" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="1.8" stroke-linecap="butt" stroke-linejoin="miter">
<polyline points="10.4,12.8 10.4,4.8 28.4,4.8 28.4,18.4"/>
<line x1="15.0" y1="19.2" x2="23.2" y2="19.2"/>
<line x1="19.4" y1="19.2" x2="19.4" y2="24.2"/>
<line x1="15.6" y1="24.2" x2="20.6" y2="24.2"/>
<rect x="3.6" y="15.2" width="8.0" height="8.4"/>
<line x1="6.3" y1="15.2" x2="6.3" y2="18.2" stroke-width="1.3"/>
<line x1="8.9" y1="15.2" x2="8.9" y2="18.2" stroke-width="1.3"/>
<line x1="7.6" y1="23.6" x2="7.6" y2="28.0"/>
</g>
<polygon points="25.0,18.0 30.8,29.0 19.2,29.0" fill="#f59e0b" stroke="#78350f" stroke-width="0.7" stroke-linejoin="miter"/>
<line x1="25.0" y1="21.4" x2="25.0" y2="25.0" stroke="#0f172a" stroke-width="1.6" stroke-linecap="butt"/>
<rect x="24.2" y="26.1" width="1.6" height="1.6" fill="#0f172a"/>
</svg>"##
        }
        "network.adapter-ethernet-off" | "network.adapter-wifi-off" | "network.status-link" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="1.8" stroke-linecap="butt" stroke-linejoin="miter">
<polyline points="10.4,12.8 10.4,4.8 28.4,4.8 28.4,18.2"/>
<line x1="15.0" y1="19.2" x2="22.4" y2="19.2"/>
<line x1="19.4" y1="19.2" x2="19.4" y2="24.2"/>
<line x1="15.6" y1="24.2" x2="19.6" y2="24.2"/>
<rect x="3.6" y="15.2" width="8.0" height="8.4"/>
<line x1="6.3" y1="15.2" x2="6.3" y2="18.2" stroke-width="1.3"/>
<line x1="8.9" y1="15.2" x2="8.9" y2="18.2" stroke-width="1.3"/>
<line x1="7.6" y1="23.6" x2="7.6" y2="28.0"/>
</g>
<circle cx="25.0" cy="24.2" r="5.2" fill="#ef4444" stroke="#7f1d1d" stroke-width="0.7"/>
<line x1="22.6" y1="21.8" x2="27.4" y2="26.6" stroke="#ffffff" stroke-width="1.75" stroke-linecap="butt"/>
<line x1="27.4" y1="21.8" x2="22.6" y2="26.6" stroke="#ffffff" stroke-width="1.75" stroke-linecap="butt"/>
</svg>"##
        }
        "network.nav-wifi" | "network.adapter-wifi" => return Some(wifi_svg(4, "plain", color)),
        "network.adapter-wifi-warn" => return Some(wifi_svg(4, "warn", color)),
        "network.nav-airplane" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<polygon points="16.0,3.2 18.0,9.8 28.4,17.8 28.4,20.8 18.0,16.4 17.6,23.8 21.6,26.8 21.6,28.8 16.0,27.0 10.4,28.8 10.4,26.8 14.4,23.8 14.0,16.4 3.6,20.8 3.6,17.8 14.0,9.8" fill="COLOR"/>
</svg>"##
        }
        "network.nav-status" | "network.status-internet" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="2.0">
<circle cx="16" cy="16" r="12.5"/>
<ellipse cx="16" cy="16" rx="6.2" ry="12.5"/>
<line x1="3.8" y1="16" x2="28.2" y2="16"/>
<path d="M 6.0,9.8 Q 16,12.2 26.0,9.8"/>
<path d="M 6.0,22.2 Q 16,19.8 26.0,22.2"/>
</g></svg>"##
        }
        "network.status-no-internet" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="2.0">
<circle cx="16" cy="16" r="12.5"/>
<ellipse cx="16" cy="16" rx="6.2" ry="12.5"/>
<line x1="3.8" y1="16" x2="28.2" y2="16"/>
<line x1="4.5" y1="4.5" x2="27.5" y2="27.5" stroke-width="2.4"/>
</g></svg>"##
        }
        "network.status-pc" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="2.0" stroke-linejoin="round">
<rect x="3.5" y="5.5" width="25.0" height="17.0" rx="2.0"/>
<line x1="16.0" y1="22.5" x2="16.0" y2="27.0"/>
<line x1="10.0" y1="27.0" x2="22.0" y2="27.0" stroke-linecap="round"/>
</g></svg>"##
        }
        "network.nav-hotspot" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="2.0">
<circle cx="23.5" cy="7.5" r="3.2"/>
<circle cx="8.5" cy="16.0" r="3.2"/>
<circle cx="23.5" cy="24.5" r="3.2"/>
<line x1="11.3" y1="14.4" x2="20.7" y2="9.1"/>
<line x1="11.3" y1="17.6" x2="20.7" y2="22.9"/>
</g></svg>"##
        }
        "network.nav-vpn" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<path d="M 16,3.5 L 26.5,7.2 V 14.5 C 26.5,21.5 21.8,26.6 16,28.8 C 10.2,26.6 5.5,21.5 5.5,14.5 V 7.2 Z" fill="none" stroke="COLOR" stroke-width="2.0" stroke-linejoin="round"/>
<rect x="17.5" y="18.0" width="10.0" height="8.5" rx="1.2" fill="COLOR"/>
<path d="M 19.7,18.0 V 15.6 A 2.8,2.8 0 0 1 25.3,15.6 V 18.0" fill="none" stroke="COLOR" stroke-width="1.8"/>
</svg>"##
        }
        "network.nav-proxy" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="1.8">
<circle cx="14.5" cy="14.5" r="10.5"/>
<ellipse cx="14.5" cy="14.5" rx="5.0" ry="10.5"/>
<line x1="4.2" y1="14.5" x2="24.8" y2="14.5"/>
</g>
<rect x="17.5" y="18.0" width="11.0" height="8.0" rx="1.0" fill="COLOR"/>
<line x1="23.0" y1="26.0" x2="23.0" y2="29.0" stroke="COLOR" stroke-width="2.0"/>
<line x1="19.5" y1="29.0" x2="26.5" y2="29.0" stroke="COLOR" stroke-width="2.0"/>
</svg>"##
        }
        "network.adapter-vpn" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<rect x="6.5" y="14.0" width="19.0" height="14.0" rx="2.0" fill="none" stroke="COLOR" stroke-width="2.0"/>
<path d="M 10.5,14.0 V 10.0 A 5.5,5.5 0 0 1 21.5,10.0 V 14.0" fill="none" stroke="COLOR" stroke-width="2.0"/>
<circle cx="16.0" cy="21.0" r="2.0" fill="COLOR"/>
</svg>"##
        }
        "network.adapter-usb-tether" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="1.9" stroke-linecap="butt" stroke-linejoin="miter">
<rect x="8.5" y="3.2" width="15.0" height="22.8" rx="2.0"/>
<line x1="13.2" y1="6.4" x2="18.8" y2="6.4" stroke-width="1.5"/>
<circle cx="16.0" cy="22.8" r="1.1" fill="COLOR" stroke="none"/>
<line x1="16.0" y1="26.0" x2="16.0" y2="30.2"/>
<line x1="12.6" y1="29.2" x2="19.4" y2="29.2" stroke-width="1.5"/>
</g></svg>"##
        }
        "network.adapter-usb-tether-warn" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="1.9" stroke-linecap="butt" stroke-linejoin="miter">
<rect x="6.5" y="3.2" width="14.5" height="22.8" rx="2.0"/>
<line x1="11.0" y1="6.4" x2="16.5" y2="6.4" stroke-width="1.5"/>
<line x1="13.8" y1="26.0" x2="13.8" y2="30.0"/>
</g>
<polygon points="24.6,17.8 30.8,29.0 18.4,29.0" fill="#f59e0b" stroke="#78350f" stroke-width="0.7" stroke-linejoin="miter"/>
<line x1="24.6" y1="21.2" x2="24.6" y2="25.0" stroke="#0f172a" stroke-width="1.6" stroke-linecap="butt"/>
<rect x="23.8" y="26.1" width="1.6" height="1.6" fill="#0f172a"/>
</svg>"##
        }
        "network.adapter-usb-tether-off" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="1.9" stroke-linecap="butt" stroke-linejoin="miter">
<rect x="6.5" y="3.2" width="14.5" height="22.8" rx="2.0"/>
<line x1="11.0" y1="6.4" x2="16.5" y2="6.4" stroke-width="1.5"/>
<line x1="13.8" y1="26.0" x2="13.8" y2="30.0"/>
</g>
<circle cx="24.6" cy="24.2" r="5.2" fill="#ef4444" stroke="#7f1d1d" stroke-width="0.7"/>
<line x1="22.2" y1="21.8" x2="27.0" y2="26.6" stroke="#ffffff" stroke-width="1.75" stroke-linecap="butt"/>
<line x1="27.0" y1="21.8" x2="22.2" y2="26.6" stroke="#ffffff" stroke-width="1.75" stroke-linecap="butt"/>
</svg>"##
        }
        "network.adapter-other" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="2.0">
<rect x="4.0" y="16.5" width="24.0" height="9.5" rx="2.0"/>
<line x1="10.0" y1="16.5" x2="10.0" y2="7.5"/>
<line x1="22.0" y1="16.5" x2="22.0" y2="7.5"/>
<circle cx="9.5" cy="21.2" r="1.2" fill="COLOR"/>
<circle cx="14.5" cy="21.2" r="1.2" fill="COLOR"/>
</g></svg>"##
        }
        "network.wifi-hidden" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<path d="M 7.0,16.5 A 12.0,12.0 0 0 1 25.0,16.5" fill="none" stroke="COLOR" stroke-width="2.1"/>
<path d="M 10.5,20.0 A 7.2,7.2 0 0 1 21.5,20.0" fill="none" stroke="COLOR" stroke-width="2.1"/>
<circle cx="22.5" cy="23.5" r="3.4" fill="none" stroke="COLOR" stroke-width="1.9"/>
<circle cx="22.5" cy="23.5" r="1.2" fill="COLOR"/>
</svg>"##
        }
        "network.show-key" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<path d="M 3.0,16.0 Q 16.0,6.5 29.0,16.0 Q 16.0,25.5 3.0,16.0 Z" fill="none" stroke="COLOR" stroke-width="2.1"/>
<circle cx="16.0" cy="16.0" r="4.0" fill="none" stroke="COLOR" stroke-width="2.0"/>
</svg>"##
        }
        "network.warning" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<path d="M 16.0,4.0 L 29.0,27.0 H 3.0 Z" fill="none" stroke="COLOR" stroke-width="2.2" stroke-linejoin="round"/>
<line x1="16.0" y1="12.0" x2="16.0" y2="19.5" stroke="COLOR" stroke-width="2.3" stroke-linecap="round"/>
<circle cx="16.0" cy="23.2" r="1.4" fill="COLOR"/>
</svg>"##
        }
        "network.ok" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<circle cx="16.0" cy="16.0" r="12.5" fill="none" stroke="COLOR" stroke-width="2.0"/>
<polyline points="10.0,16.5 14.2,20.8 22.5,11.8" fill="none" stroke="COLOR" stroke-width="2.3" stroke-linecap="round" stroke-linejoin="round"/>
</svg>"##
        }
        "network.fail" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<circle cx="16.0" cy="16.0" r="12.5" fill="none" stroke="COLOR" stroke-width="2.0"/>
<line x1="11.2" y1="11.2" x2="20.8" y2="20.8" stroke="COLOR" stroke-width="2.3" stroke-linecap="round"/>
<line x1="20.8" y1="11.2" x2="11.2" y2="20.8" stroke="COLOR" stroke-width="2.3" stroke-linecap="round"/>
</svg>"##
        }
        "network.tool-disable" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="2.0" stroke-linecap="round">
<path d="M 19.5,6.5 L 25.5,12.5 L 21.5,16.5 L 15.5,10.5 Z"/>
<line x1="23.5" y1="4.5" x2="21.0" y2="7.0"/>
<line x1="27.5" y1="8.5" x2="25.0" y2="11.0"/>
<path d="M 6.5,19.5 L 12.5,25.5 L 16.5,21.5 L 10.5,15.5 Z"/>
<line x1="4.5" y1="27.5" x2="9.5" y2="22.5"/>
<line x1="5.0" y1="5.0" x2="27.0" y2="27.0"/>
</g></svg>"##
        }
        "network.tool-diagnose" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="2.0" stroke-linecap="round">
<path d="M 7.0,5.0 V 14.0 A 6.5,6.5 0 0 0 20.0,14.0 V 5.0"/>
<path d="M 13.5,20.5 V 23.0 A 5.5,5.5 0 0 0 24.5,23.0 V 16.5"/>
<circle cx="24.5" cy="14.0" r="2.5"/>
</g></svg>"##
        }
        "network.tool-rename" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<g fill="none" stroke="COLOR" stroke-width="2.0" stroke-linecap="round">
<line x1="15.0" y1="5.0" x2="15.0" y2="27.0"/>
<line x1="11.5" y1="5.0" x2="18.5" y2="5.0"/>
<line x1="11.5" y1="27.0" x2="18.5" y2="27.0"/>
<rect x="4.5" y="10.0" width="7.5" height="12.0" rx="1.5"/>
<rect x="18.0" y="10.0" width="9.5" height="12.0" rx="1.5"/>
</g></svg>"##
        }
        "network.tool-status" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<circle cx="16.0" cy="16.0" r="12.5" fill="none" stroke="COLOR" stroke-width="2.0"/>
<line x1="16.0" y1="14.5" x2="16.0" y2="22.5" stroke="COLOR" stroke-width="2.2" stroke-linecap="round"/>
<circle cx="16.0" cy="10.2" r="1.4" fill="COLOR"/>
</svg>"##
        }
        "network.tool-properties" => {
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32" width="32" height="32">
<circle cx="16.0" cy="16.0" r="5.0" fill="none" stroke="COLOR" stroke-width="2.0"/>
<circle cx="16.0" cy="16.0" r="10.5" fill="none" stroke="COLOR" stroke-width="2.2" stroke-dasharray="4.2 4.0"/>
</svg>"##
        }
        _ => return None,
    };
    Some(raw.replace("COLOR", color))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_all_slots_rasterize() {
        let mut cache = NetIconCache::new();
        for slot in [
            "network.nav-status",
            "network.nav-ethernet",
            "network.nav-wifi",
            "network.nav-airplane",
            "network.nav-hotspot",
            "network.nav-vpn",
            "network.nav-proxy",
            "network.status-pc",
            "network.status-link",
            "network.status-internet",
            "network.status-no-internet",
            "network.adapter-ethernet",
            "network.adapter-ethernet-warn",
            "network.adapter-ethernet-off",
            "network.adapter-wifi",
            "network.adapter-wifi-warn",
            "network.adapter-wifi-off",
            "network.adapter-vpn",
            "network.adapter-usb-tether",
            "network.adapter-usb-tether-warn",
            "network.adapter-usb-tether-off",
            "network.adapter-other",
            "network.wifi-4",
            "network.wifi-2-lock",
            "network.wifi-3-warn",
            "network.wifi-hidden",
            "network.show-key",
            "network.warning",
            "network.ok",
            "network.fail",
            "network.tool-disable",
            "network.tool-diagnose",
            "network.tool-rename",
            "network.tool-status",
            "network.tool-properties",
        ] {
            let pix = cache
                .get(slot, 32, (255, 255, 255))
                .unwrap_or_else(|| panic!("slot {slot} failed"));
            assert_eq!(pix.w, 32);
            assert_eq!(pix.h, 32);
            assert!(pix.rgba.as_chunks::<4>().0.iter().any(|p| p[3] > 0));
        }
    }
}
