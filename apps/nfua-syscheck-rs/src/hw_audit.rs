//! Tab 1 (part B): Read-only Gaming Hardware Path & Latency Audit (`/sys/bus/usb` + `/sys/bus/pci`).

use crate::sysroot;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

const CHIPSET_XHCI_VENDORS: &[&str] = &["0x1b21", "0x1106", "0x1b73", "0x1912"];
const AMD_CHIPSET_XHCI_DEVICES: &[&str] =
    &["0x43bb", "0x43bc", "0x43d5", "0x43ee", "0x43f7", "0x43f8"];

const GAMING_KEYWORDS: &[&str] = &[
    "mouse",
    "gaming",
    "keyboard",
    "keychron",
    "wooting",
    "razer",
    "logitech",
    "steelseries",
    "zowie",
    "pulsar",
    "lamzu",
    "finalmouse",
    "glorious",
    "corsair",
    "hyperx",
    "ducky",
    "controller",
    "gamepad",
    "xbox",
    "dualsense",
    "dualshock",
    "8bitdo",
    "joystick",
    "flight",
    "g502",
    "g pro",
    "superlight",
    "deathadder",
    "viper",
    "apex",
    "huntsman",
];

#[derive(Debug, Clone, Serialize)]
pub struct UsbPeripheral {
    pub id: String,
    pub name: String,
    pub role: String,
    pub speed_mbps: String,
    pub controller_bdf: String,
    pub controller_kind: String,
    pub controller_label: String,
    pub hubs: Vec<String>,
    pub power_control: String,
    pub shared_with: Vec<String>,
    pub severity: String,
    pub issues: Vec<String>,
    pub advice: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PcieDevice {
    pub bdf: String,
    #[serde(rename = "type")]
    pub dev_type: String,
    pub driver: String,
    pub current: String,
    pub max: String,
    pub cur_width: Option<i64>,
    pub max_width: Option<i64>,
    pub cur_speed_gts: Option<f64>,
    pub max_speed_gts: Option<f64>,
    pub status: String,
    pub note: String,
    pub advice: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HwAuditScan {
    pub usb_peripherals: Vec<UsbPeripheral>,
    pub pcie_devices: Vec<PcieDevice>,
    pub has_warnings: bool,
}

#[derive(Debug, Clone)]
struct PciInfo {
    class: String,
    vendor: String,
    device: String,
    driver: String,
    realpath: String,
    cur_speed: String,
    max_speed: String,
    cur_width: String,
    max_width: String,
}

#[derive(Debug, Clone)]
struct UsbInfo {
    id: String,
    label: String,
    dev_class: String,
    speed_mbps: String,
    power_control: String,
    tags: BTreeSet<&'static str>,
    controller_bdf: String,
    hubs: Vec<String>,
}

pub fn is_pci_addr(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 12
        && b[0..4].iter().all(|c| c.is_ascii_hexdigit())
        && b[4] == b':'
        && b[5..7].iter().all(|c| c.is_ascii_hexdigit())
        && b[7] == b':'
        && b[8..10].iter().all(|c| c.is_ascii_hexdigit())
        && b[10] == b'.'
        && b[11].is_ascii_digit()
}

fn read_pci_info(bdf: &str) -> PciInfo {
    let base = format!("/sys/bus/pci/devices/{bdf}");
    let class = sysroot::read_text(&format!("{base}/class"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let vendor = sysroot::read_text(&format!("{base}/vendor"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let device = sysroot::read_text(&format!("{base}/device"))
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut driver = String::new();
    if let Some(ue) = sysroot::read_text(&format!("{base}/uevent")) {
        for line in ue.lines() {
            if let Some(v) = line.strip_prefix("DRIVER=") {
                driver = v.trim().to_string();
            }
        }
    }
    if driver.is_empty() {
        let dl = sysroot::readlink(&format!("{base}/driver"));
        if !dl.is_empty() {
            driver = Path::new(&dl)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
        }
    }
    let realpath = sysroot::realpath_under_sysroot(&base);
    PciInfo {
        class,
        vendor,
        device,
        driver,
        realpath,
        cur_speed: sysroot::read_text(&format!("{base}/current_link_speed")).unwrap_or_default(),
        max_speed: sysroot::read_text(&format!("{base}/max_link_speed")).unwrap_or_default(),
        cur_width: sysroot::read_text(&format!("{base}/current_link_width")).unwrap_or_default(),
        max_width: sysroot::read_text(&format!("{base}/max_link_width")).unwrap_or_default(),
    }
}

fn parse_gt_s(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && !bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let start = i;
    let mut dot = false;
    while i < bytes.len() && (bytes[i].is_ascii_digit() || (!dot && bytes[i] == b'.')) {
        if bytes[i] == b'.' {
            dot = true;
        }
        i += 1;
    }
    text[start..i].parse::<f64>().ok()
}

fn parse_int(text: &str) -> Option<i64> {
    let s = text.trim();
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
        s.parse::<i64>().ok()
    } else {
        None
    }
}

fn gen_label(gt_s: Option<f64>) -> &'static str {
    let Some(g) = gt_s else {
        return "?";
    };
    if g >= 63.0 {
        "Gen6"
    } else if g >= 31.0 {
        "Gen5"
    } else if g >= 15.5 {
        "Gen4"
    } else if g >= 7.5 {
        "Gen3"
    } else if g >= 4.5 {
        "Gen2"
    } else {
        "Gen1"
    }
}

fn classify_xhci(bdf: &str, pci_map: &BTreeMap<String, PciInfo>) -> (&'static str, String) {
    let Some(info) = pci_map.get(bdf) else {
        return ("cpu_direct", format!("CPU-direct xHCI ({bdf})"));
    };
    let upstream: Vec<&str> = info
        .realpath
        .split('/')
        .filter(|p| is_pci_addr(p) && *p != bdf)
        .collect();

    if CHIPSET_XHCI_VENDORS.contains(&info.vendor.as_str()) {
        return (
            "chipset",
            format!("Chipset / add-in PCIe xHCI ({}:{})", info.vendor, info.device),
        );
    }
    if info.vendor == "0x1022" && AMD_CHIPSET_XHCI_DEVICES.contains(&info.device.as_str()) {
        return ("chipset", format!("Chipset PCIe switch xHCI ({bdf})"));
    }
    if upstream.len() >= 2 {
        return (
            "chipset",
            format!("Chipset PCIe switch ({} PCIe hops)", upstream.len()),
        );
    }
    // `get` keeps a non-ASCII (corrupt / planted) sysfs name from panicking mid-char.
    if let (1, Some(bus_prefix)) = (upstream.len(), bdf.get(..7)) {
        for (obdf, oinfo) in pci_map {
            if obdf != bdf && obdf.starts_with(bus_prefix) && oinfo.class.starts_with("0x0604") {
                return ("chipset", format!("Chipset PCIe switch ({bdf})"));
            }
        }
    }
    ("cpu_direct", format!("CPU-direct xHCI ({bdf})"))
}

fn zfill2(s: &str) -> String {
    let low = s.trim().to_ascii_lowercase();
    if low.len() == 1 {
        format!("0{low}")
    } else {
        low
    }
}

fn usb_interfaces(usb_name: &str, entries: &[String]) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut classes = Vec::new();
    let mut subclasses = Vec::new();
    let mut protocols = Vec::new();
    let prefix = format!("{usb_name}:");
    for entry in entries {
        if !entry.starts_with(&prefix) {
            continue;
        }
        let p = format!("/sys/bus/usb/devices/{entry}");
        if let Some(ic) = sysroot::read_text(&format!("{p}/bInterfaceClass")) {
            let z = zfill2(&ic);
            if !z.is_empty() {
                classes.push(z);
            }
        }
        if let Some(isc) = sysroot::read_text(&format!("{p}/bInterfaceSubClass")) {
            let z = zfill2(&isc);
            if !z.is_empty() {
                subclasses.push(z);
            }
        }
        if let Some(ipr) = sysroot::read_text(&format!("{p}/bInterfaceProtocol")) {
            let z = zfill2(&ipr);
            if !z.is_empty() {
                protocols.push(z);
            }
        }
    }
    (classes, subclasses, protocols)
}

fn walk_input_roles(dir: &Path, depth: usize, roles: &mut BTreeSet<&'static str>, names: &mut Vec<String>) {
    if depth > 5 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut subdirs = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() && !p.is_symlink() {
            subdirs.push(p);
        }
    }
    let base = dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if let Some(rest) = base.strip_prefix("input") {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(nm) = fs::read_to_string(dir.join("name")) {
                let t = nm.trim();
                if !t.is_empty() {
                    names.push(t.to_string());
                }
            }
            for child in &subdirs {
                let cname = child.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if cname.starts_with("mouse") {
                    roles.insert("mouse");
                } else if cname.starts_with("js") {
                    roles.insert("controller");
                }
            }
        }
    }
    for sub in subdirs {
        walk_input_roles(&sub, depth + 1, roles, names);
    }
}

fn usb_input_roles(usb_name: &str) -> (BTreeSet<&'static str>, Vec<String>) {
    let mut roles = BTreeSet::new();
    let mut names = Vec::new();
    let real = sysroot::path(&format!("/sys/bus/usb/devices/{usb_name}"));
    if real.is_dir() {
        walk_input_roles(&real, 0, &mut roles, &mut names);
    }
    (roles, names)
}

fn classify_usb_device(
    prod: &str,
    mfg: &str,
    dev_class: &str,
    iface_classes: &[String],
    iface_subclasses: &[String],
    iface_protocols: &[String],
    roles: &BTreeSet<&'static str>,
) -> BTreeSet<&'static str> {
    let low = format!("{mfg} {prod}").to_ascii_lowercase();
    let mut tags = BTreeSet::new();
    if dev_class == "09" {
        tags.insert("hub");
        return tags;
    }
    if iface_classes.iter().any(|c| c == "01") {
        tags.insert("audio");
    }
    if iface_classes.iter().any(|c| c == "0e") {
        tags.insert("webcam");
    }
    if iface_classes.iter().any(|c| c == "08") {
        tags.insert("storage");
    }
    if iface_classes.iter().any(|c| c == "e0") && iface_subclasses.iter().any(|c| c == "01") {
        tags.insert("bluetooth");
    }
    if low.contains("video")
        || low.contains("capture")
        || low.contains("elgato")
        || low.contains("cam link")
    {
        tags.insert("capture");
    }
    let is_hid = iface_classes.iter().any(|c| c == "03") || dev_class == "03";
    if roles.contains("mouse")
        || (is_hid && iface_protocols.iter().any(|p| p == "02"))
        || low.contains("mouse")
    {
        tags.insert("mouse");
    }
    if (is_hid && iface_protocols.iter().any(|p| p == "01"))
        || low.contains("keyboard")
        || low.contains("keychron")
        || low.contains("wooting")
    {
        tags.insert("keyboard");
    }
    if roles.contains("controller")
        || ["controller", "gamepad", "xbox", "dualsense", "dualshock", "8bitdo", "joystick"]
            .iter()
            .any(|k| low.contains(k))
    {
        tags.insert("controller");
    }
    if is_hid
        && !tags.contains("mouse")
        && !tags.contains("keyboard")
        && !tags.contains("controller")
        && GAMING_KEYWORDS.iter().any(|k| low.contains(k))
    {
        tags.insert("gaming_hid");
    }
    tags
}

