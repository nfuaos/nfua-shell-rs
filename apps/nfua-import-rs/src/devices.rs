//! Device discovery, stable IDs, resolution, and readiness probing matching `nfua_import/devices.py`.

use crate::gioio::{self, GioError, MountEntry};
use crate::safety;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const LOCKED_TEXT: &str = "Unlock your phone and tap Trust";
pub const LOCKED_MORE: &str = "Connected, but the phone does not share its photos yet. Unlock it; if it asks \"Trust this computer?\", tap Trust. This window tries again by itself.";

pub fn kind_text(kind: &str) -> &'static str {
    match kind {
        "phone" | "iphone" => "Phone",
        "camera" => "Camera",
        "card" => "Memory card",
        "folder" => "Folder",
        _ => "Device",
    }
}

#[derive(Debug, Clone)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub uri: String,
    pub activation_root: String,
    pub path: Option<PathBuf>,
    pub mounted: bool,
    pub locked: bool,
    pub monitor: String,
    pub fallback: Option<String>,
    pub via: Option<String>,
    pub scan_only: Option<Vec<String>>,
}

impl Device {
    pub fn public_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "kind": self.kind,
            "uri": self.uri,
            "path": self.path.as_ref().map(|p| p.to_string_lossy().into_owned()),
            "mounted": self.mounted,
            "locked": self.locked,
            "monitor": self.monitor,
            "fallback": self.fallback,
            "via": self.via,
        })
    }
}

fn local_from_file_uri(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path_part = rest.split(['?', '#']).next().unwrap_or(rest);
    let path_str = if path_part.starts_with('/') {
        gioio::percent_decode(path_part)
    } else if let Some((_, p)) = path_part.split_once('/') {
        format!("/{}", gioio::percent_decode(p))
    } else {
        return None;
    };
    Some(PathBuf::from(path_str))
}

fn is_usb_bus_host(host: &str) -> bool {
    let s = host.trim_start_matches('[').trim_end_matches(']');
    if let Some(rest) = s.strip_prefix("usb:") {
        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == ',')
    } else {
        false
    }
}

fn gphoto_id(host: &str, name: &str) -> String {
    if host.is_empty() || is_usb_bus_host(host) {
        let mut clean = String::new();
        let mut in_ws = false;
        for ch in name.trim().chars() {
            if ch.is_whitespace() {
                if !in_ws {
                    clean.push('_');
                    in_ws = true;
                }
            } else {
                clean.push(ch);
                in_ws = false;
            }
        }
        format!("gphoto2:{clean}")
    } else {
        format!("gphoto2:{host}")
    }
}

/// Extract AFC UDID from a gphoto2 PTP mobile host (`..._<24-or-40-hex-serial>`).
pub fn mobile_ptp_udid(host: &str) -> Option<String> {
    if !host.starts_with("Apple_Inc") {
        return None;
    }
    let serial = host.rsplit('_').next()?;
    let len = serial.len();
    if (len == 24 || len == 40) && serial.chars().all(|c| c.is_ascii_hexdigit()) {
        if len == 24 {
            Some(format!("{}-{}", &serial[..8], &serial[8..]))
        } else {
            Some(serial.to_string())
        }
    } else {
        None
    }
}

fn strip_afc_port(h: &str) -> &str {
    if let Some((base, port)) = h.rsplit_once(':') {
        if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
            return base;
        }
    }
    h
}

