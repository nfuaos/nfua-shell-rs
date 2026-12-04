//! Read-only hardware scanner matching `nfua-devmgr/hw.py` for System Information categories.
//!
//! Reads strictly read-only from `udevadm info --export-db` (or `<root>/udev-db.txt` on a fake root),
//! `/sys`, `/proc/interrupts`, `/usr/share/hwdata/{pci.ids,usb.ids}`, and `lpstat -e` (or `<root>/printers.txt`).

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const PCI_NO_DRIVER_NEEDED: &[&str] = &["0600", "0601", "0602", "0680", "0806", "13", "0500", "0880"];
const USB_NO_DRIVER_NEEDED: &[&str] = &["11"];

pub fn problem_text(code: u32) -> &'static str {
    match code {
        28 => "No driver is installed for this device. (Code 28)",
        22 => "This device is disabled. (Code 22)",
        24 => "This device is missing, not working, or lacks a driver. (Code 24)",
        45 => "This hardware is not connected to the computer right now. (Code 45)",
        _ => "This device has a problem.",
    }
}

#[derive(Debug, Clone)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub category: String,
    pub devpath: Option<String>,
    pub driver: String,
    pub module: Option<String>,
    pub problem: Option<(u32, String)>,
    pub hidden: bool,
    pub manufacturer: String,
    pub resources: Vec<(String, String)>,
    pub extra: BTreeMap<String, String>,
}

impl Device {
    fn new(id: String, name: String, category: &str, devpath: Option<String>) -> Self {
        Self {
            id,
            name,
            category: category.to_string(),
            devpath,
            driver: String::new(),
            module: None,
            problem: None,
            hidden: false,
            manufacturer: String::new(),
            resources: Vec::new(),
            extra: BTreeMap::new(),
        }
    }
}

/// Format DMI MM/DD/YYYY date string cleanly (1:1 with `hw.dmi_date`).
pub fn dmi_date(text: &str) -> String {
    let t = text.trim();
    let parts: Vec<&str> = t.split('/').collect();
    if parts.len() == 3 {
        if let (Ok(m), Ok(d), Ok(y)) = (
            parts[0].parse::<u32>(),
            parts[1].parse::<u32>(),
            parts[2].parse::<u32>(),
        ) {
            if (1..=12).contains(&m) && (1..=31).contains(&d) && (1900..=9999).contains(&y) {
                return format!("{m:02}/{d:02}/{y:04}");
            }
        }
    }
    t.to_string()
}

/// Decode udev `*_ENC` `\x20` hex escapes.
pub fn decode_enc(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() && bytes[i + 1] == b'x' {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 2..i + 4]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val as char);
                    i += 4;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out.trim().to_string()
}

fn strip_suffix_once(v: &str) -> String {
    let mut s = v.trim().to_string();
    const SUF1: &[&str] = &[
        "Incorporated",
        "Corporation",
        "Co., Ltd.",
        "Co.,Ltd.",
        "Co. Ltd.",
        "Co., Ltd",
        "Co. Ltd",
        "Limited",
        "Company",
        "Corp.",
        "Corp",
        "Inc.",
        "Inc",
        "Ltd.",
        "Ltd",
        "LLC.",
        "LLC",
        "GmbH",
        "S.A.",
        "AG",
    ];
    for suf in SUF1 {
        if let Some(prefix) = s.strip_suffix(suf) {
            let trimmed = prefix.trim_end();
            if trimmed.len() < prefix.len() {
                s = trimmed.trim_end_matches([',', '.', ' ']).to_string();
                break;
            }
        }
    }
    const SUF2: &[&str] = &[
        "Microelectronics",
        "Semiconductor",
        "International",
        "Technologies",
        "Electronics",
        "Technology",
        "Systems",
    ];
    for suf in SUF2 {
        if let Some(prefix) = s.strip_suffix(suf) {
            let trimmed = prefix.trim_end();
            if trimmed.len() < prefix.len() {
                s = trimmed.trim_end_matches([',', ' ']).to_string();
                break;
            }
        }
    }
    s.trim_matches(|c: char| c == ' ' || c == ',').to_string()
}

pub fn short_vendor(v: &str) -> String {
    let v = v.trim();
    if v.is_empty() {
        return String::new();
    }
    if v.ends_with(']') {
        if let Some(open) = v.rfind('[') {
            let inside = &v[open + 1..v.len() - 1];
            if !inside.contains(']') {
                return inside.split('/').next().unwrap_or("").trim().to_string();
            }
        }
    }
    let mut cur = v.to_string();
    for _ in 0..8 {
        let next = strip_suffix_once(&cur);
        if next == cur {
            break;
        }
        cur = next;
    }
    cur.trim_matches(|c: char| c == ' ' || c == ',').to_string()
}

