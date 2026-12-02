//! Read-only, wake-free hardware detection (1:1 with `nfua_hwsetup/detect.py`
//! and `nfua_common/gpu.py`).
//!
//! Every path is read under `$NFUA_SYSROOT` (default `"/"`). PCI config space is
//! never read, and sleeping cards (`suspended` / `suspending` / `error`) have no
//! extra device or connector files read.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::automation::{realpath, EnvMap};

pub const PANEL_TYPES: &[&str] = &["eDP", "LVDS", "DSI"];
pub const IGPU_DRIVERS: &[&str] = &["i915", "xe", "amdgpu"];
pub const DGPU_DRIVERS: &[&str] = &["amdgpu", "radeon", "nouveau", "nvidia"];
pub const MESA_DGPU_DRIVERS: &[&str] = &["amdgpu", "radeon", "nouveau"];

const REAL_GPU_DRIVERS: &[&str] = &["nvidia", "amdgpu", "radeon", "i915", "xe", "nouveau"];
const NOT_USABLE_DRIVERS: &[&str] = &[
    "simpledrm",
    "efidrm",
    "vesadrm",
    "virtio_gpu",
    "virtio-gpu",
    "vmwgfx",
    "qxl",
    "bochs-drm",
    "bochs",
    "cirrus",
    "cirrus-qemu",
    "hyperv_drm",
];

pub fn laptop_chassis_name(chassis: i32) -> Option<&'static str> {
    match chassis {
        8 => Some("portable"),
        9 => Some("laptop"),
        10 => Some("notebook"),
        11 => Some("hand held"),
        14 => Some("sub notebook"),
        30 => Some("tablet"),
        31 => Some("convertible"),
        32 => Some("detachable"),
        _ => None,
    }
}

pub fn sysroot(env: &EnvMap) -> String {
    env.get("NFUA_SYSROOT")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| "/".to_string())
}

pub fn sp(env: &EnvMap, rel: &str) -> PathBuf {
    let base = sysroot(env);
    let trimmed = rel.trim_start_matches('/');
    Path::new(&base).join(trimmed)
}

pub fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn vendor_name(vid: &str) -> &'static str {
    match vid {
        "0x10de" => "nvidia",
        "0x1002" => "amd",
        "0x8086" => "intel",
        _ => "other",
    }
}

fn asleep_state(runtime_status: Option<&str>) -> &'static str {
    match runtime_status.unwrap_or("") {
        "suspended" | "suspending" => "powered down",
        "error" => "unavailable",
        _ => "",
    }
}