pub fn from_entry(e: &MountEntry) -> Option<Device> {
    let root = if !e.activation_root.is_empty() {
        e.activation_root.clone()
    } else {
        e.uri.clone()
    };
    let sch = gioio::scheme(&root);
    let mon = e.monitor.to_ascii_lowercase();
    let mut name = e.name.clone();
    let mut dev = Device {
        id: String::new(),
        name: String::new(),
        kind: String::new(),
        uri: if !e.uri.is_empty() { e.uri.clone() } else { root.clone() },
        activation_root: root.clone(),
        path: None,
        mounted: e.mounted,
        locked: false,
        monitor: e.monitor.clone(),
        fallback: None,
        via: None,
        scan_only: None,
    };

    if sch == "mtp" || mon == "mtp" {
        dev.kind = "phone".into();
        dev.id = format!("mtp:{}", gioio::host(&root));
    } else if sch == "afc" || mon == "afc" {
        let h = gioio::host(&root);
        let udid = strip_afc_port(&h).to_string();
        if let Some(stripped) = name.strip_prefix("Documents on ") {
            name = stripped.trim_start().to_string();
        }
        dev.kind = "iphone".into();
        dev.id = format!("afc:{udid}");
        dev.activation_root = format!("afc://{udid}/");
        dev.uri = format!("afc://{udid}/");
        dev.mounted = e.mounted && udid == h;
    } else if sch == "gphoto2" || mon == "gphoto2" {
        let h = gioio::host(&root);
        if let Some(udid) = mobile_ptp_udid(&h) {
            dev.kind = "iphone".into();
            dev.id = format!("afc:{udid}");
            dev.activation_root = format!("afc://{udid}/");
            dev.uri = format!("afc://{udid}/");
            dev.mounted = false;
            dev.fallback = Some(root);
        } else {
            dev.kind = "camera".into();
            dev.id = gphoto_id(&h, &name);
        }
    } else {
        let p = local_from_file_uri(&e.uri)?;
        if !e.mounted || !p.join("DCIM").is_dir() {
            return None;
        }
        let real = safety::resolve_realpath(&p);
        dev.kind = "card".into();
        dev.path = Some(p.clone());
        dev.uri = format!("file://{}", gioio::percent_encode_path(&p.to_string_lossy()));
        dev.id = if !e.uuid.is_empty() {
            format!("uuid:{}", e.uuid)
        } else {
            format!("path:{}", real.to_string_lossy())
        };
    }

    dev.name = if name.is_empty() {
        kind_text(&dev.kind).to_string()
    } else {
        name
    };
    Some(dev)
}

fn merge(a: &mut Device, b: Device) {
    if b.mounted && !a.mounted {
        a.mounted = true;
    }
    if b.fallback.is_some() && a.fallback.is_none() {
        a.fallback = b.fallback;
    }
    let a_weak = a.name.is_empty() || a.name == "iPhone" || a.name == kind_text("iphone");
    let b_weak = b.name.is_empty() || b.name == "iPhone" || b.name == kind_text("iphone");
    if a_weak && !b_weak {
        a.name = b.name;
    }
    if b.monitor.eq_ignore_ascii_case("afc") {
        a.monitor = b.monitor;
    }
}

pub fn discover() -> Result<Vec<Device>, GioError> {
    let entries = gioio::mounts()?;
    let mut out: Vec<Device> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for e in &entries {
        if let Some(d) = from_entry(e) {
            if let Some(&idx) = by_id.get(&d.id) {
                merge(&mut out[idx], d);
            } else {
                by_id.insert(d.id.clone(), out.len());
                out.push(d);
            }
        }
    }
    Ok(out)
}

pub fn folder_device(p: &Path) -> Device {
    let expanded = PathBuf::from(crate::settings::expand_user(&p.to_string_lossy()));
    let real = safety::resolve_realpath(&expanded);
    let name = real
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| real.to_string_lossy().into_owned());
    Device {
        id: format!("path:{}", real.to_string_lossy()),
        name,
        kind: "folder".into(),
        uri: format!("file://{}", gioio::percent_encode_path(&real.to_string_lossy())),
        activation_root: String::new(),
        path: Some(real),
        mounted: true,
        locked: false,
        monitor: String::new(),
        fallback: None,
        via: None,
        scan_only: None,
    }
}

