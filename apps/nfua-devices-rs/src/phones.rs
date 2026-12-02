//! Phones and cameras via GVfs (`gio mount -li`, read-only): MTP phones, AFC phones/tablets,
//! and PTP/gphoto2 cameras.
//!
//! Stand-in: `$NFUA_DEVICES_GIO_BIN` points to a folder with a stand-in `gio`.

use crate::gate;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const ENV_GIO_BIN: &str = "NFUA_DEVICES_GIO_BIN";

pub fn kind_text(kind: &str) -> &'static str {
    match kind {
        "mtp" => "Phone (media transfer)",
        "afc" => "Phone / tablet",
        "gphoto2" => "Camera (picture transfer)",
        _ => "Media device",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaDevice {
    pub name: String,
    pub kind: String,
    pub uri: String,
    pub unix_device: String,
    pub serial: String,
    pub mounted: bool,
    pub mount_uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaState {
    pub ok: bool,
    pub why: String,
    pub devices: Vec<MediaDevice>,
}

fn is_executable(p: &Path) -> bool {
    std::fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn resolve_gio() -> Result<PathBuf, String> {
    if let Ok(d) = env::var(ENV_GIO_BIN) {
        if !d.is_empty() {
            let p = Path::new(&d).join("gio");
            if !is_executable(&p) {
                return Err("no stand-in gio".to_string());
            }
            return Ok(p);
        }
    }
    if gate::in_harness() {
        return Err("inside a test harness the real gio is never run".to_string());
    }
    if let Ok(path_var) = env::var("PATH") {
        for dir in path_var.split(':') {
            if dir.is_empty() {
                continue;
            }
            let cand = Path::new(dir).join("gio");
            if is_executable(&cand) {
                return Ok(cand);
            }
        }
    }
    Err("gio is not installed".to_string())
}

fn detect_kind(type_line: &str, uri: &str) -> Option<&'static str> {
    let mon = type_line
        .find("GProxyVolumeMonitor")
        .map(|idx| {
            type_line[idx + "GProxyVolumeMonitor".len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    for &k in &["mtp", "afc", "gphoto2"] {
        if mon == k || uri.starts_with(&format!("{k}://")) {
            return Some(k);
        }
    }
    None
}

pub fn serial_of(kind: &str, uri: &str) -> String {
    let after = uri.split_once("://").map(|(_, r)| r).unwrap_or(uri);
    let host = after.split('/').next().unwrap_or("");
    match kind {
        "afc" => host.split(':').next().unwrap_or("").to_string(),
        "mtp" => host
            .rsplit_once('_')
            .map(|(_, s)| s)
            .unwrap_or(host)
            .to_string(),
        _ => String::new(),
    }
}

pub fn norm_serial(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn is_afc_per_app_doc(uri: &str) -> bool {
    let Some(rest) = uri.strip_prefix("afc://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("");
    if let Some((_, port)) = host.split_once(':') {
        !port.is_empty() && port.chars().all(|c| c.is_ascii_digit())
    } else {
        false
    }
}

#[derive(Default)]
struct RawVol {
    name: String,
    typ: String,
    unix_device: String,
    uri: String,
}

pub fn parse(text: &str) -> Vec<MediaDevice> {
    let mut vols: Vec<RawVol> = Vec::new();
    let mut mounts: HashMap<String, String> = HashMap::new();
    let mut in_vol = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("Volume(") {
            if let Some((_, name)) = trimmed.split_once("):") {
                vols.push(RawVol {
                    name: name.trim().to_string(),
                    ..Default::default()
                });
                in_vol = true;
            }
            continue;
        }
        if trimmed.starts_with("Mount(") {
            if let Some((_, rest)) = trimmed.split_once("):") {
                if let Some((_mname, uri)) = rest.rsplit_once("->") {
                    let u = uri.trim().to_string();
                    mounts.insert(u.clone(), u);
                }
            }
            in_vol = false;
            continue;
        }
        if trimmed.starts_with("Drive(") {
            in_vol = false;
            continue;
        }
        if !in_vol {
            continue;
        }
        let Some(cur) = vols.last_mut() else { continue };
        if trimmed.starts_with("Type:") {
            cur.typ = trimmed.to_string();
        } else if let Some(rest) = trimmed.strip_prefix("unix-device:") {
            cur.unix_device = rest.trim().trim_matches('\'').to_string();
        } else if let Some(rest) = trimmed.strip_prefix("activation_root=") {
            cur.uri = rest.trim().to_string();
        }
    }

    let mut out = Vec::new();
    for v in vols {
        let Some(kind) = detect_kind(&v.typ, &v.uri) else {
            continue;
        };
        if v.uri.is_empty() {
            continue;
        }
        if kind == "afc" && is_afc_per_app_doc(&v.uri) {
            continue;
        }
        let mount_uri = mounts
            .get(&v.uri)
            .cloned()
            .or_else(|| {
                mounts
                    .keys()
                    .find(|u| u.starts_with(&v.uri))
                    .cloned()
            })
            .unwrap_or_default();
        let mounted = !mount_uri.is_empty();
        let serial = serial_of(kind, &v.uri);
        out.push(MediaDevice {
            name: v.name,
            kind: kind.to_string(),
            uri: v.uri,
            unix_device: v.unix_device,
            serial,
            mounted,
            mount_uri,
        });
    }
    out
}

pub fn state() -> MediaState {
    let exe = match resolve_gio() {
        Ok(p) => p,
        Err(why) => {
            return MediaState {
                ok: false,
                why,
                devices: Vec::new(),
            };
        }
    };
    let output = match Command::new(&exe)
        .args(["mount", "-li"])
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .output()
    {
        Ok(o) => o,
        Err(e) => {
            return MediaState {
                ok: false,
                why: format!("gio did not answer: {e}"),
                devices: Vec::new(),
            };
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    MediaState {
        ok: true,
        why: String::new(),
        devices: parse(&stdout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_gio_volumes_filters_afc_docs() {
        let sample = "\
Volume(0): Phone Co Phone
  Type: GProxyVolume (GProxyVolumeMonitorMTP)
  ids:
   unix-device: '/dev/bus/usb/001/009'
  activation_root=mtp://Phone_Co_Phone_PC0001/
Mount(0): Phone Co Phone -> mtp://Phone_Co_Phone_PC0001/
Volume(1): Documents on Fruit Co Phone
  Type: GProxyVolume (GProxyVolumeMonitorAfc)
  activation_root=afc://00008110-001A2B3C0E12401E:3/
Volume(2): Fruit Co Phone
  Type: GProxyVolume (GProxyVolumeMonitorAfc)
  activation_root=afc://00008110-001A2B3C0E12401E/
Volume(3): Snap Co Camera
  Type: GProxyVolume (GProxyVolumeMonitorGPhoto2)
  ids:
   unix-device: '/dev/bus/usb/001/015'
  activation_root=gphoto2://[usb:001,015]/
";
        let devs = parse(sample);
        assert_eq!(devs.len(), 3);
        assert_eq!(devs[0].kind, "mtp");
        assert!(devs[0].mounted);
        assert_eq!(devs[0].serial, "PC0001");
        assert_eq!(devs[1].kind, "afc");
        assert_eq!(norm_serial(&devs[1].serial), "00008110001a2b3c0e12401e");
        assert_eq!(devs[2].kind, "gphoto2");
    }
}