pub fn join_name(vendor: &str, model: &str) -> String {
    let mut m = model.trim().to_string();
    // Strip GPU/PCI codenames like 'GA106 [GeForce RTX 3060]' -> 'GeForce RTX 3060'
    if !m.contains('(') && m.ends_with(']') {
        if let Some(open) = m.find(" [") {
            let prefix = &m[..open];
            let inside = &m[open + 2..m.len() - 1];
            let prefix_words = prefix.split_whitespace().count();
            if (1..=2).contains(&prefix_words)
                && prefix.bytes().any(|b| b.is_ascii_digit())
                && inside.bytes().any(|b| b.is_ascii_lowercase() || b == b' ')
                && !inside.contains(']')
            {
                m = inside.to_string();
            }
        }
    }
    let v = vendor.trim();
    if m.is_empty() {
        return v.to_string();
    }
    if v.is_empty() || m.to_ascii_lowercase().starts_with(&v.to_ascii_lowercase()) {
        return m;
    }
    format!("{v} {m}")
}

pub fn dedupe_words(name: &str) -> String {
    let w: Vec<&str> = name.split_whitespace().collect();
    for n in (1..=w.len() / 2).rev() {
        if w[..n] == w[n..2 * n] {
            return w[n..].join(" ");
        }
    }
    name.to_string()
}

type IdsTable = HashMap<String, (String, HashMap<String, String>)>;

struct HwSource {
    root: PathBuf,
    fake: bool,
    ids: HashMap<String, IdsTable>,
}

impl HwSource {
    fn new(root: PathBuf, fake: bool) -> Self {
        Self {
            root,
            fake,
            ids: HashMap::new(),
        }
    }

    fn path(&self, p: &str) -> PathBuf {
        self.root.join(p.trim_start_matches('/'))
    }

    fn read(&self, p: &str, limit: usize) -> Option<String> {
        let mut data = fs::read(self.path(p)).ok()?;
        if data.len() > limit {
            data.truncate(limit);
        }
        Some(String::from_utf8_lossy(&data).trim().to_string())
    }

    fn read_raw(&self, p: &str, limit: usize) -> Option<String> {
        let mut data = fs::read(self.path(p)).ok()?;
        if data.len() > limit {
            data.truncate(limit);
        }
        Some(String::from_utf8_lossy(&data).into_owned())
    }

    fn attr(&self, devpath: &str, name: &str) -> Option<String> {
        self.read(&format!("/sys{devpath}/{name}"), 65536)
    }

    fn listdir(&self, p: &str) -> Vec<String> {
        let Ok(rd) = fs::read_dir(self.path(p)) else {
            return Vec::new();
        };
        let mut out: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        out.sort();
        out
    }