pub fn resolve(spec: &str, devices: Option<&[Device]>) -> Option<Device> {
    let s_raw = spec.trim();
    if s_raw.is_empty() {
        return None;
    }
    let owned_devs;
    let devs: &[Device] = match devices {
        Some(d) => d,
        None => {
            owned_devs = discover().unwrap_or_default();
            &owned_devs
        }
    };

    for d in devs {
        if s_raw == d.id {
            return Some(d.clone());
        }
    }

    if let Some(rest) = s_raw.strip_prefix("gphoto2:") {
        if let Some(udid) = mobile_ptp_udid(rest) {
            let target = format!("afc:{udid}");
            for d in devs {
                if d.id == target {
                    return Some(d.clone());
                }
            }
        }
    }

    if s_raw.contains("://") {
        if let Some(loc) = local_from_file_uri(s_raw) {
            if loc.is_dir() {
                let real_loc = safety::resolve_realpath(&loc);
                for d in devs {
                    if let Some(ref dp) = d.path {
                        if safety::resolve_realpath(dp) == real_loc {
                            return Some(d.clone());
                        }
                    }
                }
                return Some(folder_device(&loc));
            }
        }
        let key = s_raw.trim_end_matches('/');
        for d in devs {
            let uris = [
                Some(d.activation_root.as_str()),
                Some(d.uri.as_str()),
                d.fallback.as_deref(),
            ];
            for u in uris.into_iter().flatten() {
                let u_trim = u.trim_end_matches('/');
                if !u_trim.is_empty()
                    && (key == u_trim || key.starts_with(&format!("{u_trim}/")))
                {
                    return Some(d.clone());
                }
            }
        }
        let mut hs = gioio::host(s_raw);
        let sch = gioio::scheme(s_raw);
        if sch == "afc" {
            hs = strip_afc_port(&hs).to_string();
        } else if sch == "gphoto2" {
            if let Some(udid) = mobile_ptp_udid(&hs) {
                hs = udid;
            }
        }
        for d in devs {
            let probe = if !d.activation_root.is_empty() {
                &d.activation_root
            } else {
                &d.uri
            };
            if gioio::host(probe) == hs {
                return Some(d.clone());
            }
        }
        return None;
    }

    let expanded = PathBuf::from(crate::settings::expand_user(s_raw));
    if expanded.is_dir() {
        let real_exp = safety::resolve_realpath(&expanded);
        for d in devs {
            if let Some(ref dp) = d.path {
                if safety::resolve_realpath(dp) == real_exp {
                    return Some(d.clone());
                }
            }
        }
        return Some(folder_device(&expanded));
    }

    let low = s_raw.to_ascii_lowercase();
    let named: Vec<&Device> = devs
        .iter()
        .filter(|d| d.name.to_ascii_lowercase() == low)
        .collect();
    if named.len() == 1 {
        return Some(named[0].clone());
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeState {
    Ready,
    Locked,
    Error(String),
}

fn has_dcim(uri: &str) -> Result<bool, GioError> {
    let entries = gioio::list_dir(uri)?;
    Ok(entries.iter().any(|t| t.is_dir && t.name == "DCIM"))
}

fn probe_afc_phone(dev: &mut Device) -> ProbeState {
    let root = if !dev.activation_root.is_empty() {
        dev.activation_root.clone()
    } else {
        dev.uri.clone()
    };
    dev.via = None;
    let mut afc_err: Option<String> = None;

    match gioio::mount(&root) {
        Ok(()) => {}
        Err(e) if e.is_locked() => {
            dev.locked = true;
            return ProbeState::Locked;
        }
        Err(_) => {}
    }
    dev.mounted = true;
    dev.uri = root.clone();

    match has_dcim(&root) {
        Ok(true) => {
            dev.locked = false;
            dev.scan_only = Some(vec!["DCIM".into()]);
            dev.via = Some("afc".into());
            return ProbeState::Ready;
        }
        Ok(false) => {
            // Trusted but locked: DCIM is not shared yet
        }
        Err(e) => {
            if e.is_locked() {
                dev.locked = true;
                return ProbeState::Locked;
            }
            afc_err = Some(e.message);
        }
    }

    if let Some(fb) = dev.fallback.clone() {
        if let Ok(true) = has_dcim(&fb) {
            dev.uri = fb;
            dev.scan_only = Some(vec!["DCIM".into()]);
            dev.via = Some("gphoto2".into());
            dev.locked = false;
            return ProbeState::Ready;
        }
    }

    if let Some(err) = afc_err {
        if dev.fallback.is_none() {
            return ProbeState::Error(err);
        }
    }
    dev.locked = true;
    ProbeState::Locked
}

pub fn probe(dev: &mut Device) -> ProbeState {
    if let Some(ref p) = dev.path {
        if p.is_dir() {
            return ProbeState::Ready;
        }
        return ProbeState::Error(format!(
            "The {} is not connected any more.",
            kind_text(&dev.kind).to_ascii_lowercase()
        ));
    }
    if dev.kind == "iphone" {
        return probe_afc_phone(dev);
    }
    let root = if !dev.activation_root.is_empty() {
        dev.activation_root.clone()
    } else {
        dev.uri.clone()
    };
    if !dev.mounted {
        if let Err(e) = gioio::mount(&root) {
            return ProbeState::Error(e.message);
        }
        dev.mounted = true;
        dev.uri = root.clone();
    }
    let target = if !dev.uri.is_empty() {
        dev.uri.clone()
    } else {
        root
    };
    if let Err(e) = gioio::list_dir(&target) {
        return ProbeState::Error(e.message);
    }
    dev.locked = false;
    ProbeState::Ready
}
