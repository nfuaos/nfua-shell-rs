//! Pure-Rust hardware scanner & Devices and Printers page model (`Page`, `Tile`).
//!
//! Reads from `$NFUA_DEVICES_ROOT` (fixture layout with `udev-db.txt`, `sys/`, `proc/`,
//! `etc/hostname`, `usr/share/hwdata/{pnp,usb}.ids`) or the live root `/` (`udevadm info --export-db`,
//! `/sys`, `/proc`, `/etc/hostname`), then merges BlueZ, UDisks2, CUPS, Avahi, and GVfs state
//! into the four canonical sections: `Devices`, `Printers`, `Found on the network`, `Unspecified`.

use crate::cups::{self, PrinterQueue, PrintingState};
use crate::dbus_ops::{
    self, AvahiState, BtDevice, BtState, DisksState, DriveInfo, FoundPrinter,
};
use crate::phones::{self, MediaDevice, MediaState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const SECTIONS: &[(&str, &str)] = &[
    ("devices", "Devices"),
    ("printers", "Printers"),
    ("found", "Found on the network"),
    ("unspecified", "Unspecified"),
];

const AFC_PHONE_VID: &str = "05ac";
const WORKING_TEXT: &str = "This device is working properly.";
const CODE_22_TEXT: &str = "This device is disabled. (Code 22)";
const CODE_28_TEXT: &str = "No driver is installed for this device. (Code 28)";

pub fn kind_info(kind: &str) -> (&'static str, &'static str, &'static str) {
    // Returns (category_label, icon_slot, section_key)
    match kind {
        "computer" | "computer_other" => ("Computer", "devices.computer", "devices"),
        "monitor" => ("Monitor", "devices.monitor", "devices"),
        "keyboard" => ("Keyboard", "devices.keyboard", "devices"),
        "mouse" => ("Mouse", "devices.mouse", "devices"),
        "gamepad" => ("Game controller", "devices.gamepad", "devices"),
        "webcam" => ("Camera", "devices.webcam", "devices"),
        "headset" => ("Headset", "devices.headset", "devices"),
        "speakers" => ("Speakers", "devices.speakers", "devices"),
        "microphone" => ("Microphone", "devices.microphone", "devices"),
        "storage" => ("Storage", "devices.storage", "devices"),
        "phone" => ("Phone", "devices.phone", "devices"),
        "camera" => ("Camera", "devices.camera", "devices"),
        "network" => ("Network adapter", "devices.network", "unspecified"),
        "bluetooth_radio" => ("Bluetooth adapter", "devices.bluetooth", "unspecified"),
        "bluetooth" => ("Bluetooth device", "devices.bluetooth", "devices"),
        "printer" => ("Printer", "devices.printer", "printers"),
        "printer_pdf" => ("Printer", "devices.printer_pdf", "printers"),
        "printer_found" => ("Printer", "devices.printer", "found"),
        _ => ("Unknown", "devices.unknown", "unspecified"),
    }
}

pub fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let units = ["KB", "MB", "GB", "TB"];
    let mut val = bytes as f64 / 1024.0;
    let mut idx = 0;
    while val >= 1024.0 && idx + 1 < units.len() {
        val /= 1024.0;
        idx += 1;
    }
    if val >= 100.0 {
        format!("{val:.0} {}", units[idx])
    } else if val >= 10.0 {
        format!("{val:.1} {}", units[idx])
    } else {
        format!("{val:.2} {}", units[idx])
    }
}

// =========================================================================
// Name & string helpers mirroring hw.py
// =========================================================================

pub fn decode_enc(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() && bytes[i + 1] == b'x' {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 2..i + 4]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).trim().to_string()
}

pub fn short_vendor(v: &str) -> String {
    let v = v.trim();
    if v.is_empty() {
        return String::new();
    }
    if let Some(open) = v.rfind('[') {
        if v.ends_with(']') && open + 1 < v.len() - 1 {
            let inner = &v[open + 1..v.len() - 1];
            return inner.split('/').next().unwrap_or(inner).trim().to_string();
        }
    }
    let mut cur = v.to_string();
    loop {
        let next = strip_vendor_suffix(&cur);
        if next == cur {
            break;
        }
        cur = next;
    }
    cur.trim_matches(|c: char| c.is_whitespace() || c == ',').to_string()
}

fn strip_vendor_suffix(v: &str) -> String {
    let mut s = v.trim().to_string();
    const SUFFIXES: &[&str] = &[
        "Co., Ltd.",
        "Co., Ltd",
        "Co.,Ltd.",
        "Co.,Ltd",
        "Co. Ltd.",
        "Co. Ltd",
        "Corporation",
        "Incorporated",
        "Company",
        "Limited",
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
        "Semiconductor",
        "Electronics",
        "Technologies",
        "Technology",
        "International",
        "Microelectronics",
        "Systems",
    ];
    for suf in SUFFIXES {
        if s.len() > suf.len() && s.ends_with(suf) {
            let prefix = &s[..s.len() - suf.len()];
            if prefix.ends_with(' ') || prefix.ends_with(',') || prefix.ends_with('.') {
                let candidate = prefix.trim_end_matches(|c: char| c.is_whitespace() || c == ',' || c == '.');
                if !candidate.is_empty() {
                    s = candidate.to_string();
                    break;
                }
            }
        }
    }
    s.trim_matches(|c: char| c.is_whitespace() || c == ',').to_string()
}