fn usb_root_and_hubs(usb_name: &str, usb_all: &BTreeMap<String, UsbInfo>) -> (String, Vec<String>) {
    let real = sysroot::realpath_under_sysroot(&format!("/sys/bus/usb/devices/{usb_name}"));
    let ctrl_bdf = real
        .split('/')
        .filter(|p| is_pci_addr(p))
        .next_back()
        .unwrap_or("")
        .to_string();

    let mut hubs = Vec::new();
    if let Some((bus, port_path)) = usb_name.split_once('-') {
        let segs: Vec<&str> = port_path.split('.').collect();
        for i in 1..segs.len() {
            let anc = format!("{bus}-{}", segs[..i].join("."));
            if let Some(anc_info) = usb_all.get(&anc) {
                if anc_info.dev_class == "09" {
                    hubs.push(if anc_info.label.is_empty() {
                        anc
                    } else {
                        anc_info.label.clone()
                    });
                }
            }
        }
    }
    (ctrl_bdf, hubs)
}

/// "Manufacturer Product" for a USB device, without repeating the maker when the
/// product string already starts with it ("Acme" + "Acme Dongle" -> "Acme Dongle").
fn usb_display_name(mfg: &str, prod: &str) -> String {
    let (mfg, prod) = (mfg.trim(), prod.trim());
    if mfg.is_empty() {
        return prod.to_string();
    }
    if prod.is_empty() {
        return mfg.to_string();
    }
    let starts_with_mfg = prod
        .get(..mfg.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(mfg))
        && prod[mfg.len()..].chars().next().is_none_or(|c| !c.is_alphanumeric());
    if starts_with_mfg {
        prod.to_string()
    } else {
        format!("{mfg} {prod}")
    }
}