pub fn is_pci_addr(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 12 {
        return false;
    }
    b[4] == b':'
        && b[7] == b':'
        && b[10] == b'.'
        && b[0..4].iter().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        && b[5..7].iter().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        && b[8..10].iter().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        && (b'0'..=b'7').contains(&b[11])
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BridgeInfo {
    pub slot: String,
    pub class: String,
    pub bridge: bool,
    pub vendor_id: Option<String>,
    pub device_id: Option<String>,
    pub power_control: Option<String>,
    pub runtime_status: Option<String>,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LaptopInfo {
    pub chassis: Option<i32>,
    pub chassis_name: Option<String>,
    pub batteries: Vec<String>,
    pub laptop: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CardEntry {
    pub card: String,
    pub driver: String,
    pub vendor: String,
    pub vendor_id: Option<String>,
    pub device_id: Option<String>,
    pub slot: Option<String>,
    pub render: Option<String>,
    pub boot_vga: bool,
    pub power: Option<String>,
    pub state: String,
    pub render_present: bool,
    pub real_gpu: bool,
    pub connectors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IgpuInfo {
    pub card: String,
    pub driver: String,
    pub vendor: String,
    pub vendor_id: Option<String>,
    pub device_id: Option<String>,
    pub slot: Option<String>,
    pub render: Option<String>,
    pub boot_vga: bool,
    pub power: Option<String>,
    pub state: String,
    pub render_present: bool,
    pub panel: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DgpuInfo {
    pub card: String,
    pub driver: String,
    pub vendor: String,
    pub vendor_id: Option<String>,
    pub device_id: Option<String>,
    pub slot: Option<String>,
    pub render: Option<String>,
    pub boot_vga: bool,
    pub power: Option<String>,
    pub state: String,
    pub render_present: bool,
    pub outputs: Vec<String>,
    pub outputs_in_use: Vec<String>,
    pub offload: String,
    pub bridge: Option<BridgeInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HybridReport {
    pub verdict: String,
    pub reason: String,
    pub family: String,
    pub laptop: LaptopInfo,
    pub cards: Vec<CardEntry>,
    pub igpu: Option<IgpuInfo>,
    pub dgpus: Vec<DgpuInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PhysicalNic {
    pub name: String,
    pub kind: String,
    pub operstate: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NicReport {
    pub physical: Vec<PhysicalNic>,
    #[serde(rename = "virtual")]
    pub virtual_nics: Vec<String>,
    pub count: usize,
    pub ip_brief: Option<String>,
    pub wifi_phys: Vec<String>,
    pub networkmanager: bool,
    pub sysctl: BTreeMap<String, Option<String>>,
}

#[derive(Debug, Clone)]
struct RawCard {
    card: String,
    index: u32,
    path: PathBuf,
    vendor: String,
    vendor_id: Option<String>,
    device_id: Option<String>,
    driver: String,
    slot: Option<String>,
    boot_vga: bool,
    render: Option<String>,
    power: Option<String>,
    state: String,
    real_gpu: bool,
}

fn parse_card_index(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("card")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

fn read_cards(env: &EnvMap) -> Vec<RawCard> {
    let base = sp(env, "sys/class/drm");
    let Ok(rd) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(index) = parse_card_index(&name) else {
            continue;
        };
        let card_dir = base.join(&name);
        let dev = card_dir.join("device");

        // Wake-free: read runtime_status FIRST.
        let power = read_trimmed(&dev.join("power").join("runtime_status"));
        let state = asleep_state(power.as_deref()).to_string();

        let vid = read_trimmed(&dev.join("vendor"))
            .map(|s| s.to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let did = read_trimmed(&dev.join("device"))
            .map(|s| s.to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let mut ue = BTreeMap::new();
        if let Ok(text) = fs::read_to_string(dev.join("uevent")) {
            for line in text.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    ue.insert(k.trim().to_string(), v.trim().to_string());
                }
            }
        }

        let driver = fs::read_link(dev.join("driver"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .or_else(|| ue.get("DRIVER").cloned())
            .unwrap_or_default();

        let vendor = vendor_name(vid.as_deref().unwrap_or("")).to_string();
        let slot = ue
            .get("PCI_SLOT_NAME")
            .map(|s| s.to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let mut renders: Vec<String> = fs::read_dir(dev.join("drm"))
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("renderD"))
            .collect();
        renders.sort();
        let render = renders.first().map(|r| format!("/dev/dri/{r}"));

        let boot_vga = read_trimmed(&dev.join("boot_vga")).as_deref() == Some("1");
        let usable = !driver.is_empty() && !NOT_USABLE_DRIVERS.contains(&driver.as_str());
        let real_gpu = usable
            && REAL_GPU_DRIVERS.contains(&driver.as_str())
            && matches!(vendor.as_str(), "nvidia" | "amd" | "intel");

        out.push(RawCard {
            card: name,
            index,
            path: card_dir,
            vendor,
            vendor_id: vid,
            device_id: did,
            driver,
            slot,
            boot_vga,
            render,
            power,
            state,
            real_gpu,
        });
    }
    out.sort_by_key(|c| c.index);
    out
}

/// Connectors `(name, type)` from `sys/class/drm` folder listing alone (wake-free).
pub fn connectors(env: &EnvMap, card: &str) -> Vec<(String, String)> {
    let base = sp(env, "sys/class/drm");
    let Ok(rd) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let prefix = format!("{card}-");
    let mut names: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(&prefix))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|n| {
            let conn = n[prefix.len()..].to_string();
            let ctype = strip_trailing_dash_digits(&conn);
            (conn, ctype)
        })
        .collect()
}

fn strip_trailing_dash_digits(s: &str) -> String {
    if let Some(pos) = s.rfind('-') {
        let tail = &s[pos + 1..];
        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            return s[..pos].to_string();
        }
    }
    s.to_string()
}

/// PCI parent bridge from sysfs path (wake-free: never reads config space).
pub fn pci_parent(env: &EnvMap, slot: Option<&str>) -> Option<BridgeInfo> {
    let slot = slot?;
    let dev_link = sp(env, &format!("sys/bus/pci/devices/{slot}"));
    let real = realpath(&dev_link);
    if !real.is_dir() {
        return None;
    }
    let up = real.parent()?;
    let name = up.file_name()?.to_string_lossy().into_owned();
    if !is_pci_addr(&name) {
        return None;
    }
    let cls = read_trimmed(&up.join("class"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let bridge = cls.starts_with("0x0604");
    let vendor_id = read_trimmed(&up.join("vendor"))
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let device_id = read_trimmed(&up.join("device"))
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let power_control = read_trimmed(&up.join("power").join("control"));
    let runtime_status = read_trimmed(&up.join("power").join("runtime_status"));
    Some(BridgeInfo {
        slot: name.clone(),
        class: cls,
        bridge,
        vendor_id,
        device_id,
        power_control,
        runtime_status,
        path: format!("/sys/bus/pci/devices/{name}"),
    })
}

fn driver_family(cards: &[RawCard]) -> &'static str {
    let real: Vec<&RawCard> = cards.iter().filter(|c| c.real_gpu).collect();
    if real.is_empty() {
        return "none";
    }
    let nv = real.iter().filter(|c| c.driver == "nvidia").count();
    if nv == 0 {
        "mesa"
    } else if nv < real.len() {
        "hybrid"
    } else {
        "nvidia"
    }
}

/// True when the card is currently asleep (fresh, wake-free read).
fn card_asleep(c: &RawCard) -> bool {
    let st = read_trimmed(&c.path.join("device").join("power").join("runtime_status"));
    !asleep_state(st.as_deref()).is_empty()
}

fn output_in_use(env: &EnvMap, c: &RawCard, name: &str) -> bool {
    if card_asleep(c) {
        return false;
    }
    let p = sp(env, &format!("sys/class/drm/{}-{name}/enabled", c.card));
    read_trimmed(&p).as_deref() == Some("enabled")
}

pub fn render_present(env: &EnvMap, node: Option<&str>) -> bool {
    match node {
        Some(n) if n.starts_with("/dev/dri/renderD") => sp(env, n).exists(),
        _ => false,
    }
}

pub fn laptop(env: &EnvMap) -> LaptopInfo {
    let chassis = read_trimmed(&sp(env, "sys/class/dmi/id/chassis_type"))
        .and_then(|s| s.parse::<i32>().ok());
    let chassis_name = chassis.and_then(laptop_chassis_name).map(str::to_string);
    let base = sp(env, "sys/class/power_supply");
    let mut names: Vec<String> = fs::read_dir(&base)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut batteries = Vec::new();
    for n in names {
        let d = base.join(&n);
        if read_trimmed(&d.join("type")).as_deref() == Some("Battery")
            && read_trimmed(&d.join("scope")).as_deref() != Some("Device")
        {
            batteries.push(n);
        }
    }
    let is_laptop = chassis_name.is_some() || !batteries.is_empty();
    LaptopInfo {
        chassis,
        chassis_name,
        batteries,
        laptop: is_laptop,
    }
}

pub fn hybrid(env: &EnvMap) -> HybridReport {
    let cs = read_cards(env);
    let real: Vec<&RawCard> = cs.iter().filter(|c| c.real_gpu).collect();
    let lap = laptop(env);
    let family = driver_family(&cs).to_string();

    let cards: Vec<CardEntry> = cs
        .iter()
        .map(|c| CardEntry {
            card: c.card.clone(),
            driver: c.driver.clone(),
            vendor: c.vendor.clone(),
            vendor_id: c.vendor_id.clone(),
            device_id: c.device_id.clone(),
            slot: c.slot.clone(),
            render: c.render.clone(),
            boot_vga: c.boot_vga,
            power: c.power.clone(),
            state: c.state.clone(),
            render_present: render_present(env, c.render.as_deref()),
            real_gpu: c.real_gpu,
            connectors: connectors(env, &c.card).into_iter().map(|(n, _)| n).collect(),
        })
        .collect();

    let desc = if real.is_empty() {
        "none".to_string()
    } else {
        real.iter()
            .map(|c| {
                format!(
                    "{} on {}",
                    c.card,
                    if c.driver.is_empty() {
                        "no driver"
                    } else {
                        c.driver.as_str()
                    }
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };

    let mut out = HybridReport {
        verdict: "none".to_string(),
        reason: String::new(),
        family,
        laptop: lap.clone(),
        cards,
        igpu: None,
        dgpus: Vec::new(),
    };

    if real.len() < 2 {
        out.reason = if real.is_empty() {
            "no graphics processor found: nothing to do".to_string()
        } else {
            format!("one graphics processor ({desc}): not a hybrid laptop, nothing to do")
        };
        return out;
    }

    let panel_cards: Vec<&RawCard> = real
        .iter()
        .copied()
        .filter(|c| {
            IGPU_DRIVERS.contains(&c.driver.as_str())
                && connectors(env, &c.card)
                    .iter()
                    .any(|(_, t)| PANEL_TYPES.contains(&t.as_str()))
        })
        .collect();

    if panel_cards.is_empty() {
        out.reason = format!(
            "{} graphics processors ({desc}) but none drives a built-in panel (eDP / LVDS / DSI): \
             not a hybrid laptop, nothing to do",
            real.len()
        );
        return out;
    }

    let ig = panel_cards[0];
    let dg: Vec<&RawCard> = real
        .iter()
        .copied()
        .filter(|c| c.card != ig.card && DGPU_DRIVERS.contains(&c.driver.as_str()))
        .collect();

    if dg.is_empty() {
        out.reason = format!(
            "the second graphics processor is on no discrete-GPU driver ({desc}): nothing to do"
        );
        return out;
    }

    if !lap.laptop {
        let ch = lap
            .chassis
            .map(|v| v.to_string())
            .unwrap_or_else(|| "None".to_string());
        out.reason = format!(
            "an integrated GPU drives a built-in panel next to a discrete one, but this is not a \
             laptop (chassis type {ch}, no battery): nothing to do"
        );
        return out;
    }

    let ig_panel: Vec<String> = connectors(env, &ig.card)
        .into_iter()
        .filter(|(_, t)| PANEL_TYPES.contains(&t.as_str()))
        .map(|(n, _)| n)
        .collect();

    let igpu = IgpuInfo {
        card: ig.card.clone(),
        driver: ig.driver.clone(),
        vendor: ig.vendor.clone(),
        vendor_id: ig.vendor_id.clone(),
        device_id: ig.device_id.clone(),
        slot: ig.slot.clone(),
        render: ig.render.clone(),
        boot_vga: ig.boot_vga,
        power: ig.power.clone(),
        state: ig.state.clone(),
        render_present: render_present(env, ig.render.as_deref()),
        panel: ig_panel.clone(),
    };

    let mut dgpus = Vec::new();
    for c in &dg {
        let conns: Vec<String> = connectors(env, &c.card).into_iter().map(|(n, _)| n).collect();
        let in_use: Vec<String> = conns
            .iter()
            .filter(|n| output_in_use(env, c, n))
            .cloned()
            .collect();
        let offload = if MESA_DGPU_DRIVERS.contains(&c.driver.as_str()) {
            "render node (DRI_PRIME=1)".to_string()
        } else {
            "PRIME render offload (prime-run <program>)".to_string()
        };
        let bridge = pci_parent(env, c.slot.as_deref());
        dgpus.push(DgpuInfo {
            card: c.card.clone(),
            driver: c.driver.clone(),
            vendor: c.vendor.clone(),
            vendor_id: c.vendor_id.clone(),
            device_id: c.device_id.clone(),
            slot: c.slot.clone(),
            render: c.render.clone(),
            boot_vga: c.boot_vga,
            power: c.power.clone(),
            state: c.state.clone(),
            render_present: render_present(env, c.render.as_deref()),
            outputs: conns,
            outputs_in_use: in_use,
            offload,
            bridge,
        });
    }

    let dg_desc = dg
        .iter()
        .map(|c| format!("{} on {}", c.card, c.driver))
        .collect::<Vec<_>>()
        .join(", ");

    out.verdict = "hybrid".to_string();
    out.reason = format!(
        "hybrid laptop: {} on {} drives the panel ({}), discrete {dg_desc}",
        ig.card,
        ig.driver,
        ig_panel.join(", ")
    );
    out.igpu = Some(igpu);
    out.dgpus = dgpus;
    out
}

pub fn is_nvidia_hybrid(h: &HybridReport) -> bool {
    h.verdict == "hybrid"
        && h.dgpus
            .iter()
            .any(|d| !MESA_DGPU_DRIVERS.contains(&d.driver.as_str()))
}

pub fn pci_tag(slot: &str) -> String {
    let replaced: String = slot
        .chars()
        .map(|c| if c == ':' || c == '.' { '_' } else { c })
        .collect();
    format!("pci-{replaced}")
}

/// Network interfaces from `sys/class/net` + `sys/class/ieee80211` + sysctl ARP values.
pub fn nics(env: &EnvMap, allow_ip: bool) -> NicReport {
    let base = sp(env, "sys/class/net");
    let mut names: Vec<String> = fs::read_dir(&base)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();

    let mut physical = Vec::new();
    let mut virtual_nics = Vec::new();
    for n in names {
        if n == "lo" {
            continue;
        }
        let d = base.join(&n);
        if !d.join("device").exists() {
            virtual_nics.push(n);
            continue;
        }
        let wireless = d.join("wireless").exists() || d.join("phy80211").exists();
        let kind = if wireless {
            "wireless"
        } else if read_trimmed(&d.join("type")).as_deref() == Some("1") {
            "ethernet"
        } else {
            "other"
        };
        let operstate = read_trimmed(&d.join("operstate")).unwrap_or_else(|| "unknown".to_string());
        physical.push(PhysicalNic {
            name: n,
            kind: kind.to_string(),
            operstate,
        });
    }

    let ip_brief = if allow_ip && sysroot(env) == "/" {
        Command::new("ip")
            .args(["-br", "link"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        None
    };

    let mut wifi_phys: Vec<String> = fs::read_dir(sp(env, "sys/class/ieee80211"))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    wifi_phys.sort();

    let mut sysctl = BTreeMap::new();
    for k in ["arp_ignore", "arp_announce"] {
        let v = read_trimmed(&sp(env, &format!("proc/sys/net/ipv4/conf/all/{k}")));
        sysctl.insert(k.to_string(), v);
    }

    let count = physical.len();
    NicReport {
        physical,
        virtual_nics,
        count,
        ip_brief,
        wifi_phys,
        networkmanager: sp(env, "etc/NetworkManager").is_dir(),
        sysctl,
    }
}