pub fn join_name(vendor: &str, model: &str) -> String {
    let mut model = model.trim().to_string();
    if let Some(open) = model.find('[') {
        if model.ends_with(']') && !model.contains('(') && open > 0 {
            let before = model[..open].trim();
            let inside = &model[open + 1..model.len() - 1];
            if before.split_whitespace().count() <= 2
                && before.chars().any(|c| c.is_ascii_digit())
                && inside.chars().any(|c| c.is_ascii_lowercase() || c == ' ')
            {
                model = inside.to_string();
            }
        }
    }
    let vendor = vendor.trim();
    if model.is_empty() {
        return vendor.to_string();
    }
    if vendor.is_empty()
        || model
            .to_ascii_lowercase()
            .starts_with(&vendor.to_ascii_lowercase())
    {
        return model;
    }
    format!("{vendor} {model}")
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

// =========================================================================
// Source filesystem / fixture reader
// =========================================================================

struct Source {
    root: PathBuf,
    pnp_ids: HashMap<String, String>,
    usb_vendors: HashMap<String, String>,
    usb_models: HashMap<(String, String), String>,
}

impl Source {
    fn new(root: PathBuf) -> Self {
        let mut s = Self {
            root,
            pnp_ids: HashMap::new(),
            usb_vendors: HashMap::new(),
            usb_models: HashMap::new(),
        };
        s.load_pnp_ids();
        s.load_usb_ids();
        s
    }

    fn path(&self, abs: &str) -> PathBuf {
        let rel = abs.trim_start_matches('/');
        self.root.join(rel)
    }

    fn read_text(&self, abs: &str) -> Option<String> {
        fs::read_to_string(self.path(abs)).ok()
    }

    fn read_bytes(&self, abs: &str) -> Option<Vec<u8>> {
        fs::read(self.path(abs)).ok()
    }

    fn attr(&self, devpath: &str, name: &str) -> Option<String> {
        let p = format!("/sys/{}/{}", devpath.trim_start_matches('/'), name);
        self.read_text(&p).map(|s| s.trim().to_string())
    }

    fn link_name(&self, abs: &str) -> Option<String> {
        fs::read_link(self.path(abs))
            .ok()
            .and_then(|t| t.file_name().map(|f| f.to_string_lossy().into_owned()))
    }

    fn listdir(&self, abs: &str) -> Vec<String> {
        fs::read_dir(self.path(abs))
            .ok()
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn hostname(&self) -> String {
        if let Some(h) = self.read_text("/etc/hostname") {
            let t = h.trim();
            if !t.is_empty() {
                return t.split('.').next().unwrap_or(t).to_string();
            }
        }
        let mut buf = [0u8; 256];
        // SAFETY: valid buffer passed to POSIX `gethostname`.
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let s = String::from_utf8_lossy(&buf[..end]);
            let t = s.trim();
            if !t.is_empty() {
                return t.split('.').next().unwrap_or(t).to_string();
            }
        }
        "localhost".to_string()
    }

    fn dmi(&self, field: &str) -> String {
        self.read_text(&format!("/sys/class/dmi/id/{field}"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    fn kernel_release(&self) -> String {
        self.read_text("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    fn machine(&self) -> String {
        self.read_text("/proc/sys/kernel/arch")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| env::consts::ARCH.to_string())
    }

    fn cpu_info(&self) -> (String, usize) {
        let Some(txt) = self.read_text("/proc/cpuinfo") else {
            return (String::new(), 0);
        };
        let mut model = String::new();
        let mut count = 0usize;
        for line in txt.lines() {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim();
                if key == "processor" {
                    count += 1;
                } else if key == "model name" && model.is_empty() {
                    model = v.trim().to_string();
                }
            }
        }
        (model, count)
    }

    fn udev_text(&self) -> String {
        if let Some(txt) = self.read_text("/udev-db.txt") {
            return txt;
        }
        if self.root != Path::new("/") {
            return String::new();
        }
        Command::new("udevadm")
            .args(["info", "--export-db"])
            .env("LC_ALL", "C")
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    fn load_pnp_ids(&mut self) {
        for cand in [
            "/usr/share/hwdata/pnp.ids",
            "/usr/share/misc/pnp.ids",
        ] {
            let text = self
                .read_text(cand)
                .or_else(|| fs::read_to_string(cand).ok());
            if let Some(txt) = text {
                for line in txt.lines() {
                    if let Some((code, name)) = line.split_once('\t') {
                        let c = code.trim();
                        if c.len() == 3 {
                            self.pnp_ids
                                .insert(c.to_ascii_uppercase(), name.trim().to_string());
                        }
                    }
                }
                if !self.pnp_ids.is_empty() {
                    break;
                }
            }
        }
    }

    fn load_usb_ids(&mut self) {
        for cand in [
            "/usr/share/hwdata/usb.ids",
            "/usr/share/misc/usb.ids",
        ] {
            let text = self
                .read_text(cand)
                .or_else(|| fs::read_to_string(cand).ok());
            if let Some(txt) = text {
                let mut cur_vid = String::new();
                for line in txt.lines() {
                    if line.starts_with('#') || line.trim().is_empty() {
                        continue;
                    }
                    if line.starts_with("C ") {
                        break;
                    }
                    if !line.starts_with('\t') {
                        if line.len() >= 6 && line.as_bytes()[..4].iter().all(u8::is_ascii_hexdigit) {
                            cur_vid = line[..4].to_ascii_lowercase();
                            let name = line[4..].trim().to_string();
                            self.usb_vendors.insert(cur_vid.clone(), name);
                        }
                    } else if let Some(rest) = line.strip_prefix('\t') {
                        if !rest.starts_with('\t')
                            && !cur_vid.is_empty()
                            && rest.len() >= 6
                            && rest.as_bytes()[..4].iter().all(u8::is_ascii_hexdigit)
                        {
                            let pid = rest[..4].to_ascii_lowercase();
                            let name = rest[4..].trim().to_string();
                            self.usb_models.insert((cur_vid.clone(), pid), name);
                        }
                    }
                }
                if !self.usb_vendors.is_empty() {
                    break;
                }
            }
        }
    }

    fn pnp_vendor(&self, code: &str) -> String {
        self.pnp_ids
            .get(&code.to_ascii_uppercase())
            .cloned()
            .unwrap_or_default()
    }

    fn usb_ids_lookup(&self, vid: &str, pid: &str) -> (String, String) {
        let vl = vid.to_ascii_lowercase();
        let pl = pid.to_ascii_lowercase();
        let v = self.usb_vendors.get(&vl).cloned().unwrap_or_default();
        let m = self.usb_models.get(&(vl, pl)).cloned().unwrap_or_default();
        (v, m)
    }
}

type UdevRec = HashMap<String, String>;

fn parse_udev(text: &str) -> Vec<UdevRec> {
    let mut recs = Vec::new();
    for block in text.split("\n\n") {
        let mut r: UdevRec = HashMap::new();
        for line in block.lines() {
            if line.len() < 3 || line.as_bytes()[1] != b':' {
                continue;
            }
            let k = line.as_bytes()[0];
            let v = &line[3..];
            if k == b'P' {
                r.insert("_P".to_string(), v.to_string());
            } else if k == b'E' {
                if let Some((name, val)) = v.split_once('=') {
                    r.insert(name.to_string(), val.to_string());
                }
            }
        }
        if let Some(p) = r.get("_P").cloned() {
            r.entry("DEVPATH".to_string()).or_insert(p);
            recs.push(r);
        }
    }
    recs
}

struct EdidInfo {
    code: String,
    name: String,
    week: u8,
    year: u16,
    width_cm: u8,
    height_cm: u8,
    maker: String,
}

fn parse_edid(data: &[u8], src: &Source) -> Option<EdidInfo> {
    if data.len() < 128 || &data[0..8] != b"\x00\xff\xff\xff\xff\xff\xff\x00" {
        return None;
    }
    let m = ((data[8] as u16) << 8) | (data[9] as u16);
    let c0 = (((m >> 10) & 31) as u8 + 64) as char;
    let c1 = (((m >> 5) & 31) as u8 + 64) as char;
    let c2 = ((m & 31) as u8 + 64) as char;
    let code = format!("{c0}{c1}{c2}");
    let week = data[16];
    let year = data[17] as u16 + 1990;
    let mut name = String::new();
    for &off in &[54usize, 72, 90, 108] {
        let d = &data[off..off + 18];
        if d[0] == 0 && d[1] == 0 && d[2] == 0 && d[3] == 0xFC {
            let slice = &d[5..18];
            let end = slice.iter().position(|&b| b == 0x0a).unwrap_or(slice.len());
            name = String::from_utf8_lossy(&slice[..end]).trim().to_string();
        }
    }
    let maker = src.pnp_vendor(&code);
    Some(EdidInfo {
        code,
        name,
        week,
        year,
        width_cm: data[21],
        height_cm: data[22],
        maker,
    })
}

fn is_root_hub_basename(base: &str) -> bool {
    base.strip_prefix("usb")
        .map(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or(false)
}

fn usb_class(src: &Source, path: &str) -> String {
    let v = src.attr(path, "bInterfaceClass").unwrap_or_default();
    if let Ok(n) = u32::from_str_radix(v.trim(), 16) {
        format!("{n:02x}")
    } else {
        String::new()
    }
}

fn usb_name(src: &Source, r: &UdevRec) -> (String, String) {
    let mut vendor = r
        .get("ID_VENDOR_ENC")
        .map(|s| decode_enc(s))
        .filter(|s| !s.is_empty())
        .or_else(|| r.get("ID_VENDOR_FROM_DATABASE").cloned())
        .unwrap_or_default();
    let mut model = r
        .get("ID_MODEL_ENC")
        .map(|s| decode_enc(s))
        .unwrap_or_default();
    if model.is_empty() || (model.len() == 4 && model.chars().all(|c| c.is_ascii_hexdigit())) {
        if let Some(m) = r.get("ID_MODEL_FROM_DATABASE") {
            if !m.is_empty() {
                model = m.clone();
            }
        }
    }
    if let Some(p) = r.get("_P") {
        if let Some(am) = src.attr(p, "product").filter(|s| !s.is_empty()) {
            model = am;
        }
        if let Some(av) = src.attr(p, "manufacturer").filter(|s| !s.is_empty()) {
            vendor = av;
        }
    }
    if model.is_empty() {
        let vid = r.get("ID_VENDOR_ID").map(String::as_str).unwrap_or("");
        let pid = r.get("ID_MODEL_ID").map(String::as_str).unwrap_or("");
        let (v2, m2) = src.usb_ids_lookup(vid, pid);
        if vendor.is_empty() {
            vendor = v2;
        }
        model = m2;
    }
    let joined = dedupe_words(&join_name(&short_vendor(&vendor), &model));
    let final_name = if joined.is_empty() {
        "USB Device".to_string()
    } else {
        joined
    };
    (final_name, vendor)
}

fn uri_text(uri: &str) -> String {
    if uri.is_empty() {
        return String::new();
    }
    let scheme = uri.split(':').next().unwrap_or("");
    let host = uri
        .split_once("://")
        .map(|(_, rest)| rest.split('/').next().unwrap_or(""))
        .unwrap_or("");
    match scheme {
        "usb" => "USB".to_string(),
        "ipp" | "ipps" | "socket" | "lpd" => format!("Network ({host})"),
        "dnssd" => "Network (found automatically)".to_string(),
        "smb" => format!("Shared printer ({host})"),
        "file" => "File".to_string(),
        "cups-pdf" => "PDF file".to_string(),
        other => other.to_string(),
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// =========================================================================
// Tile & Page structures
// =========================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsbPrinterRef {
    pub vendor: String,
    pub model: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsbMediaRef {
    pub devname: String,
    pub serial: String,
    pub afc_vendor: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TileRef {
    pub bt: Option<BtDevice>,
    pub drive: Option<DriveInfo>,
    pub eject_why: Option<String>,
    pub queue: Option<PrinterQueue>,
    pub found: Option<FoundPrinter>,
    pub usb_printer: Option<UsbPrinterRef>,
    pub usb_media: Option<UsbMediaRef>,
    pub media: Option<MediaDevice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tile {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub section: String,
    pub bus: String,
    pub manufacturer: String,
    pub model: String,
    pub status: String,
    pub problem: String,
    pub default: bool,
    pub connected: bool,
    pub devpath: Option<String>,
    pub functions: Vec<(String, String)>,
    pub details: Vec<(String, String)>,
    pub actions: Vec<String>,
    #[serde(skip)]
    pub tile_ref: TileRef,
}

impl Tile {
    pub fn new(id: impl Into<String>, name: impl Into<String>, kind: impl Into<String>) -> Self {
        let kind_s = kind.into();
        let (_cat, _slot, sec) = kind_info(&kind_s);
        Self {
            id: id.into(),
            name: name.into(),
            kind: kind_s,
            section: sec.to_string(),
            bus: String::new(),
            manufacturer: String::new(),
            model: String::new(),
            status: String::new(),
            problem: String::new(),
            default: false,
            connected: true,
            devpath: None,
            functions: Vec::new(),
            details: Vec::new(),
            actions: Vec::new(),
            tile_ref: TileRef::default(),
        }
    }

    pub fn category(&self) -> &'static str {
        kind_info(&self.kind).0
    }

    pub fn slot(&self) -> &'static str {
        kind_info(&self.kind).1
    }

    pub fn as_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "kind": self.kind,
            "category": self.category(),
            "section": self.section,
            "slot": self.slot(),
            "bus": self.bus,
            "manufacturer": self.manufacturer,
            "model": self.model,
            "status": self.status,
            "problem": self.problem,
            "default": self.default,
            "connected": self.connected,
            "devpath": self.devpath,
            "functions": self.functions.iter().map(|(c, n)| json!({"category": c, "name": n})).collect::<Vec<_>>(),
            "details": self.details.iter().map(|(k, v)| json!({"label": k, "value": v})).collect::<Vec<_>>(),
            "actions": self.actions,
        })
    }
}

fn base_actions(devpath: &Option<String>, kind: &str) -> Vec<String> {
    let mut a = vec!["properties".to_string(), "troubleshoot".to_string()];
    if devpath.is_some() || kind == "computer" {
        a.push("devmgr".to_string());
    }
    a
}

#[derive(Debug, Clone)]
pub struct Page {
    pub tiles: Vec<Tile>,
    pub bt: BtState,
    pub disks: DisksState,
    pub printing: PrintingState,
    pub found: AvahiState,
    pub media: MediaState,
    pub why: Vec<String>,
}

impl Page {
    pub fn read_live() -> Self {
        let root = env::var("NFUA_DEVICES_ROOT")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"));
        let bt = dbus_ops::bluez_state();
        let disks = dbus_ops::udisks_state();
        let printing = cups::state();
        let found = dbus_ops::avahi_state(Duration::from_secs(2));
        let media = phones::state();
        Self::build(root, bt, disks, printing, found, media)
    }

    pub fn build(
        root: PathBuf,
        mut bt: BtState,
        disks: DisksState,
        printing: PrintingState,
        found: AvahiState,
        media: MediaState,
    ) -> Self {
        let src = Source::new(root);
        let recs = parse_udev(&src.udev_text());
        let mut tiles: Vec<Tile> = Vec::new();

        // 1. Computer tile
        let host = src.hostname();
        let vendor = src.dmi("sys_vendor");
        let mut model = src.dmi("product_name");
        if matches!(
            model.to_ascii_lowercase().as_str(),
            "system product name" | "to be filled by o.e.m." | "default string"
        ) {
            let bv = src.dmi("board_vendor");
            let bn = src.dmi("board_name");
            model = [bv, bn]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
        }
        let (cpu_name, ncpu) = src.cpu_info();
        let mut comp = Tile::new("computer", host.to_ascii_uppercase(), "computer");
        comp.bus = "system".to_string();
        comp.manufacturer = vendor.clone();
        comp.model = model.clone();
        let raw_details = [
            ("Manufacturer", vendor),
            ("Model", model),
            ("Processor", cpu_name),
            (
                "Logical processors",
                if ncpu > 0 { ncpu.to_string() } else { String::new() },
            ),
            ("Kernel", src.kernel_release()),
            ("Architecture", src.machine()),
        ];
        comp.details = raw_details
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| (k.to_string(), v))
            .collect();
        comp.status = "No problems found".to_string();
        comp.actions = base_actions(&comp.devpath, &comp.kind);
        tiles.push(comp);

        // 2. Connected monitors
        for r in &recs {
            if r.get("SUBSYSTEM").map(String::as_str) != Some("drm")
                || r.get("DEVTYPE").map(String::as_str) != Some("drm_connector")
            {
                continue;
            }
            let p = &r["_P"];
            if src.attr(p, "status").as_deref() != Some("connected") {
                continue;
            }
            let base = Path::new(p)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let conn = base
                .split_once('-')
                .map(|(_, r)| r.to_string())
                .unwrap_or(base);
            let edid = src
                .read_bytes(&format!("/sys{p}/edid"))
                .and_then(|b| parse_edid(&b, &src));
            let (name, maker, edid_model, mut details) = if let Some(ref e) = edid {
                let maker_short = {
                    let s = short_vendor(&e.maker);
                    if s.is_empty() {
                        e.code.clone()
                    } else {
                        s
                    }
                };
                let n = if !e.name.is_empty() {
                    join_name(&maker_short, &e.name)
                } else {
                    "Generic PnP Monitor".to_string()
                };
                let manuf = if !e.maker.is_empty() {
                    e.maker.clone()
                } else {
                    "(Standard monitor types)".to_string()
                };
                let mut d = vec![
                    ("Manufacturer".to_string(), manuf.clone()),
                    ("Model".to_string(), e.name.clone()),
                    ("Connector".to_string(), conn.clone()),
                ];
                if e.width_cm > 0 {
                    let inch = (((e.width_cm as f64).powi(2) + (e.height_cm as f64).powi(2))
                        .sqrt())
                        / 2.54;
                    d.push((
                        "Screen size".to_string(),
                        format!("{} x {} cm ({inch:.1}\")", e.width_cm, e.height_cm),
                    ));
                }
                let modes_raw = src.attr(p, "modes").unwrap_or_default();
                let pref = modes_raw.lines().next().unwrap_or("").trim().to_string();
                if !pref.is_empty() {
                    d.push(("Preferred mode".to_string(), pref));
                }
                let mfg = if e.week <= 53 {
                    format!("week {}, {}", e.week, e.year)
                } else {
                    e.year.to_string()
                };
                d.push(("Manufactured".to_string(), mfg));
                (n, manuf, e.name.clone(), d)
            } else {
                let mut d = vec![
                    (
                        "Manufacturer".to_string(),
                        "(Standard monitor types)".to_string(),
                    ),
                    ("Connector".to_string(), conn.clone()),
                ];
                let modes_raw = src.attr(p, "modes").unwrap_or_default();
                let pref = modes_raw.lines().next().unwrap_or("").trim().to_string();
                if !pref.is_empty() {
                    d.push(("Preferred mode".to_string(), pref));
                }
                (
                    "Generic PnP Monitor".to_string(),
                    "(Standard monitor types)".to_string(),
                    String::new(),
                    d,
                )
            };
            details.retain(|(_, v)| !v.is_empty());
            let mut t = Tile::new(format!("monitor:{p}"), name.clone(), "monitor");
            t.bus = "display".to_string();
            t.devpath = Some(p.clone());
            t.manufacturer = maker;
            t.model = edid_model;
            t.functions = vec![("Monitors".to_string(), name)];
            t.details = details;
            t.status = WORKING_TEXT.to_string();
            t.actions = base_actions(&t.devpath, &t.kind);
            tiles.push(t);
        }

        // 3. USB devices (excluding root hubs and hubs)
        let mut usb_owners: HashMap<String, &UdevRec> = HashMap::new();
        for r in &recs {
            if r.get("SUBSYSTEM").map(String::as_str) != Some("usb")
                || r.get("DEVTYPE").map(String::as_str) != Some("usb_device")
            {
                continue;
            }
            let p = &r["_P"];
            let base = Path::new(p)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if is_root_hub_basename(&base) {
                continue;
            }
            if src
                .attr(p, "bDeviceClass")
                .map(|s| s.to_ascii_lowercase())
                .as_deref()
                == Some("09")
            {
                continue;
            }
            usb_owners.insert(p.clone(), r);
        }

        let owner_of = |path: &str| -> Option<String> {
            if path.contains("/bluetooth/") {
                return None;
            }
            let mut cur = path;
            while !cur.is_empty() && cur != "/" && cur != "/devices" {
                if usb_owners.contains_key(cur) {
                    return Some(cur.to_string());
                }
                cur = match cur.rsplit_once('/') {
                    Some((parent, _)) => parent,
                    None => break,
                };
            }
            None
        };

        let mut recs_by_owner: HashMap<String, Vec<&UdevRec>> = HashMap::new();
        for p in usb_owners.keys() {
            recs_by_owner.insert(p.clone(), Vec::new());
        }
        for r in &recs {
            if let Some(o) = owner_of(&r["_P"]) {
                if let Some(v) = recs_by_owner.get_mut(&o) {
                    v.push(r);
                }
            }
        }

        let mut owner_keys: Vec<String> = usb_owners.keys().cloned().collect();
        owner_keys.sort();
        for p in owner_keys {
            let r = usb_owners[&p];
            let rs = &recs_by_owner[&p];
            let (name, vendor) = usb_name(&src, r);
            let kind = classify_usb(&src, &p, r, rs);
            let mfg = {
                let sv = short_vendor(&vendor);
                if sv.is_empty() { vendor.clone() } else { sv }
            };
            let model = r
                .get("ID_MODEL_ENC")
                .map(|s| decode_enc(s))
                .filter(|s| !s.is_empty())
                .or_else(|| src.attr(&p, "product"))
                .unwrap_or_default();

            let mut t = Tile::new(format!("usb:{p}"), name.clone(), kind);
            t.bus = "usb".to_string();
            t.devpath = Some(p.clone());
            t.manufacturer = mfg;
            t.model = model.clone();

            // Gather functions & detect driver problems (Code 28 / Code 22)
            let mut fn_set: BTreeSet<(String, String)> = BTreeSet::new();
            let mut missing_driver = false;
            for rec in rs {
                let sub = rec.get("SUBSYSTEM").map(String::as_str).unwrap_or("");
                let dt = rec.get("DEVTYPE").map(String::as_str).unwrap_or("");
                if sub == "usb" && dt == "usb_interface" {
                    let cls = usb_class(&src, &rec["_P"]);
                    let drv = rec
                        .get("DRIVER")
                        .cloned()
                        .filter(|s| !s.is_empty())
                        .or_else(|| src.link_name(&format!("/sys{}/driver", rec["_P"])));
                    if drv.is_none() && cls != "11" {
                        missing_driver = true;
                    }
                    let fn_cat = match cls.as_str() {
                        "01" => "Sound, video and game controllers",
                        "03" => "Human Interface Devices",
                        "07" => "Printers",
                        "08" => "Universal Serial Bus controllers",
                        "0e" => "Cameras",
                        "e0" => "Bluetooth",
                        _ => "Universal Serial Bus devices",
                    };
                    fn_set.insert((fn_cat.to_string(), name.clone()));
                } else if sub == "input" {
                    if let Some(in_name) = rec.get("NAME") {
                        let clean = in_name.trim_matches('"').to_string();
                        if !clean.is_empty() {
                            let cat = if rec.get("ID_INPUT_KEYBOARD").map(String::as_str) == Some("1")
                            {
                                "Keyboards"
                            } else if rec.get("ID_INPUT_MOUSE").map(String::as_str) == Some("1")
                                || rec.get("ID_INPUT_TOUCHPAD").map(String::as_str) == Some("1")
                            {
                                "Mice and other pointing devices"
                            } else {
                                "Human Interface Devices"
                            };
                            fn_set.insert((cat.to_string(), clean));
                        }
                    }
                } else if sub == "block" && dt == "disk" {
                    fn_set.insert(("Disk drives".to_string(), name.clone()));
                }
            }
            t.functions = fn_set.into_iter().collect();

            if missing_driver && kind != "phone" && kind != "camera" {
                t.problem = CODE_28_TEXT.to_string();
            }
            if src.attr(&p, "authorized").as_deref() == Some("0") {
                t.problem = CODE_22_TEXT.to_string();
            }
            t.status = if t.problem.is_empty() {
                "Connected".to_string()
            } else {
                t.problem.clone()
            };

            let vid = r.get("ID_VENDOR_ID").map(String::as_str).unwrap_or("");
            let pid = r.get("ID_MODEL_ID").map(String::as_str).unwrap_or("");
            let speed = src.attr(&p, "speed").unwrap_or_default();
            let conn_str = if !speed.is_empty() && speed.chars().all(|c| c.is_ascii_digit()) {
                format!("USB ({speed} Mbit/s)")
            } else {
                "USB".to_string()
            };
            let hwid = if !vid.is_empty() {
                format!("USB {vid}:{pid}")
            } else {
                String::new()
            };
            t.details = [
                ("Manufacturer", t.manufacturer.clone()),
                ("Model", model.clone()),
                ("Connection", conn_str),
                ("Location", usb_location(&p)),
                ("Hardware id", hwid),
            ]
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| (k.to_string(), v))
            .collect();
            t.actions = base_actions(&t.devpath, &t.kind);

            if kind == "storage" {
                attach_storage(&src, &disks, &mut t, rs);
            }
            if kind == "printer" {
                t.tile_ref.usb_printer = Some(UsbPrinterRef {
                    vendor,
                    model,
                    name,
                });
            }
            if kind == "phone" || kind == "camera" {
                t.tile_ref.usb_media = Some(UsbMediaRef {
                    devname: r.get("DEVNAME").cloned().unwrap_or_default(),
                    serial: r.get("ID_SERIAL_SHORT").cloned().unwrap_or_default(),
                    afc_vendor: vid.eq_ignore_ascii_case(AFC_PHONE_VID),
                });
            }
            tiles.push(t);
        }

        // 4. Bluetooth paired devices
        if bt.state == "no-service" && src.listdir("/sys/class/bluetooth").is_empty() {
            bt.state = "no-adapter".to_string();
            bt.text = dbus_ops::bt_state_text("no-adapter").to_string();
        }
        for d in bt.paired() {
            let mut t = Tile::new(format!("bt:{}", d.address), d.name.clone(), d.kind.clone());
            t.bus = "bluetooth".to_string();
            t.connected = d.connected;
            t.status = if d.blocked {
                t.problem = "This device is blocked".to_string();
                "Blocked".to_string()
            } else if d.connected {
                "Connected".to_string()
            } else {
                "Paired, not connected".to_string()
            };
            t.details = vec![
                ("Connection".to_string(), "Bluetooth".to_string()),
                ("Address".to_string(), d.address.clone()),
                ("State".to_string(), t.status.clone()),
            ];
            if let Some(bat) = d.battery {
                t.details.push(("Battery".to_string(), format!("{bat} %")));
            }
            t.tile_ref.bt = Some(d.clone());
            t.actions = vec![
                "properties".to_string(),
                "troubleshoot".to_string(),
                "remove".to_string(),
                if d.connected {
                    "disconnect".to_string()
                } else {
                    "connect".to_string()
                },
            ];
            // Match Bluetooth HID/input functions under /bluetooth/
            let key = d.address.to_ascii_uppercase().replace(':', "");
            let mut fn_set: BTreeSet<(String, String)> = BTreeSet::new();
            let mut first_devpath: Option<String> = None;
            for rec in &recs {
                let rp = &rec["_P"];
                if !rp.contains("/bluetooth/") {
                    continue;
                }
                let uniq = rec
                    .get("UNIQ")
                    .or_else(|| rec.get("HID_UNIQ"))
                    .map(|s| s.trim_matches('"').to_ascii_uppercase().replace(':', ""))
                    .unwrap_or_default();
                let matches = uniq == key
                    || rp
                        .to_ascii_lowercase()
                        .replace(':', "")
                        .contains(&key.to_ascii_lowercase());
                if matches {
                    if first_devpath.is_none() {
                        first_devpath = Some(rp.clone());
                    }
                    if let Some(n) = rec
                        .get("NAME")
                        .or_else(|| rec.get("HID_NAME"))
                        .map(|s| s.trim_matches('"').to_string())
                    {
                        let cat = if rec.get("ID_INPUT_KEYBOARD").map(String::as_str) == Some("1")
                        {
                            "Keyboards"
                        } else if rec.get("ID_INPUT_MOUSE").map(String::as_str) == Some("1") {
                            "Mice and other pointing devices"
                        } else {
                            "Human Interface Devices"
                        };
                        fn_set.insert((cat.to_string(), n));
                    }
                }
            }
            t.functions = fn_set.into_iter().collect();
            if let Some(dp) = first_devpath {
                t.devpath = Some(dp);
                t.actions.push("devmgr".to_string());
            }
            tiles.push(t);
        }

        // 5. CUPS Printers (merging matching USB printer tiles)
        for q in &printing.printers {
            let kind = if q.pdf { "printer_pdf" } else { "printer" };
            let mut t = Tile::new(format!("printer:{}", q.name), q.info.clone(), kind);
            t.bus = "cups".to_string();
            t.default = q.default;
            t.model = q.model.clone();
            let jobs_n = q.jobs.len();
            t.status = if jobs_n > 0 {
                format!(
                    "{}, {} document{} in queue",
                    q.status,
                    jobs_n,
                    if jobs_n == 1 { "" } else { "s" }
                )
            } else {
                q.status.clone()
            };
            t.details = [
                ("Queue", q.name.clone()),
                ("Model", q.model.clone()),
                ("Location", q.location.clone()),
                ("Connection", uri_text(&q.uri)),
                ("State", q.status.clone()),
                ("Documents", jobs_n.to_string()),
            ]
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| (k.to_string(), v))
            .collect();
            t.tile_ref.queue = Some(q.clone());
            t.actions = vec![
                "properties".to_string(),
                "troubleshoot".to_string(),
                "see_printing".to_string(),
                "prefs".to_string(),
                "test_page".to_string(),
                "remove".to_string(),
            ];
            if !q.default {
                t.actions.insert(2, "set_default".to_string());
            }

            if let Some(pos) = tiles.iter().position(|u| {
                u.kind == "printer" && u.bus == "usb" && same_printer(u, q, &found.printers)
            }) {
                let u = tiles.remove(pos);
                t.devpath = u.devpath;
                t.functions = u.functions;
                t.actions.push("devmgr".to_string());
            }
            tiles.push(t);
        }
        // Remaining USB printers without a queue
        for u in &mut tiles {
            if u.kind == "printer" && u.bus == "usb" {
                u.status = "No print queue: use Add a printer to set it up".to_string();
                let mut acts = base_actions(&u.devpath, &u.kind);
                acts.push("add_printer".to_string());
                u.actions = acts;
            }
        }

        // 6. Found on the network (Avahi)
        let queues: Vec<PrinterQueue> = tiles
            .iter()
            .filter(|t| t.bus == "cups")
            .filter_map(|t| t.tile_ref.queue.clone())
            .collect();
        let mut usb_matched: HashSet<String> = HashSet::new();
        for p in &found.printers {
            if queues.iter().any(|q| queue_matches_found(q, p)) {
                continue;
            }
            if p.usb {
                if let Some(u) = tiles.iter_mut().find(|u| {
                    u.kind == "printer"
                        && u.bus == "usb"
                        && !usb_matched.contains(&u.id)
                        && usb_matches_found(u, p)
                }) {
                    usb_matched.insert(u.id.clone());
                    u.tile_ref.found = Some(p.clone());
                    u.status = "Ready to add (driverless, over USB)".to_string();
                    let mut acts = base_actions(&u.devpath, &u.kind);
                    acts.push("add_found".to_string());
                    acts.push("add_printer".to_string());
                    u.actions = acts;
                    continue;
                }
            }
            let mut t = Tile::new(format!("found:{}", p.id), p.name.clone(), "printer_found");
            t.bus = "network".to_string();
            t.model = p.model.clone();
            t.status = if printing.service == "on" {
                "Ready to add".to_string()
            } else {
                "Ready to add (turns printing on)".to_string()
            };
            let conn_str = if p.usb {
                "USB (shared by ipp-usb)".to_string()
            } else {
                let h = if !p.host.is_empty() { &p.host } else { &p.address };
                format!("Network ({h})")
            };
            t.details = [
                ("Model", p.model.clone()),
                ("Location", p.location.clone()),
                ("Connection", conn_str),
                ("Address", p.uri.clone()),
                ("Secure printing", if p.secure { "Yes".into() } else { String::new() }),
                ("Colour", if p.color { "Yes".into() } else { String::new() }),
                ("Printer's web page", p.adminurl.clone()),
            ]
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| (k.to_string(), v))
            .collect();
            t.tile_ref.found = Some(p.clone());
            t.actions = vec!["add_found".to_string(), "properties".to_string()];
            tiles.push(t);
        }

        // 7. Phones & cameras (GVfs)
        let mut vols = media.devices.clone();
        for t in &mut tiles {
            if (t.kind == "phone" || t.kind == "camera") && t.bus == "usb" {
                let um = t.tile_ref.usb_media.clone();
                let mut matched_idx = None;
                if let Some(ref u) = um {
                    if !u.devname.is_empty() {
                        matched_idx = vols.iter().position(|v| v.unix_device == u.devname);
                    }
                    if matched_idx.is_none() && !u.serial.is_empty() {
                        let ns = phones::norm_serial(&u.serial);
                        if !ns.is_empty() {
                            matched_idx = vols
                                .iter()
                                .position(|v| phones::norm_serial(&v.serial) == ns);
                        }
                    }
                }
                if let Some(idx) = matched_idx {
                    let v = vols.remove(idx);
                    apply_media_ready(t, v);
                } else if media.ok {
                    if um.as_ref().map(|u| u.afc_vendor).unwrap_or(false) {
                        t.status = "Unlock the phone and tap Trust on it".to_string();
                    } else if t.kind == "phone" {
                        t.status =
                            "Unlock your phone and choose File transfer in its USB settings"
                                .to_string();
                    } else {
                        t.status = "Turn the camera on (picture transfer)".to_string();
                    }
                }
            }
        }
        for v in vols {
            let kind = if v.kind == "gphoto2" { "camera" } else { "phone" };
            let mut t = Tile::new(format!("media:{}", v.uri), v.name.clone(), kind);
            t.bus = "usb".to_string();
            t.details = vec![("Connection".to_string(), "USB".to_string())];
            t.actions = base_actions(&t.devpath, &t.kind);
            apply_media_ready(&mut t, v);
            tiles.push(t);
        }

        // Sort: section order, computer tile first, name lowercase, id
        let sec_order = |sec: &str| -> usize {
            SECTIONS
                .iter()
                .position(|(k, _)| *k == sec)
                .unwrap_or(SECTIONS.len())
        };
        tiles.sort_by(|a, b| {
            sec_order(&a.section)
                .cmp(&sec_order(&b.section))
                .then_with(|| (a.kind != "computer").cmp(&(b.kind != "computer")))
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });

        Self {
            tiles,
            bt,
            disks,
            printing,
            found,
            media,
            why: Vec::new(),
        }
    }

    pub fn section(&self, key: &str) -> Vec<&Tile> {
        self.tiles.iter().filter(|t| t.section == key).collect()
    }

    pub fn by_id(&self, id: &str) -> Option<&Tile> {
        self.tiles.iter().find(|t| t.id == id)
    }

    pub fn find(&self, text: &str) -> Option<&Tile> {
        let t = text.trim();
        if let Some(hit) = self.by_id(t) {
            return Some(hit);
        }
        let low = t.to_ascii_lowercase();
        if let Some(hit) = self
            .tiles
            .iter()
            .find(|x| x.name.to_ascii_lowercase() == low)
        {
            return Some(hit);
        }
        if !low.is_empty() {
            if let Some(hit) = self
                .tiles
                .iter()
                .find(|x| x.name.to_ascii_lowercase().contains(&low))
            {
                return Some(hit);
            }
        }
        None
    }

    pub fn counts(&self) -> HashMap<String, usize> {
        let mut m = HashMap::new();
        for &(k, _) in SECTIONS {
            m.insert(k.to_string(), self.section(k).len());
        }
        m
    }

    pub fn as_json(&self) -> Value {
        json!({
            "sections": SECTIONS.iter().map(|&(k, l)| json!({
                "key": k,
                "title": l,
                "count": self.section(k).len(),
            })).collect::<Vec<_>>(),
            "tiles": self.tiles.iter().map(Tile::as_json).collect::<Vec<_>>(),
            "bluetooth": {
                "state": self.bt.state,
                "text": self.bt.text,
                "fake": self.bt.fake,
                "adapters": self.bt.adapters.iter().map(|a| json!({
                    "name": a.name,
                    "powered": a.powered,
                })).collect::<Vec<_>>(),
            },
            "print_service": {
                "state": self.printing.service,
                "text": self.printing.text,
                "enabled": self.printing.enabled,
                "units": self.printing.units,
                "default": self.printing.default,
                "fake": self.printing.fake,
            },
            "zeroconf": {
                "ok": self.found.ok,
                "why": self.found.why,
                "printers": self.found.printers.len(),
            },
            "phones": {
                "ok": self.media.ok,
                "why": self.media.why,
                "devices": self.media.devices,
            },
            "disk_service": {
                "ok": self.disks.ok,
                "why": self.disks.why,
            },
            "notes": self.why,
        })
    }

    pub fn text(&self) -> String {
        let mut out = Vec::new();
        for &(k, title) in SECTIONS {
            let ts = self.section(k);
            out.push(format!("{title} ({})", ts.len()));
            for t in ts {
                let mut flags = String::new();
                if t.default {
                    flags.push_str("  [default]");
                }
                if !t.problem.is_empty() {
                    flags.push_str("  [!]");
                }
                out.push(format!(
                    "    {:<40} {:<18} {}{}",
                    t.name,
                    t.category(),
                    t.status,
                    flags
                ));
            }
        }
        out.push(String::new());
        out.push(format!("Bluetooth: {}", self.bt.text));
        out.push(format!("Printing: {}", self.printing.text));
        if !self.found.ok {
            out.push(format!("Zero-config printers: {}", self.found.why));
        }
        out.join("\n")
    }
}