pub fn scan() -> HwAuditScan {
    let mut pci_map = BTreeMap::new();
    for bdf in sysroot::listdir("/sys/bus/pci/devices") {
        if is_pci_addr(&bdf) {
            pci_map.insert(bdf.clone(), read_pci_info(&bdf));
        }
    }

    let usb_entries = sysroot::listdir("/sys/bus/usb/devices");
    let mut usb_all: BTreeMap<String, UsbInfo> = BTreeMap::new();
    for name in &usb_entries {
        if name.contains(':') || name.starts_with("usb") {
            continue;
        }
        let p = format!("/sys/bus/usb/devices/{name}");
        let dev_class = zfill2(&sysroot::read_text(&format!("{p}/bDeviceClass")).unwrap_or_default());
        let prod = sysroot::read_text(&format!("{p}/product")).unwrap_or_default();
        let mfg = sysroot::read_text(&format!("{p}/manufacturer")).unwrap_or_default();
        let vid = sysroot::read_text(&format!("{p}/idVendor"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let pid = sysroot::read_text(&format!("{p}/idProduct"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let speed = sysroot::read_text(&format!("{p}/speed")).unwrap_or_default();
        let pwr_ctrl = sysroot::read_text(&format!("{p}/power/control"))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let (ic, isc, ipr) = usb_interfaces(name, &usb_entries);
        let (roles, in_names) = usb_input_roles(name);
        let combined = usb_display_name(&mfg, &prod);
        let label = if !combined.is_empty() {
            combined
        } else if let Some(first) = in_names.first() {
            first.clone()
        } else if !vid.is_empty() && !pid.is_empty() {
            format!("USB {vid}:{pid}")
        } else {
            name.clone()
        };
        let tags = classify_usb_device(&prod, &mfg, &dev_class, &ic, &isc, &ipr, &roles);
        usb_all.insert(
            name.clone(),
            UsbInfo {
                id: name.clone(),
                label,
                dev_class,
                speed_mbps: speed,
                power_control: pwr_ctrl,
                tags,
                controller_bdf: String::new(),
                hubs: Vec::new(),
            },
        );
    }

    let snapshot = usb_all.clone();
    let mut by_ctrl: HashMap<String, Vec<UsbInfo>> = HashMap::new();
    for (name, u) in &mut usb_all {
        let (ctrl_bdf, hubs) = usb_root_and_hubs(name, &snapshot);
        u.controller_bdf = ctrl_bdf.clone();
        u.hubs = hubs;
        if !ctrl_bdf.is_empty() {
            by_ctrl.entry(ctrl_bdf).or_default().push(u.clone());
        }
    }

    let gaming_tags = ["mouse", "keyboard", "controller", "gaming_hid"];
    let noisy_tags = ["audio", "webcam", "capture", "storage"];
    let mut usb_findings = Vec::new();

    for (name, u) in &usb_all {
        let matched_gaming: Vec<&str> = u
            .tags
            .iter()
            .copied()
            .filter(|t| gaming_tags.contains(t))
            .collect();
        if matched_gaming.is_empty() {
            continue;
        }
        let (ctrl_kind, ctrl_desc) = if u.controller_bdf.is_empty() {
            ("unknown", "Unknown USB controller".to_string())
        } else {
            classify_xhci(&u.controller_bdf, &pci_map)
        };
        let siblings: Vec<&UsbInfo> = by_ctrl
            .get(&u.controller_bdf)
            .map(|list| {
                list.iter()
                    .filter(|s| s.id != *name && s.tags.iter().any(|t| noisy_tags.contains(t)))
                    .collect()
            })
            .unwrap_or_default();

        let mut issues = Vec::new();
        let mut severity = "ok";
        if !u.hubs.is_empty() {
            severity = "warn";
            issues.push(format!("Through USB hub ({})", u.hubs.join(" -> ")));
        }
        if u.power_control == "auto" {
            severity = "warn";
            issues.push("USB autosuspend is 'auto' (may add wake stutter)".into());
        }
        if ctrl_kind == "chipset" {
            if severity == "ok" {
                severity = "info";
            }
            issues.push(format!("On chipset PCIe switch ({ctrl_desc})"));
        }
        if !siblings.is_empty() {
            if severity == "ok" {
                severity = "warn";
            }
            let sib_desc = siblings
                .iter()
                .take(3)
                .map(|s| {
                    let stags: Vec<&str> = s
                        .tags
                        .iter()
                        .copied()
                        .filter(|t| noisy_tags.contains(t))
                        .collect();
                    format!("{} ({})", s.label, stags.join("/"))
                })
                .collect::<Vec<_>>()
                .join(", ");
            issues.push(format!("Shares xHCI controller with {sib_desc}"));
        }

        let advice = if !u.hubs.is_empty() {
            "Plug directly into a rear motherboard USB port instead of a monitor or external hub."
        } else if ctrl_kind == "chipset" {
            "Move to a CPU-direct rear USB port (usually upper rear I/O) away from audio/webcam/USB storage."
        } else if !siblings.is_empty() {
            "Move high-bandwidth audio/webcam/USB drive to a different USB controller bank."
        } else if u.power_control == "auto" {
            "Set USB power control to 'on' (disable autosuspend) if pointer wakes sluggishly."
        } else {
            "Direct clean path."
        };

        usb_findings.push(UsbPeripheral {
            id: name.clone(),
            name: u.label.clone(),
            role: matched_gaming.join(", "),
            speed_mbps: u.speed_mbps.clone(),
            controller_bdf: u.controller_bdf.clone(),
            controller_kind: ctrl_kind.into(),
            controller_label: ctrl_desc,
            hubs: u.hubs.clone(),
            power_control: if u.power_control.is_empty() {
                "unknown".into()
            } else {
                u.power_control.clone()
            },
            shared_with: siblings.iter().map(|s| s.label.clone()).collect(),
            severity: severity.into(),
            issues,
            advice: advice.into(),
        });
    }

    let mut pcie_findings = Vec::new();
    for (bdf, info) in &pci_map {
        let dev_type = if info.class.starts_with("0x0300") || info.class.starts_with("0x0302") {
            "GPU"
        } else if info.class.starts_with("0x0108") {
            "NVMe"
        } else {
            continue;
        };
        let cur_w = parse_int(&info.cur_width);
        let max_w = parse_int(&info.max_width);
        let cur_s = parse_gt_s(&info.cur_speed);
        let max_s = parse_gt_s(&info.max_speed);

        let no_pcie_link = matches!(cur_w, Some(w) if w <= 0)
            || matches!(max_w, Some(0) | Some(255))
            || (dev_type == "GPU" && bdf.starts_with("0000:00:") && cur_w.is_none() && max_w.is_none());

        let drv = if info.driver.is_empty() {
            "none".to_string()
        } else {
            info.driver.clone()
        };

        if no_pcie_link {
            pcie_findings.push(PcieDevice {
                bdf: bdf.clone(),
                dev_type: dev_type.into(),
                driver: drv,
                current: "Integrated".into(),
                max: "N/A".into(),
                cur_width: cur_w,
                max_width: max_w,
                cur_speed_gts: cur_s,
                max_speed_gts: max_s,
                status: "ok".into(),
                note: "Integrated / no PCIe slot link".into(),
                advice: String::new(),
            });
            continue;
        }

        let fmt_w = |w: Option<i64>| {
            w.map(|v| v.to_string())
                .unwrap_or_else(|| "?".to_string())
        };
        let mut status = "ok";
        let mut note = format!("Full link ({} x{})", gen_label(cur_s), fmt_w(cur_w));
        let mut advice = String::new();

        if let (Some(cw), Some(mw)) = (cur_w, max_w) {
            if cw < mw {
                status = "warn";
                note = format!("Link width downgraded: x{cw} active (device supports x{mw})");
                advice = if dev_type == "GPU" {
                    "Ensure the GPU is in the primary top x16 CPU slot and check BIOS/riser seating."
                        .into()
                } else {
                    "Check M.2 slot lane sharing in motherboard manual (chipset/SATA sharing)."
                        .into()
                };
            } else if let (Some(cs), Some(ms)) = (cur_s, max_s) {
                if cs < ms {
                    if dev_type == "GPU" && cw == mw {
                        status = "ok";
                        note = format!(
                            "Idle power-saving speed ({}, full x{cw} width; max {})",
                            gen_label(cur_s),
                            gen_label(max_s)
                        );
                    } else {
                        status = "info";
                        note = format!(
                            "Link speed {} x{cw} (device max {} x{mw})",
                            gen_label(cur_s),
                            gen_label(max_s)
                        );
                        advice = "Verify M.2/PCIe slot generation (CPU-direct Gen4/Gen5 vs chipset Gen3 slot)."
                            .into();
                    }
                }
            }
        } else if let (Some(cs), Some(ms)) = (cur_s, max_s) {
            if cs < ms {
                status = "info";
                note = format!(
                    "Link speed {} x{} (device max {} x{})",
                    gen_label(cur_s),
                    fmt_w(cur_w),
                    gen_label(max_s),
                    fmt_w(max_w)
                );
                advice =
                    "Verify M.2/PCIe slot generation (CPU-direct Gen4/Gen5 vs chipset Gen3 slot)."
                        .into();
            }
        }

        pcie_findings.push(PcieDevice {
            bdf: bdf.clone(),
            dev_type: dev_type.into(),
            driver: drv,
            current: format!("{} x{}", gen_label(cur_s), fmt_w(cur_w)),
            max: format!("{} x{}", gen_label(max_s), fmt_w(max_w)),
            cur_width: cur_w,
            max_width: max_w,
            cur_speed_gts: cur_s,
            max_speed_gts: max_s,
            status: status.into(),
            note,
            advice,
        });
    }

    let has_warnings = usb_findings.iter().any(|u| u.severity == "warn")
        || pcie_findings.iter().any(|p| p.status == "warn");

    HwAuditScan {
        usb_peripherals: usb_findings,
        pcie_devices: pcie_findings,
        has_warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::usb_display_name;

    #[test]
    fn usb_display_name_does_not_repeat_the_maker() {
        // Regression: the hardware table showed "Acme Gear Acme Gear HS Dongle".
        assert_eq!(usb_display_name("Acme Gear", "Acme Gear HS Dongle"), "Acme Gear HS Dongle");
        assert_eq!(usb_display_name("ACME", "acme Mouse"), "acme Mouse");
        assert_eq!(usb_display_name("Acme", "Acme"), "Acme");
        // A product that only shares a prefix with the maker's name keeps both.
        assert_eq!(usb_display_name("Acme", "Acmetron Pad"), "Acme Acmetron Pad");
        assert_eq!(usb_display_name("Acme", "Wireless Pad"), "Acme Wireless Pad");
        assert_eq!(usb_display_name("", " Pad "), "Pad");
        assert_eq!(usb_display_name(" Acme ", ""), "Acme");
        assert_eq!(usb_display_name("", ""), "");
        // Multi-byte names never split inside a character.
        assert_eq!(usb_display_name("Ключ", "Клавіатура"), "Ключ Клавіатура");
    }
}