    fn link_name(&self, p: &str) -> String {
        fs::read_link(self.path(p))
            .ok()
            .and_then(|t| t.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default()
    }

    fn udev_text(&self) -> String {
        if self.fake {
            return self.read_raw("udev-db.txt", 32 * 1024 * 1024).unwrap_or_default();
        }
        Command::new("udevadm")
            .args(["info", "--export-db"])
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    fn printers(&self) -> Vec<String> {
        if self.fake {
            let t = self.read_raw("/printers.txt", 65536).unwrap_or_default();
            return t
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(ToString::to_string)
                .collect();
        }
        Command::new("lpstat")
            .arg("-e")
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn ids_lookup(&mut self, db: &str, vendor: &str, device: &str) -> (String, String) {
        if !self.ids.contains_key(db) {
            let mut table: IdsTable = HashMap::new();
            for p in [format!("/usr/share/hwdata/{db}"), format!("/usr/share/misc/{db}")] {
                if let Ok(text) = fs::read_to_string(self.path(&p)) {
                    let mut cur: Option<String> = None;
                    for line in text.lines() {
                        let trimmed = line.trim();
                        if trimmed.is_empty() || line.starts_with('#') {
                            continue;
                        }
                        if line.starts_with("C ") {
                            break;
                        }
                        if !line.starts_with('\t') {
                            if let Some((vid, name)) = trimmed.split_once("  ") {
                                let k = vid.to_ascii_lowercase();
                                table.insert(k.clone(), (name.trim().to_string(), HashMap::new()));
                                cur = Some(k);
                            }
                        } else if !line.starts_with("\t\t") {
                            if let Some(ref cur_vid) = cur {
                                if let Some((did, name)) = trimmed.split_once("  ") {
                                    if let Some(entry) = table.get_mut(cur_vid) {
                                        entry
                                            .1
                                            .insert(did.to_ascii_lowercase(), name.trim().to_string());
                                    }
                                }
                            }
                        }
                    }
                    break;
                }
            }
            self.ids.insert(db.to_string(), table);
        }
        let v_low = vendor.to_ascii_lowercase();
        let d_low = device.to_ascii_lowercase();
        if let Some((vname, devs)) = self.ids.get(db).and_then(|t| t.get(&v_low)) {
            let dname = devs.get(&d_low).cloned().unwrap_or_default();
            (vname.clone(), dname)
        } else {
            (String::new(), String::new())
        }
    }
}

#[derive(Debug, Clone)]
struct UdevRec {
    devpath: String,
    props: HashMap<String, String>,
}

impl UdevRec {
    fn get(&self, k: &str) -> &str {
        self.props.get(k).map(String::as_str).unwrap_or("")
    }
}

fn parse_udev(text: &str) -> Vec<UdevRec> {
    let mut recs = Vec::new();
    for block in text.split("\n\n") {
        let mut devpath: Option<String> = None;
        let mut props = HashMap::new();
        for line in block.lines() {
            let b = line.as_bytes();
            if b.len() < 3 || b[1] != b':' {
                continue;
            }
            // `get`: a multibyte char right after `X:` must not split mid-char (corrupt udev db).
            let val = line.get(3..).unwrap_or("");
            match b[0] {
                b'P' => devpath = Some(val.to_string()),
                b'E' => {
                    if let Some((k, v)) = val.split_once('=') {
                        props.insert(k.to_string(), v.to_string());
                    }
                }
                _ => {}
            }
        }
        if let Some(p) = devpath {
            props.entry("DEVPATH".to_string()).or_insert_with(|| p.clone());
            recs.push(UdevRec { devpath: p, props });
        }
    }
    recs
}

fn parent_path(p: &str) -> String {
    Path::new(p)
        .parent()
        .map(|pp| pp.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn base_name(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_hex4(s: &str) -> bool {
    s.len() == 4 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub struct Scan {
    devices: BTreeMap<String, Device>,
}

impl Scan {
    pub fn run(root: &Path, fake: bool) -> Self {
        let mut src = HwSource::new(root.to_path_buf(), fake);
        let recs = parse_udev(&src.udev_text());
        let mut by_path: HashMap<String, usize> = HashMap::with_capacity(recs.len());
        for (idx, r) in recs.iter().enumerate() {
            by_path.insert(r.devpath.clone(), idx);
        }

        let interrupts: Vec<(u32, String)> = src
            .read_raw("/proc/interrupts", 1 << 20)
            .unwrap_or_default()
            .lines()
            .skip(1)
            .filter_map(|line| {
                let first = line.split_whitespace().next()?;
                let num = first.trim_end_matches(':').parse::<u32>().ok()?;
                Some((num, line.to_string()))
            })
            .collect();

        let mut scan = Self {
            devices: BTreeMap::new(),
        };

        scan.scan_pci(&mut src, &recs, &interrupts);
        scan.scan_usb(&mut src, &recs);
        scan.scan_hid_input(&src, &recs, &by_path);
        scan.scan_net(&src, &recs);
        scan.scan_misc(&src, &recs, &by_path);
        scan.apply_disabled(&src);
        scan
    }

    fn add(&mut self, dev: Device) {
        self.devices.entry(dev.id.clone()).or_insert(dev);
    }

    fn module_of(src: &HwSource, devpath: &str, sub: &str, driver: &str) -> Option<String> {
        if driver.is_empty() {
            return None;
        }
        let m = src.link_name(&format!("/sys{devpath}/driver/module"));
        if !m.is_empty() {
            return Some(m);
        }
        if !sub.is_empty() {
            let m2 = src.link_name(&format!("/sys/bus/{sub}/drivers/{driver}/module"));
            if !m2.is_empty() {
                return Some(m2);
            }
        }
        None
    }

    fn pci_category(cls: &str) -> &'static str {
        let c2 = &cls[..cls.len().min(2)];
        let c4 = &cls[..cls.len().min(4)];
        if c2 == "03" {
            return "display";
        }
        if c4 == "0101" || c4 == "0106" {
            return "hdc";
        }
        if c2 == "01" {
            return "scsiadapter";
        }
        if c2 == "02" || c2 == "0d" {
            return "net";
        }
        if c4 == "0403" {
            return "system";
        }
        if c2 == "04" {
            return "media";
        }
        if c4 == "0c03" {
            return "usb";
        }
        if c4 == "0c00" {
            return "1394";
        }
        if c2 == "10" {
            return "security";
        }
        "system"
    }

    fn pci_resources(
        src: &HwSource,
        p: &str,
        slot: &str,
        interrupts: &[(u32, String)],
    ) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if let Some(t) = src.attr(p, "resource") {
            for line in t.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() < 3 {
                    continue;
                }
                let (Ok(a), Ok(b), Ok(fl)) = (
                    u64::from_str_radix(parts[0].trim_start_matches("0x"), 16),
                    u64::from_str_radix(parts[1].trim_start_matches("0x"), 16),
                    u64::from_str_radix(parts[2].trim_start_matches("0x"), 16),
                ) else {
                    continue;
                };
                if a == 0 && b == 0 {
                    continue;
                }
                if (fl & 0x100) != 0 {
                    out.push(("I/O Range".to_string(), format!("{a:04X} - {b:04X}")));
                } else if (fl & 0x200) != 0 {
                    out.push(("Memory Range".to_string(), format!("{a:016X} - {b:016X}")));
                }
            }
        }
        let msi = src.listdir(&format!("/sys{p}/msi_irqs"));
        let short = if slot.matches(':').count() == 2 {
            slot.split_once(':').map(|(_, rest)| rest).unwrap_or(slot)
        } else {
            slot
        };
        if !msi.is_empty() {
            let mut nums: Vec<u32> = msi.iter().filter_map(|x| x.parse::<u32>().ok()).collect();
            nums.sort_unstable();
            for n in nums {
                out.push(("IRQ".to_string(), format!("0x{n:08X} ({n})")));
            }
        } else if let Some(irq) = src.attr(p, "irq") {
            if let Ok(n) = irq.parse::<u32>() {
                if n > 0 {
                    out.push(("IRQ".to_string(), format!("0x{n:08X} ({n})")));
                }
            }
        }
        if msi.is_empty() && !out.iter().any(|(k, _)| k == "IRQ") {
            for (n, line) in interrupts {
                if line.split_whitespace().any(|w| w == short) {
                    out.push(("IRQ".to_string(), format!("0x{n:08X} ({n})")));
                }
            }
        }
        out
    }

    fn scan_pci(&mut self, src: &mut HwSource, recs: &[UdevRec], interrupts: &[(u32, String)]) {
        for r in recs {
            if r.get("SUBSYSTEM") != "pci" {
                continue;
            }
            let p = &r.devpath;
            let raw_cls = r.get("PCI_CLASS");
            let cls_num = u32::from_str_radix(raw_cls.trim_start_matches("0x"), 16).unwrap_or(0);
            let cls = format!("{cls_num:06x}");
            let mut drv = r.get("DRIVER").to_string();
            if drv.is_empty() {
                drv = src.link_name(&format!("/sys{p}/driver"));
            }
            let needs = !PCI_NO_DRIVER_NEEDED.iter().any(|pre| cls.starts_with(pre));
            let cat = Self::pci_category(&cls);

            let mut pci_id_parts = r.get("PCI_ID").split(':');
            let vid = pci_id_parts.next().unwrap_or("");
            let did = pci_id_parts.next().unwrap_or("");
            let mut vendor = r.get("ID_VENDOR_FROM_DATABASE").to_string();
            let mut model = r.get("ID_MODEL_FROM_DATABASE").to_string();
            if vendor.is_empty() || model.is_empty() {
                let (v2, m2) = src.ids_lookup("pci.ids", vid, did);
                if vendor.is_empty() {
                    vendor = v2;
                }
                if model.is_empty() {
                    model = m2;
                }
            }
            let mut name = join_name(&short_vendor(&vendor), &model);
            if name.is_empty() {
                name = "PCI Device".to_string();
            }
            if cat == "system" && cls.starts_with("0403") {
                name = if !vendor.is_empty() {
                    format!("{} High Definition Audio Controller", short_vendor(&vendor))
                } else {
                    "High Definition Audio Controller".to_string()
                };
            }
            let mut d = Device::new(p.clone(), name, cat, Some(p.clone()));
            d.driver = drv.clone();
            d.module = Self::module_of(src, p, "pci", &drv);
            d.manufacturer = if vendor.is_empty() {
                "(Unknown)".to_string()
            } else {
                vendor
            };
            let slot = {
                let s = r.get("PCI_SLOT_NAME");
                if s.is_empty() {
                    base_name(p)
                } else {
                    s
                }
            };
            if drv.is_empty() && needs {
                d.problem = Some((28, problem_text(28).to_string()));
                d.category = "other".to_string();
            }
            d.resources = Self::pci_resources(src, p, slot, interrupts);
            self.add(d);
        }
    }

    fn usb_name(src: &mut HwSource, r: &UdevRec) -> (String, String) {
        let mut vendor = decode_enc(r.get("ID_VENDOR_ENC"));
        if vendor.is_empty() {
            vendor = r.get("ID_VENDOR_FROM_DATABASE").to_string();
        }
        let mut model = decode_enc(r.get("ID_MODEL_ENC"));
        if model.is_empty() || is_hex4(&model) {
            let db = r.get("ID_MODEL_FROM_DATABASE");
            if !db.is_empty() {
                model = db.to_string();
            }
        }
        if let Some(attr_m) = src.attr(&r.devpath, "product") {
            if !attr_m.is_empty() {
                model = attr_m;
            }
        }
        if let Some(attr_v) = src.attr(&r.devpath, "manufacturer") {
            if !attr_v.is_empty() {
                vendor = attr_v;
            }
        }
        if model.is_empty() {
            let (v2, m2) = src.ids_lookup("usb.ids", r.get("ID_VENDOR_ID"), r.get("ID_MODEL_ID"));
            if vendor.is_empty() {
                vendor = v2;
            }
            model = m2;
        }
        let joined = dedupe_words(&join_name(&short_vendor(&vendor), &model));
        let name = if joined.is_empty() {
            "USB Device".to_string()
        } else {
            joined
        };
        (name, vendor)
    }

    fn scan_usb(&mut self, src: &mut HwSource, recs: &[UdevRec]) {
        for r in recs {
            if r.get("SUBSYSTEM") != "usb" || r.get("DEVTYPE") != "usb_device" {
                continue;
            }
            let p = &r.devpath;
            let base = base_name(p);
            let ifaces: Vec<&UdevRec> = recs
                .iter()
                .filter(|x| {
                    x.get("SUBSYSTEM") == "usb"
                        && x.get("DEVTYPE") == "usb_interface"
                        && parent_path(&x.devpath) == *p
                })
                .collect();
            let dclass = src
                .attr(p, "bDeviceClass")
                .unwrap_or_else(|| "00".to_string())
                .to_ascii_lowercase();
            let (name, vendor) = Self::usb_name(src, r);
            let speed = src.attr(p, "speed").unwrap_or_default();
            let authorized = src.attr(p, "authorized");

            let is_root_hub = base
                .strip_prefix("usb")
                .map(is_digits)
                .unwrap_or(false);
            if is_root_hub {
                let ver = match speed.as_str() {
                    "20000" => Some("USB 3.2"),
                    "10000" => Some("USB 3.1"),
                    "5000" => Some("USB 3.0"),
                    _ => None,
                };
                let label = match ver {
                    Some(v) => format!("USB Root Hub ({v})"),
                    None => "USB Root Hub".to_string(),
                };
                let mut d = Device::new(p.clone(), label, "usb", Some(p.clone()));
                d.driver = if let Some(first) = ifaces.first() {
                    let df = first.get("DRIVER");
                    if df.is_empty() {
                        "hub".to_string()
                    } else {
                        df.to_string()
                    }
                } else {
                    r.get("DRIVER").to_string()
                };
                if let Some(first) = ifaces.first() {
                    d.module = Self::module_of(src, &first.devpath, "usb", &d.driver);
                }
                d.manufacturer = "(Standard USB HUBs)".to_string();
                self.add(d);
                continue;
            }
            if dclass == "09" {
                let fast = speed.parse::<u32>().map(|v| v >= 5000).unwrap_or(false);
                let label = if fast {
                    "Generic SuperSpeed USB Hub"
                } else {
                    "Generic USB Hub"
                };
                let mut d = Device::new(p.clone(), label.to_string(), "usb", Some(p.clone()));
                d.driver = r.get("DRIVER").to_string();
                if let Some(first) = ifaces.first() {
                    let df = first.get("DRIVER");
                    if !df.is_empty() {
                        d.driver = df.to_string();
                    }
                    d.module = Self::module_of(src, &first.devpath, "usb", &d.driver);
                }
                d.manufacturer = "(Generic USB Hub)".to_string();
                self.add(d);
                continue;
            }
            let composite = ifaces.len() > 1;
            if composite {
                let mut d = Device::new(
                    p.clone(),
                    "USB Composite Device".to_string(),
                    "usb",
                    Some(p.clone()),
                );
                d.driver = r.get("DRIVER").to_string();
                if d.driver.is_empty() {
                    d.driver = src.link_name(&format!("/sys{p}/driver"));
                }
                d.module = Self::module_of(src, p, "usb", &d.driver);
                d.manufacturer = "(Standard USB Host Controller)".to_string();
                if authorized.as_deref() == Some("0") {
                    d.problem = Some((22, problem_text(22).to_string()));
                }
                self.add(d);
            }
            for itf in ifaces {
                self.scan_usb_interface(src, recs, itf, &name, &vendor);
            }
        }
    }

    fn scan_usb_interface(
        &mut self,
        src: &HwSource,
        recs: &[UdevRec],
        itf: &UdevRec,
        name: &str,
        vendor: &str,
    ) {
        let p = &itf.devpath;
        let raw_cls = src
            .attr(p, "bInterfaceClass")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                itf.get("INTERFACE")
                    .split('/')
                    .next()
                    .unwrap_or("0")
                    .to_string()
            });
        let cls = u32::from_str_radix(raw_cls.trim_start_matches("0x"), 16)
            .map(|v| format!("{v:02x}"))
            .unwrap_or_else(|_| "00".to_string());
        let mut drv = itf.get("DRIVER").to_string();
        if drv.is_empty() {
            drv = src.link_name(&format!("/sys{p}/driver"));
        }
        if !drv.is_empty() && (cls == "03" || cls == "01") {
            return;
        }
        let pre = format!("{p}/");
        let has_shown_child = recs.iter().any(|x| {
            x.devpath.starts_with(&pre)
                && matches!(
                    x.get("SUBSYSTEM"),
                    "hid"
                        | "sound"
                        | "net"
                        | "block"
                        | "scsi"
                        | "tty"
                        | "video4linux"
                        | "bluetooth"
                        | "input"
                )
        });
        if !drv.is_empty() && has_shown_child && cls != "08" {
            return;
        }
        let (mut label, mut cat) = (name.to_string(), "usbdevice");
        if cls == "08" {
            label = "USB Mass Storage Device".to_string();
            cat = "usb";
        } else if cls == "e0" {
            cat = "bluetooth";
        } else if cls == "0e" {
            cat = "camera";
        } else if cls == "11" {
            label = if name.to_ascii_lowercase().contains("billboard") {
                name.to_string()
            } else if name.is_empty() {
                "USB Billboard Device".to_string()
            } else {
                format!("{name} (USB Billboard Device)")
            };
        }
        let needs = !USB_NO_DRIVER_NEEDED.contains(&cls.as_str());
        if drv.is_empty() && needs {
            cat = "other";
        }
        let mut d = Device::new(p.clone(), label, cat, Some(p.clone()));
        d.driver = drv.clone();
        d.module = Self::module_of(src, p, "usb", &drv);
        d.manufacturer = if vendor.is_empty() {
            "(Unknown)".to_string()
        } else {
            vendor.to_string()
        };
        if drv.is_empty() && needs {
            d.problem = Some((28, problem_text(28).to_string()));
        }
        self.add(d);
    }

    fn scan_hid_input(
        &mut self,
        src: &HwSource,
        recs: &[UdevRec],
        by_path: &HashMap<String, usize>,
    ) {
        for r in recs {
            if r.get("SUBSYSTEM") != "hid" {
                continue;
            }
            let p = &r.devpath;
            let mut hname = dedupe_words(r.get("HID_NAME").trim());
            if hname.is_empty() {
                hname = "HID device".to_string();
            }
            let mut d = Device::new(p.clone(), hname.clone(), "hid", Some(p.clone()));
            d.driver = r.get("DRIVER").to_string();
            if d.driver.is_empty() {
                d.driver = src.link_name(&format!("/sys{p}/driver"));
            }
            d.module = Self::module_of(src, p, "hid", &d.driver);
            let bus = r.get("HID_ID").split(':').next().unwrap_or("");
            let bus_tail = if bus.len() >= 4 {
                &bus[bus.len() - 4..]
            } else {
                bus
            };
            let busname = match bus_tail.to_ascii_uppercase().as_str() {
                "0003" => "USB",
                "0005" => "Bluetooth",
                "0018" => "I2C",
                _ => "",
            };
            if let Some(&uif_idx) = by_path.get(&parent_path(p)) {
                let uif = &recs[uif_idx];
                if uif.get("DEVTYPE") == "usb_interface" {
                    if let Some(&dev_idx) = by_path.get(&parent_path(&uif.devpath)) {
                        let dev = &recs[dev_idx];
                        let mut m = decode_enc(dev.get("ID_VENDOR_ENC"));
                        if m.is_empty() {
                            m = dev.get("ID_VENDOR_FROM_DATABASE").to_string();
                        }
                        d.manufacturer = m.clone();
                        if !m.is_empty()
                            && hname
                                .to_ascii_lowercase()
                                .starts_with(&(m.to_ascii_lowercase() + " "))
                        {
                            hname = join_name(&short_vendor(&m), hname[m.len()..].trim());
                        }
                        d.name = if !busname.is_empty() {
                            format!("{hname} ({busname} Input Device)")
                        } else {
                            hname
                        };
                    }
                }
            }
            if d.driver.is_empty() {
                d.problem = Some((28, problem_text(28).to_string()));
                d.category = "other".to_string();
            }
            self.add(d);
        }

        for r in recs {
            if r.get("SUBSYSTEM") != "input" || r.props.contains_key("DEVNAME") {
                continue;
            }
            let p = &r.devpath;
            let base = base_name(p);
            if !base.strip_prefix("input").map(is_digits).unwrap_or(false) {
                continue;
            }
            let raw_name = r.get("NAME").trim_matches('"').trim();
            let mut name = dedupe_words(raw_name);
            if name.is_empty() {
                name = "Input device".to_string();
            }
            let virtual_dev = p.starts_with("/devices/virtual/");
            let cat_opt = if r.get("ID_INPUT_KEYBOARD") == "1" {
                if p.contains("i8042") {
                    name = "Standard PS/2 Keyboard".to_string();
                }
                Some("keyboard")
            } else if r.get("ID_INPUT_MOUSE") == "1"
                || r.get("ID_INPUT_TOUCHPAD") == "1"
                || r.get("ID_INPUT_TABLET") == "1"
                || r.get("ID_INPUT_POINTINGSTICK") == "1"
            {
                Some("mouse")
            } else if r.get("ID_INPUT_JOYSTICK") == "1" {
                name = format!("{name} (game controller)");
                Some("hid")
            } else if r.get("ID_INPUT_KEY") == "1" && !virtual_dev && p.contains("/0003:") {
                if name.to_ascii_lowercase().contains("system control") {
                    name = "HID-compliant system controller".to_string();
                } else {
                    name = "HID-compliant consumer control device".to_string();
                }
                Some("hid")
            } else if virtual_dev {
                Some("softwaredevice")
            } else {
                None
            };
            let Some(mut cat) = cat_opt else {
                continue;
            };
            if virtual_dev {
                cat = "softwaredevice";
            }
            let mut d = Device::new(p.clone(), name, cat, Some(p.clone()));
            let pre = format!("{p}/");
            let has_nodes = recs
                .iter()
                .any(|x| x.devpath.starts_with(&pre) && !x.get("DEVNAME").is_empty());
            d.driver = r.get("DRIVER").to_string();
            if d.driver.is_empty() {
                d.driver = src.link_name(&format!("/sys{p}/driver"));
            }
            if d.driver.is_empty() && has_nodes {
                d.driver = "evdev".to_string();
            }
            let hid_p = parent_path(&parent_path(p));
            if let Some(&hidx) = by_path.get(&hid_p) {
                let hid = &recs[hidx];
                if hid.get("SUBSYSTEM") == "hid" {
                    if let Some(hdev) = self.devices.get(&hid.devpath) {
                        d.manufacturer = hdev.manufacturer.clone();
                    }
                    let hdrv = hid.get("DRIVER");
                    if !hdrv.is_empty() {
                        d.driver = hdrv.to_string();
                    }
                    d.module = Self::module_of(src, &hid.devpath, "hid", &d.driver);
                }
            } else if p.contains("i8042") {
                d.manufacturer = "(Standard keyboards)".to_string();
                let par = parent_path(p);
                let pdrv = by_path
                    .get(&par)
                    .map(|&i| recs[i].get("DRIVER"))
                    .unwrap_or("");
                d.driver = if pdrv.is_empty() {
                    "atkbd".to_string()
                } else {
                    pdrv.to_string()
                };
                d.module = Self::module_of(src, &par, "", &d.driver);
            } else if virtual_dev {
                d.manufacturer = "(Software device)".to_string();
            }
            if cat == "softwaredevice"
                && r.get("ID_INPUT_KEYBOARD") != "1"
                && r.get("ID_INPUT_MOUSE") != "1"
            {
                d.hidden = true;
            }
            self.add(d);
        }
    }

    fn scan_net(&mut self, _src: &HwSource, recs: &[UdevRec]) {
        for r in recs {
            if r.get("SUBSYSTEM") != "net" {
                continue;
            }
            let dev = parent_path(&parent_path(&r.devpath));
            if let Some(d) = self.devices.get_mut(&dev) {
                if matches!(d.category.as_str(), "system" | "usbdevice" | "other")
                    && !d.driver.is_empty()
                {
                    d.category = "net".to_string();
                }
            }
        }
    }

    fn scan_misc(
        &mut self,
        src: &HwSource,
        recs: &[UdevRec],
        by_path: &HashMap<String, usize>,
    ) {
        for r in recs {
            if r.get("SUBSYSTEM") != "tty" {
                continue;
            }
            let p = &r.devpath;
            let n = base_name(p);
            let name = if n.strip_prefix("ttyS").map(is_digits).unwrap_or(false) {
                if src.attr(p, "type").as_deref().unwrap_or("0") == "0" {
                    continue;
                }
                format!("Communications Port ({n})")
            } else if n.strip_prefix("ttyUSB").map(is_digits).unwrap_or(false)
                || n.strip_prefix("ttyACM").map(is_digits).unwrap_or(false)
            {
                format!("USB Serial Device ({n})")
            } else {
                continue;
            };
            let dev = parent_path(&parent_path(p));
            let mut d = Device::new(p.clone(), name, "ports", Some(p.clone()));
            let mut drv = by_path
                .get(&dev)
                .map(|&i| recs[i].get("DRIVER").to_string())
                .unwrap_or_default();
            if drv.is_empty() {
                drv = src.link_name(&format!("/sys{dev}/driver"));
            }
            d.driver = drv.clone();
            d.module = Self::module_of(src, &dev, "", &drv);
            d.manufacturer = "(Standard port types)".to_string();
            self.add(d);
        }
        for r in recs {
            if r.get("SUBSYSTEM") == "parport" {
                let n = base_name(&r.devpath);
                if n.strip_prefix("parport").map(is_digits).unwrap_or(false) {
                    let mut d = Device::new(
                        r.devpath.clone(),
                        format!("Printer Port ({n})"),
                        "ports",
                        Some(r.devpath.clone()),
                    );
                    d.manufacturer = "(Standard port types)".to_string();
                    self.add(d);
                }
            }
        }
        for q in src.printers() {
            let mut d = Device::new(format!("printqueue:{q}"), q, "printqueue", None);
            d.manufacturer = "CUPS".to_string();
            d.driver = "cups".to_string();
            self.add(d);
        }
    }

    fn apply_disabled(&mut self, src: &HwSource) {
        let Some(text) = src.read_raw("/var/lib/nfua-devmgr/state.json", 65536) else {
            return;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
            return;
        };
        let Some(disabled) = val.get("disabled").and_then(|v| v.as_object()) else {
            return;
        };
        for d in self.devices.values_mut() {
            if let Some(ref dp) = d.devpath {
                if disabled.contains_key(dp) {
                    d.problem = Some((22, problem_text(22).to_string()));
                }
            }
        }
    }

    pub fn visible(&self) -> Vec<&Device> {
        self.devices.values().filter(|d| !d.hidden).collect()
    }

    pub fn by_categories(&self, keys: &[&str]) -> Vec<&Device> {
        let mut by_cat: HashMap<&str, Vec<&Device>> = HashMap::new();
        for d in self.visible() {
            by_cat.entry(d.category.as_str()).or_default().push(d);
        }
        for list in by_cat.values_mut() {
            list.sort_by(|a, b| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        let mut out = Vec::new();
        for k in keys {
            if let Some(list) = by_cat.get(k) {
                out.extend(list.iter().copied());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_udev_survives_corrupt_db() {
        // A multibyte char right after `E:` used to slice mid-char and panic.
        let db = "P:/devices/x\nE:\u{e9}ID=1\nE: GOOD=yes\n\u{442}:bad\nE\n\n\n\nP: /devices/y\nE: K=\u{456}\n";
        let recs = parse_udev(db);
        assert!(recs.iter().any(|r| r.get("GOOD") == "yes"));
        assert!(recs.iter().any(|r| r.get("K") == "\u{456}"));
        assert!(parse_udev("").is_empty() || parse_udev("").iter().all(|r| r.props.is_empty()));
        assert_eq!(decode_enc("a\\x2\u{e9}b\\x41"), "a\\x2\u{e9}bA");
    }
}