fn apply_media_ready(t: &mut Tile, v: MediaDevice) {
    let transfer = phones::kind_text(&v.kind).to_string();
    let addr = if !v.mount_uri.is_empty() {
        v.mount_uri.clone()
    } else {
        v.uri.clone()
    };
    t.tile_ref.media = Some(v);
    t.status = "Ready: import photos and videos, or open it".to_string();
    t.details.push(("Transfer".to_string(), transfer));
    t.details.push(("Address".to_string(), addr));
    t.actions
        .retain(|a| a != "import_media" && a != "open_device");
    t.actions.insert(0, "open_device".to_string());
    t.actions.insert(0, "import_media".to_string());
}

fn usb_location(p: &str) -> String {
    let base = Path::new(p)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let hub = Path::new(p)
        .parent()
        .and_then(|pp| pp.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let port = base.rsplit(['.', '-']).next().unwrap_or(&base);
    if is_root_hub_basename(&hub) {
        format!("Port {port} on the computer")
    } else {
        format!("Port {port} on USB hub {hub}")
    }
}

fn classify_usb(src: &Source, _p: &str, dev_rec: &UdevRec, rs: &[&UdevRec]) -> &'static str {
    let mut cls: HashSet<String> = HashSet::new();
    for r in rs {
        if r.get("DEVTYPE").map(String::as_str) == Some("usb_interface") {
            let c = usb_class(src, &r["_P"]);
            if !c.is_empty() {
                cls.insert(c);
            }
        }
    }
    if cls.contains("07") {
        return "printer";
    }
    if rs.iter().any(|r| {
        r.get("ID_MTP_DEVICE").map(String::as_str) == Some("1")
            || r.get("ID_MEDIA_PLAYER")
                .map(|s| !s.is_empty())
                .unwrap_or(false)
    }) {
        return "phone";
    }
    if cls.contains("06") {
        let vid = dev_rec
            .get("ID_VENDOR_ID")
            .map(String::as_str)
            .unwrap_or("");
        return if vid.eq_ignore_ascii_case(AFC_PHONE_VID) {
            "phone"
        } else {
            "camera"
        };
    }
    if rs.iter().any(|r| {
        r.get("SUBSYSTEM").map(String::as_str) == Some("video4linux")
            && r.get("ID_V4L_CAPABILITIES")
                .map(|s| s.contains(":capture:"))
                .unwrap_or(true)
    }) {
        return "webcam";
    }
    if rs
        .iter()
        .any(|r| r.get("ID_INPUT_JOYSTICK").map(String::as_str) == Some("1"))
    {
        return "gamepad";
    }
    let mut play = false;
    let mut cap = false;
    for r in rs {
        if r.get("SUBSYSTEM").map(String::as_str) == Some("sound") {
            if let Some(base) = Path::new(&r["_P"]).file_name().and_then(|s| s.to_str()) {
                if base.starts_with("pcmC") && base.len() >= 7 {
                    if base.ends_with('p') {
                        play = true;
                    } else if base.ends_with('c') {
                        cap = true;
                    }
                }
            }
        }
    }
    if play && cap {
        return "headset";
    }
    if play {
        return "speakers";
    }
    if cap {
        return "microphone";
    }
    let kb: Vec<&&UdevRec> = rs
        .iter()
        .filter(|r| r.get("ID_INPUT_KEYBOARD").map(String::as_str) == Some("1"))
        .collect();
    let ms: Vec<&&UdevRec> = rs
        .iter()
        .filter(|r| {
            r.get("ID_INPUT_MOUSE").map(String::as_str) == Some("1")
                || r.get("ID_INPUT_TOUCHPAD").map(String::as_str) == Some("1")
                || r.get("ID_INPUT_TABLET").map(String::as_str) == Some("1")
        })
        .collect();
    if !kb.is_empty() && !ms.is_empty() {
        let name_low = usb_name(src, dev_rec).0.to_ascii_lowercase();
        if name_low.contains("mouse") || name_low.contains("mice") {
            return "mouse";
        }
        if name_low.contains("keyboard") || name_low.contains("kbd") {
            return "keyboard";
        }
        let iface_num = |rec: &&UdevRec| -> u32 {
            for seg in rec["_P"].split('/') {
                if let Some((_lhs, rhs)) = seg.split_once(':') {
                    if let Some((_cfg, ifn)) = rhs.split_once('.') {
                        if let Ok(n) = ifn.parse::<u32>() {
                            return n;
                        }
                    }
                }
            }
            99
        };
        let kb_min = kb.iter().map(|r| iface_num(r)).min().unwrap_or(99);
        let ms_min = ms.iter().map(|r| iface_num(r)).min().unwrap_or(99);
        return if kb_min <= ms_min { "keyboard" } else { "mouse" };
    }
    if !kb.is_empty() {
        return "keyboard";
    }
    if !ms.is_empty() {
        return "mouse";
    }
    if cls.contains("08")
        || rs.iter().any(|r| {
            r.get("SUBSYSTEM").map(String::as_str) == Some("block")
                && r.get("DEVTYPE").map(String::as_str) == Some("disk")
        })
    {
        return "storage";
    }
    if cls.contains("e0")
        || rs
            .iter()
            .any(|r| r.get("SUBSYSTEM").map(String::as_str) == Some("bluetooth"))
    {
        return "bluetooth_radio";
    }
    if rs
        .iter()
        .any(|r| r.get("SUBSYSTEM").map(String::as_str) == Some("net"))
    {
        return "network";
    }
    "unknown"
}

fn attach_storage(src: &Source, disks: &DisksState, t: &mut Tile, rs: &[&UdevRec]) {
    let mut nodes = Vec::new();
    let mut size: u64 = 0;
    for r in rs {
        if r.get("SUBSYSTEM").map(String::as_str) == Some("block")
            && r.get("DEVTYPE").map(String::as_str) == Some("disk")
        {
            if let Some(n) = r.get("DEVNAME") {
                nodes.push(n.clone());
            }
            if let Some(sz) = src.attr(&r["_P"], "size").and_then(|s| s.parse::<u64>().ok()) {
                size = sz.saturating_mul(512);
            }
        }
    }
    if size > 0 {
        t.details.push(("Capacity".to_string(), format_size(size)));
    }
    let mut found_drive: Option<DriveInfo> = None;
    if disks.ok {
        for n in &nodes {
            if let Some(drv) = disks.by_node.get(n) {
                found_drive = Some(drv.clone());
            }
        }
    }
    if let Some(drv) = found_drive {
        let opened = if drv.mounts.is_empty() {
            "not opened".to_string()
        } else {
            drv.mounts.join(", ")
        };
        t.details.push(("Opened at".to_string(), opened));
        t.tile_ref.drive = Some(drv);
        t.actions.push("eject".to_string());
    } else {
        t.tile_ref.eject_why = Some(if !disks.why.is_empty() {
            disks.why.clone()
        } else {
            "the disk service does not know this drive".to_string()
        });
    }
}

fn usb_matches_found(usb_tile: &Tile, p: &FoundPrinter) -> bool {
    let Some(ref up) = usb_tile.tile_ref.usb_printer else {
        return false;
    };
    let words: Vec<String> = up
        .model
        .split_whitespace()
        .filter(|w| w.len() > 1)
        .map(|w| w.to_ascii_lowercase())
        .collect();
    if words.is_empty() {
        return false;
    }
    let text = format!("{} {}", p.model, p.name).to_ascii_lowercase();
    words.iter().all(|w| text.contains(w.as_str()))
}

fn same_printer(usb_tile: &Tile, q: &PrinterQueue, announced: &[FoundPrinter]) -> bool {
    if let Some(rest) = q
        .uri
        .strip_prefix("ipp://")
        .or_else(|| q.uri.strip_prefix("ipps://"))
    {
        if let Some(hp) = rest.split('/').next() {
            for prefix in ["localhost:", "127.0.0.1:", "[::1]:"] {
                if let Some(port_s) = hp.strip_prefix(prefix) {
                    if let Ok(port) = port_s.parse::<u16>() {
                        return announced
                            .iter()
                            .any(|p| p.usb && p.port == port && usb_matches_found(usb_tile, p));
                    }
                }
            }
        }
    }
    if !q.uri.starts_with("usb:") {
        return false;
    }
    let dec = percent_decode(&q.uri).to_ascii_lowercase();
    let Some(ref up) = usb_tile.tile_ref.usb_printer else {
        return false;
    };
    let model = up.model.to_ascii_lowercase();
    !model.is_empty() && dec.contains(&model)
}

fn queue_matches_found(q: &PrinterQueue, p: &FoundPrinter) -> bool {
    let uri = percent_decode(&q.uri).to_ascii_lowercase();
    if !p.uuid.is_empty() && uri.contains(&p.uuid.to_ascii_lowercase()) {
        return true;
    }
    if q.name.eq_ignore_ascii_case(&cups::queue_name(&p.name)) {
        return true;
    }
    if let Some(rest) = uri.strip_prefix("dnssd://") {
        if rest.starts_with(&format!("{}.", p.name.to_ascii_lowercase())) {
            return true;
        }
    }
    let mut hosts: HashSet<String> = HashSet::new();
    if !p.host.is_empty() {
        let hl = p.host.to_ascii_lowercase();
        hosts.insert(hl.clone());
        if let Some(short) = hl.strip_suffix(".local") {
            hosts.insert(short.to_string());
        }
    }
    if !p.address.is_empty() {
        hosts.insert(p.address.to_ascii_lowercase());
    }
    if let Some(rest) = uri
        .strip_prefix("ipps://")
        .or_else(|| uri.strip_prefix("ipp://"))
    {
        if let Some((hp, path)) = rest.split_once('/') {
            let (host, port) = match hp.rsplit_once(':') {
                Some((h, ps)) if ps.chars().all(|c| c.is_ascii_digit()) => (h, ps),
                _ => (hp, "631"),
            };
            if hosts.contains(host) && path.trim_matches('/') == p.rp.to_ascii_lowercase() {
                return !p.usb || port == p.port.to_string();
            }
        }
    }
    false
}

/// Find external peer command (Device Manager, Explorer, Import) honoring test env overrides.
pub fn find_peer_command(env_var: &str, bin_name: &str, args: &[&str]) -> Option<Vec<String>> {
    if let Ok(given) = env::var(env_var) {
        if given.is_empty() {
            return None;
        }
        let p = Path::new(&given);
        let ok = fs::metadata(p)
            .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false);
        if ok {
            let mut v = vec![given];
            v.extend(args.iter().map(|s| (*s).to_string()));
            return Some(v);
        }
        return None;
    }
    if let Ok(path_var) = env::var("PATH") {
        for dir in path_var.split(':') {
            if dir.is_empty() {
                continue;
            }
            let cand = Path::new(dir).join(bin_name);
            let ok = fs::metadata(&cand)
                .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
                .unwrap_or(false);
            if ok {
                let mut v = vec![cand.to_string_lossy().into_owned()];
                v.extend(args.iter().map(|s| (*s).to_string()));
                return Some(v);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_enc_and_short_vendor() {
        assert_eq!(decode_enc("Stick\\x20Co"), "Stick Co");
        assert_eq!(short_vendor("Goldstar Company Ltd"), "Goldstar");
        assert_eq!(short_vendor("Dell Inc."), "Dell");
        assert_eq!(short_vendor("Advanced Micro Devices, Inc. [AMD]"), "AMD");
        assert_eq!(join_name("Goldstar", "TESTMON"), "Goldstar TESTMON");
        assert_eq!(dedupe_words("Acme Corp Acme Corp Receiver"), "Acme Corp Receiver");
    }

    #[test]
    fn test_edid_parsing() {
        let mut b = [0u8; 128];
        b[0..8].copy_from_slice(b"\x00\xff\xff\xff\xff\xff\xff\x00");
        let m: u16 = (((b'G' - 64) as u16) << 10)
            | (((b'S' - 64) as u16) << 5)
            | ((b'M' - 64) as u16);
        b[8] = (m >> 8) as u8;
        b[9] = (m & 255) as u8;
        b[16] = 12;
        b[17] = 32; // 2022
        b[21] = 70;
        b[22] = 39;
        b[72..77].copy_from_slice(&[0, 0, 0, 0xFC, 0]);
        b[77..85].copy_from_slice(b"TESTMON\n");

        let mut src = Source {
            root: PathBuf::from("/nonexistent"),
            pnp_ids: HashMap::new(),
            usb_vendors: HashMap::new(),
            usb_models: HashMap::new(),
        };
        src.pnp_ids.insert("GSM".into(), "Goldstar Company Ltd".into());
        let e = parse_edid(&b, &src).unwrap();
        assert_eq!(e.code, "GSM");
        assert_eq!(e.name, "TESTMON");
        assert_eq!(e.year, 2022);
        assert_eq!(short_vendor(&e.maker), "Goldstar");
    }
}
