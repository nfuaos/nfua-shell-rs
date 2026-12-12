//! Pure-Rust read-only hardware scanner & model matching `nfua-devmgr/hw.py`.
//!
//! On a live Linux host, enumerates `/sys`, `/proc`, `/run/udev/data`, and `/usr/share/hwdata`
//! directly in pure Rust (< 25 ms, zero subprocesses during scan).
//! When `$NFUA_DEVMGR_ROOT` is set (unit tests & reproducible benchmarks), reads strictly from
//! that stand-in root (`udev-db.txt`, `sys/`, `proc/`, `etc/hostname`, `modinfo/`, `kernel.log`,
//! `printers.txt`, `var/lib/nfua-devmgr/disabled.json`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use serde::Serialize;

pub const WORKING: &str = "This device is working properly.";

pub fn problem_text(code: u32) -> &'static str {
    match code {
        28 => "No driver is installed for this device. (Code 28)",
        22 => "This device is disabled. (Code 22)",
        24 => "This device is missing, not working, or lacks a driver. (Code 24)",
        45 => "This hardware is not connected to the computer right now. (Code 45)",
        _ => "This device reported a problem.",
    }
}

pub fn category_name(key: &str) -> &str {
    match key {
        "audioendpoint" => "Audio inputs and outputs",
        "battery" => "Batteries",
        "bluetooth" => "Bluetooth",
        "camera" => "Cameras",
        "computer" => "Computer",
        "cdrom" => "DVD/CD-ROM drives",
        "disk" => "Disk drives",
        "display" => "Display adapters",
        "firmware" => "Firmware",
        "hid" => "Human Interface Devices",
        "hdc" => "IDE ATA/ATAPI controllers",
        "1394" => "IEEE 1394 host controllers",
        "keyboard" => "Keyboards",
        "mouse" => "Mice and other pointing devices",
        "monitor" => "Monitors",
        "net" => "Network adapters",
        "other" => "Other devices",
        "ports" => "Ports (COM & LPT)",
        "printqueue" => "Print queues",
        "processor" => "Processors",
        "security" => "Security devices",
        "softwaredevice" => "Software devices",
        "media" => "Sound, video and game controllers",
        "scsiadapter" => "Storage controllers",
        "system" => "System devices",
        "usb" => "Universal Serial Bus controllers",
        "usbdevice" => "Universal Serial Bus devices",
        _ => key,
    }
}

pub fn resource_group_name(kind: &str) -> &str {
    match kind {
        "IRQ" => "Interrupt request (IRQ)",
        "I/O Range" => "Input/output (IO)",
        "Memory Range" => "Memory",
        "DMA" => "Direct memory access (DMA)",
        _ => kind,
    }
}

fn acpi_name(hid: &str) -> Option<&'static str> {
    Some(match hid {
        "PNP0000" => "Programmable interrupt controller",
        "PNP0100" => "System timer",
        "PNP0103" => "High precision event timer",
        "PNP0200" => "Direct memory access controller",
        "PNP0800" => "System speaker",
        "PNP0A03" => "PCI Bus",
        "PNP0A08" => "PCI Express Root Complex",
        "PNP0B00" => "System CMOS/real time clock",
        "PNP0C01" => "System board",
        "PNP0C02" => "Motherboard resources",
        "PNP0C04" => "Numeric data processor",
        "PNP0C09" => "ACPI Embedded Controller",
        "PNP0C0A" => "ACPI-Compliant Control Method Battery",
        "PNP0C0C" => "ACPI Power Button",
        "PNP0C0D" => "ACPI Lid",
        "PNP0C0E" => "ACPI Sleep Button",
        "PNP0C14" => "ACPI WMI interface",
        "PNP0C33" => "ACPI Error Device",
        "PNP0C80" => "Memory device",
        "LNXSYSTM" => "ACPI-Compliant System",
        "LNXPWRBN" => "ACPI Fixed Feature Button",
        "LNXSLPBN" => "ACPI Sleep Button",
        "ACPI0003" => "AC Adapter",
        "ACPI0010" => "ACPI Processor Aggregator",
        "AMDI0030" => "AMD GPIO Controller",
        "AMDI0010" => "AMD I2C Controller",
        "INT33C2" => "Intel I2C Controller",
        "MSFT0101" => "Trusted Platform Module 2.0",
        _ => return None,
    })
}

fn acpi_skip(hid: &str) -> bool {
    matches!(hid, "ACPI0007" | "PNP0303" | "PNP0F13" | "PNP0A08")
}

const PCI_NO_DRIVER_NEEDED: &[&str] = &["0600", "0601", "0602", "0680", "0806", "13", "0500", "0880"];
const USB_NO_DRIVER_NEEDED: &[&str] = &["11"];

// ---------------------------------------------------------------------------
// Text / ID helpers
// ---------------------------------------------------------------------------

pub fn sanitize_hw_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        // Strip ANSI CSI / ESC sequences so crafted USB/sysfs strings cannot inject terminal escapes.
        if c == '\x1b' {
            if it.peek() == Some(&'[') {
                it.next();
                while let Some(&nc) = it.peek() {
                    it.next();
                    if ('\x40'..='\x7e').contains(&nc) {
                        break;
                    }
                }
            }
            continue;
        }
        // Strip Unicode bidi overrides/isolates & formatting controls.
        if matches!(
            c,
            '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        ) {
            continue;
        }
        if c == '\n' || c == '\r' || c == '\t' {
            out.push(' ');
            continue;
        }
        if c.is_control() {
            continue;
        }
        out.push(c);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn decode_enc(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 3 < bytes.len() && bytes[i] == b'\\' && bytes[i + 1] == b'x' {
            if let (Some(h1), Some(h2)) = (hex_nibble(bytes[i + 2]), hex_nibble(bytes[i + 3])) {
                out.push((h1 << 4) | h2);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    sanitize_hw_str(&String::from_utf8_lossy(&out))
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn short_vendor(v: &str) -> String {
    let mut cur = v.trim().to_string();
    if cur.is_empty() {
        return String::new();
    }
    if cur.ends_with(']') {
        if let Some(open) = cur.rfind('[') {
            let inside = &cur[open + 1..cur.len() - 1];
            return inside.split('/').next().unwrap_or("").trim().to_string();
        }
    }
    loop {
        let next = strip_vendor_suffix(&cur);
        if next == cur {
            break;
        }
        cur = next;
    }
    cur.trim_matches(|c: char| c == ' ' || c == ',').to_string()
}

fn strip_vendor_suffix(v: &str) -> String {
    let mut s = v.trim().to_string();
    const SUFFIXES: &[&str] = &[
        "Co., Ltd.",
        "Co., Ltd",
        "Co. Ltd.",
        "Co. Ltd",
        "Corporation",
        "Incorporated",
        "Limited",
        "Company",
        "Inc.",
        "Inc",
        "Corp.",
        "Corp",
        "Ltd.",
        "Ltd",
        "LLC.",
        "LLC",
        "GmbH",
        "AG",
        "S.A.",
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
                s = prefix
                    .trim_end_matches([' ', ',', '.'])
                    .to_string();
                break;
            }
        }
    }
    s.trim_matches(|c: char| c == ' ' || c == ',').to_string()
}

pub fn join_name(vendor: &str, model: &str) -> String {
    let mut m = model.trim().to_string();
    // 'GA106 [GeForce RTX 3060]' -> 'GeForce RTX 3060'
    if !m.contains('(') && m.ends_with(']') {
        if let Some(open) = m.find(" [") {
            let left = m[..open].trim();
            let right = &m[open + 2..m.len() - 1];
            let left_words = left.split_whitespace().count();
            let left_has_digit = left.chars().any(|c| c.is_ascii_digit());
            let right_has_lower_or_space = right.chars().any(|c| c.is_ascii_lowercase() || c == ' ');
            if (1..=2).contains(&left_words) && left_has_digit && right_has_lower_or_space {
                m = right.to_string();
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

pub fn hexid(v: &str, width: usize) -> String {
    let s = v.trim().trim_start_matches("0x").trim_start_matches("0X");
    match u64::from_str_radix(s, 16) {
        Ok(n) => format!("{n:0width$X}"),
        Err(_) => String::new(),
    }
}

pub fn format_num_i64(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    for (i, ch) in digits.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if neg {
        out.push('-');
    }
    out.chars().rev().collect()
}

pub fn format_bytes(b: u64) -> String {
    const UNITS: &[&str] = &["bytes", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut idx = 0;
    while v >= 1024.0 && idx + 1 < UNITS.len() {
        v /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{} bytes", format_num_i64(b as i64))
    } else {
        format!("{v:.1} {}", UNITS[idx])
    }
}

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub category: String,
    pub devpath: Option<String>,
    pub subsystem: String,
    pub driver: String,
    pub module: Option<String>,
    #[serde(skip_serializing)]
    pub props: HashMap<String, String>,
    pub problem: Option<(u32, String)>,
    pub hidden: bool,
    pub faded: bool,
    pub manufacturer: String,
    pub location: String,
    pub hwids: Vec<String>,
    pub compatids: Vec<String>,
    pub parent: Option<String>,
    pub conn_parent: Option<String>,
    pub kind: String,
    pub extra: Vec<(String, String)>,
    pub resources: Vec<(String, String)>,
    pub icon: Option<String>,
}

impl Device {
    pub fn new(id: impl Into<String>, name: impl Into<String>, category: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            category: category.into(),
            devpath: None,
            subsystem: String::new(),
            driver: String::new(),
            module: None,
            props: HashMap::new(),
            problem: None,
            hidden: false,
            faded: false,
            manufacturer: String::new(),
            location: String::new(),
            hwids: Vec::new(),
            compatids: Vec::new(),
            parent: None,
            conn_parent: None,
            kind: String::new(),
            extra: Vec::new(),
            resources: Vec::new(),
            icon: None,
        }
    }

    pub fn category_name(&self) -> &str {
        category_name(&self.category)
    }

    pub fn status_text(&self) -> &str {
        match &self.problem {
            Some((_, txt)) => txt.as_str(),
            None => WORKING,
        }
    }

    pub fn icon_key(&self) -> &str {
        self.icon.as_deref().unwrap_or(&self.category)
    }

    pub fn set_extra(&mut self, k: impl Into<String>, v: impl Into<String>) {
        let val = v.into();
        if val.is_empty() {
            return;
        }
        let key = k.into();
        if let Some(slot) = self.extra.iter_mut().find(|(ek, _)| ek == &key) {
            slot.1 = val;
        } else {
            self.extra.push((key, val));
        }
    }

    pub fn get_extra(&self, k: &str) -> Option<&str> {
        self.extra.iter().find(|(ek, _)| ek == k).map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct DriverInfo {
    pub name: String,
    pub module: String,
    pub provider: String,
    pub date: String,
    pub version: String,
    pub signer: String,
    pub files: Vec<(String, String)>,
    pub description: String,
    pub license: String,
    pub builtin: bool,
    pub none: bool,
}

#[derive(Debug, Clone)]
struct IdsDb {
    raw: String,
    cache: HashMap<(String, String), (String, String)>,
}

impl IdsDb {
    fn load(path: &Path) -> Option<Self> {
        let raw = fs::read_to_string(path).ok()?;
        Some(Self {
            raw,
            cache: HashMap::new(),
        })
    }

    fn lookup(&mut self, vendor: &str, device: &str) -> (String, String) {
        let v = vendor.to_ascii_lowercase();
        let d = device.to_ascii_lowercase();
        if v.len() != 4 {
            return (String::new(), String::new());
        }
        let key = (v.clone(), d.clone());
        if let Some(hit) = self.cache.get(&key) {
            return hit.clone();
        }
        let vb = v.as_bytes();
        let db = d.as_bytes();
        let mut in_vendor = false;
        let mut vname = String::new();
        let mut dname = String::new();
        for line in self.raw.lines() {
            let b = line.as_bytes();
            if b.is_empty() || b[0] == b'#' {
                continue;
            }
            if b[0] == b'C' && b.get(1) == Some(&b' ') {
                break;
            }
            if b[0] != b'\t' {
                if in_vendor {
                    break;
                }
                if b.len() >= 6 && b[0..4].eq_ignore_ascii_case(vb) && b[4] == b' ' {
                    in_vendor = true;
                    vname = line[4..].trim().to_string();
                    if db.is_empty() {
                        break;
                    }
                }
            } else if in_vendor
                && b.get(1) != Some(&b'\t')
                && b.len() >= 7
                && b[1..5].eq_ignore_ascii_case(db)
                && b[5] == b' '
            {
                dname = line[5..].trim().to_string();
                break;
            }
        }
        let res = (vname, dname);
        self.cache.insert(key, res.clone());
        res
    }
}

// ---------------------------------------------------------------------------
// Source abstraction (real machine or NFUA_DEVMGR_ROOT stand-in)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Source {
    pub root: PathBuf,
    pub fake: bool,
    pci_ids: Option<IdsDb>,
    pci_ids_loaded: bool,
    usb_ids: Option<IdsDb>,
    usb_ids_loaded: bool,
    pnp_ids: Option<HashMap<String, String>>,
}

impl Source {
    pub fn from_env() -> Self {
        let root_str = env::var("NFUA_DEVMGR_ROOT")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/".to_string());
        Self::new(PathBuf::from(root_str))
    }

    pub fn new(root: PathBuf) -> Self {
        let abs = fs::canonicalize(&root).unwrap_or(root);
        let fake = abs != Path::new("/");
        Self {
            root: abs,
            fake,
            pci_ids: None,
            pci_ids_loaded: false,
            usb_ids: None,
            usb_ids_loaded: false,
            pnp_ids: None,
        }
    }

    pub fn path(&self, p: &str) -> PathBuf {
        if self.fake {
            self.root.join(p.trim_start_matches('/'))
        } else {
            PathBuf::from(p)
        }
    }

    pub fn read(&self, p: &str) -> Option<String> {
        let bytes = fs::read(self.path(p)).ok()?;
        let limit = bytes.len().min(65536);
        Some(String::from_utf8_lossy(&bytes[..limit]).trim().to_string())
    }

    pub fn read_large(&self, p: &str) -> Option<String> {
        let bytes = fs::read(self.path(p)).ok()?;
        let limit = bytes.len().min(2 * 1024 * 1024);
        Some(String::from_utf8_lossy(&bytes[..limit]).into_owned())
    }

    pub fn read_bytes(&self, p: &str) -> Option<Vec<u8>> {
        fs::read(self.path(p)).ok()
    }

    pub fn exists(&self, p: &str) -> bool {
        self.path(p).symlink_metadata().is_ok()
    }

    pub fn listdir(&self, p: &str) -> Vec<String> {
        let Ok(rd) = fs::read_dir(self.path(p)) else {
            return Vec::new();
        };
        let mut out: Vec<String> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    pub fn link_name(&self, p: &str) -> String {
        fs::read_link(self.path(p))
            .ok()
            .and_then(|t| t.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default()
    }

    pub fn realpath_sys(&self, p: &str) -> Option<String> {
        let real = fs::canonicalize(self.path(p)).ok()?;
        let base = fs::canonicalize(self.path("/sys")).unwrap_or_else(|_| self.path("/sys"));
        let rel = real.strip_prefix(&base).ok()?;
        let s = rel.to_string_lossy();
        if s.is_empty() {
            None
        } else {
            Some(format!("/{}", s.trim_start_matches('/')))
        }
    }

    pub fn attr(&self, devpath: &str, name: &str) -> Option<String> {
        self.read(&format!("/sys{devpath}/{name}"))
    }

    pub fn hostname(&self) -> String {
        if self.fake {
            return self.read("/etc/hostname").unwrap_or_else(|| "localhost".into());
        }
        if let Some(h) = self.read("/proc/sys/kernel/hostname") {
            if !h.is_empty() {
                return h.split('.').next().unwrap_or(&h).to_string();
            }
        }
        self.read("/etc/hostname")
            .unwrap_or_else(|| "localhost".into())
    }

    pub fn kernel_release(&self) -> String {
        if self.fake {
            return self
                .read("/proc/sys/kernel/osrelease")
                .unwrap_or_else(|| "0.0.0-test".into());
        }
        self.read("/proc/sys/kernel/osrelease")
            .unwrap_or_else(|| "6.0.0".into())
    }

    pub fn machine(&self) -> String {
        if self.fake {
            return self
                .read("/proc/sys/kernel/arch")
                .unwrap_or_else(|| "x86_64".into());
        }
        let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
        if unsafe { libc::uname(&mut uts) } == 0 {
            let bytes: Vec<u8> = uts
                .machine
                .iter()
                .take_while(|&&c| c != 0)
                .map(|&c| c as u8)
                .collect();
            let s = String::from_utf8_lossy(&bytes).into_owned();
            if !s.is_empty() {
                return s;
            }
        }
        "x86_64".into()
    }

    pub fn printers(&self) -> Vec<String> {
        if self.fake {
            return self
                .read("/printers.txt")
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect();
        }
        // Fast pure-Rust parse of /etc/cups/printers.conf (if readable) with zero subprocess cost
        if let Some(txt) = self.read_large("/etc/cups/printers.conf") {
            let mut out = Vec::new();
            for line in txt.lines() {
                let t = line.trim();
                if let Some(rest) = t
                    .strip_prefix("<Printer ")
                    .or_else(|| t.strip_prefix("<DefaultPrinter "))
                {
                    if let Some(name) = rest.strip_suffix('>') {
                        let n = name.trim();
                        if !n.is_empty() {
                            out.push(n.to_string());
                        }
                    }
                }
            }
            return out;
        }
        Vec::new()
    }

    pub fn ids_lookup(&mut self, db: &str, vendor: &str, device: &str) -> (String, String) {
        if vendor.is_empty() {
            return (String::new(), String::new());
        }
        match db {
            "pci.ids" => {
                if !self.pci_ids_loaded {
                    self.pci_ids_loaded = true;
                    for p in ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"] {
                        let fp = self.path(p);
                        if let Some(loaded) = IdsDb::load(&fp) {
                            self.pci_ids = Some(loaded);
                            break;
                        }
                    }
                }
                self.pci_ids
                    .as_mut()
                    .map(|t| t.lookup(vendor, device))
                    .unwrap_or_default()
            }
            "usb.ids" => {
                if !self.usb_ids_loaded {
                    self.usb_ids_loaded = true;
                    for p in ["/usr/share/hwdata/usb.ids", "/usr/share/misc/usb.ids"] {
                        let fp = self.path(p);
                        if let Some(loaded) = IdsDb::load(&fp) {
                            self.usb_ids = Some(loaded);
                            break;
                        }
                    }
                }
                self.usb_ids
                    .as_mut()
                    .map(|t| t.lookup(vendor, device))
                    .unwrap_or_default()
            }
            _ => (String::new(), String::new()),
        }
    }

    pub fn pnp_vendor(&mut self, code: &str) -> String {
        if self.pnp_ids.is_none() {
            let mut map = HashMap::new();
            if let Some(text) = self.read_large("/usr/share/hwdata/pnp.ids") {
                for line in text.lines() {
                    if let Some((k, v)) = line.split_once('\t') {
                        if k.len() == 3 {
                            map.insert(k.to_ascii_uppercase(), v.trim().to_string());
                        }
                    }
                }
            }
            self.pnp_ids = Some(map);
        }
        self.pnp_ids
            .as_ref()
            .and_then(|m| m.get(&code.to_ascii_uppercase()))
            .cloned()
            .unwrap_or_default()
    }

    pub fn modinfo(&self, module: &str) -> HashMap<String, Vec<String>> {
        let text = if self.fake {
            self.read_large(&format!("/modinfo/{module}.txt"))
                .unwrap_or_default()
        } else {
            Command::new("modinfo")
                .args(["-k", &self.kernel_release(), module])
                .env("LC_ALL", "C")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default()
        };
        let mut out: HashMap<String, Vec<String>> = HashMap::new();
        let mut cur_key: Option<String> = None;
        for line in text.lines() {
            if !line.starts_with(' ') && !line.starts_with('\t') {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_string();
                    out.entry(key.clone()).or_default().push(v.trim().to_string());
                    cur_key = Some(key);
                    continue;
                }
            }
            if let Some(ref k) = cur_key {
                if line.starts_with(' ') || line.starts_with('\t') {
                    if let Some(vals) = out.get_mut(k) {
                        if let Some(last) = vals.last_mut() {
                            last.push(' ');
                            last.push_str(line.trim());
                        }
                    }
                }
            }
        }
        out
    }

    pub fn kernel_log(&self, pattern: &str, limit: usize) -> Vec<(String, String)> {
        let clean = sanitize_kernel_log_pattern(pattern);
        if clean.is_empty() {
            return Vec::new();
        }
        let lines: Vec<String> = if self.fake {
            self.read_large("/kernel.log")
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains(&clean))
                .map(String::from)
                .collect()
        } else {
            let escaped = escape_pcre2_literal(&clean);
            Command::new("journalctl")
                .args([
                    "-k",
                    "-b",
                    "--no-pager",
                    "-q",
                    "-o",
                    "short-iso",
                    "-g",
                    &escaped,
                ])
                .env("LC_ALL", "C")
                .env("SYSTEMD_COLORS", "0")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| {
                    String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default()
        };
        let start = lines.len().saturating_sub(limit);
        lines[start..]
            .iter()
            .map(|l| {
                if let Some(idx) = l.find(" kernel:") {
                    let ts = l[..idx].split_whitespace().next().unwrap_or("").to_string();
                    let msg = l[idx + 8..].trim_start().to_string();
                    (ts, msg)
                } else {
                    (String::new(), l.clone())
                }
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Udev record parsing (fixture `udev-db.txt` OR pure-Rust direct `/sys` + `/run/udev/data`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct UdevRec {
    path: String,
    props: HashMap<String, String>,
}

fn parse_udev_db(text: &str) -> Vec<UdevRec> {
    let mut recs = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_props: HashMap<String, String> = HashMap::new();

    for line in text.lines() {
        if line.trim().is_empty() {
            if let Some(p) = cur_path.take() {
                cur_props.entry("DEVPATH".into()).or_insert_with(|| p.clone());
                recs.push(UdevRec {
                    path: p,
                    props: std::mem::take(&mut cur_props),
                });
            }
            continue;
        }
        if line.len() >= 3 && line.as_bytes()[1] == b':' {
            let k = line.as_bytes()[0];
            let v = &line[3..];
            if k == b'P' {
                cur_path = Some(v.to_string());
            } else if k == b'E' {
                if let Some((name, val)) = v.split_once('=') {
                    cur_props.insert(name.to_string(), val.to_string());
                }
            }
        }
    }
    if let Some(p) = cur_path {
        cur_props.entry("DEVPATH".into()).or_insert_with(|| p.clone());
        recs.push(UdevRec {
            path: p,
            props: cur_props,
        });
    }
    recs
}

fn read_udev_data_file(src: &Source, key: &str, props: &mut HashMap<String, String>) {
    if let Some(txt) = src.read_large(&format!("/run/udev/data/{key}")) {
        for line in txt.lines() {
            if let Some(rest) = line.strip_prefix("E:") {
                if let Some((k, v)) = rest.split_once('=') {
                    props.insert(k.to_string(), v.to_string());
                }
            }
        }
    }
}

fn read_sysfs_record(src: &Source, subsys: &str, sys_link: &str, sysname: &str) -> Option<UdevRec> {
    let devpath = src.realpath_sys(sys_link)?;
    if !devpath.starts_with("/devices/") {
        return None;
    }
    let mut props: HashMap<String, String> = HashMap::new();
    props.insert("DEVPATH".into(), devpath.clone());
    props.insert("SUBSYSTEM".into(), subsys.to_string());
    if let Some(uevent) = src.read(&format!("/sys{devpath}/uevent")) {
        for line in uevent.lines() {
            if let Some((k, v)) = line.split_once('=') {
                props.insert(k.to_string(), v.to_string());
            }
        }
    }
    if let Some(devname) = props.get("DEVNAME").cloned() {
        if !devname.starts_with('/') {
            props.insert("DEVNAME".into(), format!("/dev/{devname}"));
        }
    }
    // Load udev database properties from /run/udev/data/
    let udev_key = if let (Some(maj), Some(min)) = (props.get("MAJOR"), props.get("MINOR")) {
        let prefix = if subsys == "block" { 'b' } else { 'c' };
        format!("{prefix}{maj}:{min}")
    } else if subsys == "net" {
        if let Some(ifidx) = src.attr(&devpath, "ifindex") {
            format!("n{ifidx}")
        } else {
            format!("+{subsys}:{sysname}")
        }
    } else {
        format!("+{subsys}:{sysname}")
    };
    read_udev_data_file(src, &udev_key, &mut props);
    if !props.contains_key("DRIVER") {
        let drv = src.link_name(&format!("/sys{devpath}/driver"));
        if !drv.is_empty() {
            props.insert("DRIVER".into(), drv);
        }
    }
    Some(UdevRec {
        path: devpath,
        props,
    })
}

fn collect_sysfs_records(src: &Source) -> Vec<UdevRec> {
    let mut recs = Vec::with_capacity(256);
    let mut seen: HashSet<String> = HashSet::new();

    let mut push_unique = |rec: UdevRec| {
        if seen.insert(rec.path.clone()) {
            recs.push(rec);
        }
    };

    let bus_dirs: &[(&str, &str)] = &[
        ("acpi", "/sys/bus/acpi/devices"),
        ("pci", "/sys/bus/pci/devices"),
        ("usb", "/sys/bus/usb/devices"),
        ("hid", "/sys/bus/hid/devices"),
        ("serio", "/sys/bus/serio/devices"),
    ];
    for &(subsys, dir) in bus_dirs {
        for name in src.listdir(dir) {
            if let Some(rec) = read_sysfs_record(src, subsys, &format!("{dir}/{name}"), &name) {
                push_unique(rec);
            }
        }
    }

    let class_dirs: &[(&str, &str)] = &[
        ("input", "/sys/class/input"),
        ("block", "/sys/class/block"),
        ("drm", "/sys/class/drm"),
        ("sound", "/sys/class/sound"),
        ("net", "/sys/class/net"),
        ("tty", "/sys/class/tty"),
        ("parport", "/sys/class/parport"),
        ("tpm", "/sys/class/tpm"),
        ("power_supply", "/sys/class/power_supply"),
        ("bluetooth", "/sys/class/bluetooth"),
        ("video4linux", "/sys/class/video4linux"),
    ];
    for &(subsys, dir) in class_dirs {
        for name in src.listdir(dir) {
            // Fast pre-filter for noisy classes
            if subsys == "tty"
                && !(name.starts_with("ttyS")
                    || name.starts_with("ttyUSB")
                    || name.starts_with("ttyACM"))
            {
                continue;
            }
            if subsys == "sound" && !name.starts_with("card") {
                continue;
            }
            if subsys == "drm" && !name.contains('-') {
                continue;
            }
            if subsys == "bluetooth" && !name.starts_with("hci") {
                continue;
            }
            if subsys == "video4linux" && !name.starts_with("video") {
                continue;
            }
            if subsys == "tpm" && !name.starts_with("tpm") {
                continue;
            }
            if subsys == "parport" && !name.starts_with("parport") {
                continue;
            }
            if let Some(rec) = read_sysfs_record(src, subsys, &format!("{dir}/{name}"), &name) {
                push_unique(rec);
            }
        }
    }

    // CPUs
    for name in src.listdir("/sys/devices/system/cpu") {
        if let Some(rest) = name.strip_prefix("cpu") {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                let p = format!("/devices/system/cpu/{name}");
                let mut props = HashMap::new();
                props.insert("DEVPATH".into(), p.clone());
                props.insert("SUBSYSTEM".into(), "cpu".into());
                if let Some(ue) = src.read(&format!("/sys{p}/uevent")) {
                    for line in ue.lines() {
                        if let Some((k, v)) = line.split_once('=') {
                            props.insert(k.to_string(), v.to_string());
                        }
                    }
                }
                push_unique(UdevRec { path: p, props });
            }
        }
    }

    // PCI root buses (for PNP0A08 alias mapping)
    for name in src.listdir("/sys/devices") {
        if name.starts_with("pci") {
            let p = format!("/devices/{name}");
            if seen.insert(p.clone()) {
                let mut props = HashMap::new();
                props.insert("DEVPATH".into(), p.clone());
                recs.push(UdevRec { path: p, props });
            }
        }
    }

    recs
}

// ---------------------------------------------------------------------------
// EDID parser
// ---------------------------------------------------------------------------

struct EdidInfo {
    code: String,
    product: String,
    name: String,
    serial: String,
    week: u8,
    year: u16,
    version: String,
    width_cm: u8,
    height_cm: u8,
    maker: String,
    hwid: String,
}

fn parse_edid(data: &[u8], src: &mut Source) -> Option<EdidInfo> {
    if data.len() < 128 || &data[0..8] != b"\x00\xff\xff\xff\xff\xff\xff\x00" {
        return None;
    }
    let m = ((data[8] as u16) << 8) | (data[9] as u16);
    let c1 = (((m >> 10) & 31) as u8 + 64) as char;
    let c2 = (((m >> 5) & 31) as u8 + 64) as char;
    let c3 = ((m & 31) as u8 + 64) as char;
    let code = format!("{c1}{c2}{c3}");
    let product = (data[10] as u16) | ((data[11] as u16) << 8);
    let serial_num = u32::from_le_bytes([data[12], data[13], data[14], data[15]]);
    let week = data[16];
    let year = data[17] as u16 + 1990;
    let mut name = String::new();
    let mut serial = String::new();
    for off in [54usize, 72, 90, 108] {
        let d = &data[off..off + 18];
        if d[0] == 0 && d[1] == 0 && d[2] == 0 {
            let raw = &d[5..18];
            let end = raw.iter().position(|&b| b == 0x0a).unwrap_or(raw.len());
            let txt = String::from_utf8_lossy(&raw[..end]).trim().to_string();
            if d[3] == 0xFC {
                name = txt;
            } else if d[3] == 0xFF {
                serial = txt;
            }
        }
    }
    if serial.is_empty() && serial_num != 0 {
        serial = serial_num.to_string();
    }
    let maker = src.pnp_vendor(&code);
    Some(EdidInfo {
        hwid: format!("MONITOR\\{code}{product:04X}"),
        code,
        product: format!("{product:04X}"),
        name,
        serial,
        week,
        year,
        version: format!("{}.{}", data[18], data[19]),
        width_cm: data[21],
        height_cm: data[22],
        maker,
    })
}

// ---------------------------------------------------------------------------
// Hardware Scan
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Scan {
    pub src: Source,
    pub host: String,
    pub devices: HashMap<String, Device>,
    aliases: HashMap<String, String>,
    pub elapsed_ms: f64,
    interrupts_cache: Option<Vec<(u32, String)>>,
    recs: Vec<UdevRec>,
    by_path: HashMap<String, usize>,
}

impl Scan {
    pub fn run(src: Source) -> Self {
        let t0 = Instant::now();
        let recs = if src.fake && src.exists("/udev-db.txt") {
            parse_udev_db(&src.read_large("/udev-db.txt").unwrap_or_default())
        } else {
            collect_sysfs_records(&src)
        };
        let mut by_path = HashMap::with_capacity(recs.len());
        for (i, r) in recs.iter().enumerate() {
            by_path.insert(r.path.clone(), i);
        }
        let host = src.hostname();
        let mut scan = Self {
            src,
            host,
            devices: HashMap::with_capacity(192),
            aliases: HashMap::new(),
            elapsed_ms: 0.0,
            interrupts_cache: None,
            recs,
            by_path,
        };
        scan.build();
        scan.elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        scan
    }

    fn add(&mut self, dev: Device) {
        self.devices.entry(dev.id.clone()).or_insert(dev);
    }

    fn rec_by_path(&self, p: &str) -> Option<&UdevRec> {
        self.by_path.get(p).map(|&i| &self.recs[i])
    }

    fn module_of(&self, devpath: &str, driver: &str) -> Option<String> {
        if driver.is_empty() {
            return None;
        }
        let mut m = self.src.link_name(&format!("/sys{devpath}/driver/module"));
        if m.is_empty() {
            if let Some(sub) = self
                .rec_by_path(devpath)
                .and_then(|r| r.props.get("SUBSYSTEM"))
            {
                m = self
                    .src
                    .link_name(&format!("/sys/bus/{sub}/drivers/{driver}/module"));
            }
        }
        if m.is_empty() { None } else { Some(m) }
    }

    fn interrupts(&mut self) -> &[(u32, String)] {
        if self.interrupts_cache.is_none() {
            let mut rows = Vec::new();
            if let Some(txt) = self.src.read_large("/proc/interrupts") {
                for line in txt.lines().skip(1) {
                    if let Some(first) = line.split_whitespace().next() {
                        if let Ok(n) = first.trim_end_matches(':').parse::<u32>() {
                            rows.push((n, line.to_string()));
                        }
                    }
                }
            }
            self.interrupts_cache = Some(rows);
        }
        self.interrupts_cache.as_deref().unwrap_or(&[])
    }

    fn fill_common(&self, dev: &mut Device, r: &UdevRec) {
        dev.devpath = Some(r.path.clone());
        dev.props = r.props.clone();
        dev.subsystem = r.props.get("SUBSYSTEM").cloned().unwrap_or_default();
        let drv = r
            .props
            .get("DRIVER")
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.src.link_name(&format!("/sys{}/driver", r.path)));
        dev.module = self.module_of(&r.path, &drv);
        dev.driver = drv;
        dev.parent = parent_dir(&r.path);
    }

    fn dmi(&self, field: &str) -> String {
        self.src
            .read(&format!("/sys/class/dmi/id/{field}"))
            .unwrap_or_default()
    }

    fn build(&mut self) {
        self.build_computer();
        self.build_firmware();
        self.build_acpi();
        self.build_pci();
        self.build_usb();
        self.build_hid_input();
        self.build_block();
        self.build_cpus();
        self.build_monitors();
        self.build_sound();
        self.build_net();
        self.build_misc();
        self.build_connections();
        self.apply_disabled_state();
    }

    fn apply_disabled_state(&mut self) {
        let disabled = read_disabled_paths(&self.src);
        for d in self.devices.values_mut() {
            if let Some(ref dp) = d.devpath {
                if disabled.contains(dp) {
                    d.problem = Some((22, problem_text(22).to_string()));
                }
            }
        }
    }

    fn build_computer(&mut self) {
        let arch = self.src.machine();
        let name = match arch.as_str() {
            "x86_64" => "ACPI x64-based PC".to_string(),
            "i686" => "ACPI x86-based PC".to_string(),
            "aarch64" => "ACPI ARM64-based PC".to_string(),
            other => format!("ACPI {other}-based PC"),
        };
        let mut d = Device::new("computer", name, "computer");
        d.kind = "synthetic".into();
        let vendor = self.dmi("sys_vendor");
        d.manufacturer = if vendor.is_empty() {
            "(Standard computers)".into()
        } else {
            vendor.clone()
        };
        d.set_extra("System manufacturer", vendor);
        d.set_extra("System model", self.dmi("product_name"));
        let bb = [self.dmi("board_vendor"), self.dmi("board_name")]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        d.set_extra("Baseboard", bb);
        d.set_extra("Architecture", arch.clone());
        d.set_extra("Kernel release", self.src.kernel_release());
        if arch.starts_with("x86") || arch.starts_with('i') {
            d.hwids.push("acpiapic".into());
        }
        self.add(d);
    }

    fn build_firmware(&mut self) {
        if !self.src.exists("/sys/firmware/efi") {
            return;
        }
        let mut d = Device::new("firmware", "System Firmware", "firmware");
        d.kind = "synthetic".into();
        let bv = self.dmi("bios_vendor");
        d.manufacturer = bv.clone();
        d.set_extra("Firmware vendor", bv);
        d.set_extra("Firmware version", self.dmi("bios_version"));
        d.set_extra("Firmware date", self.dmi("bios_date"));
        d.set_extra("Firmware type", "UEFI");
        d.conn_parent = Some("computer".into());
        self.add(d);
    }

    fn build_acpi(&mut self) {
        let acpi_indices: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.props.get("SUBSYSTEM").map(String::as_str) == Some("acpi"))
            .map(|(i, _)| i)
            .collect();
        for idx in acpi_indices {
            let r = self.recs[idx].clone();
            let p = &r.path;
            let mut hid = self.src.attr(p, "hid").unwrap_or_default();
            if hid.is_empty() {
                if let Some(m) = r.props.get("MODALIAS") {
                    if let Some(rest) = m.strip_prefix("acpi:") {
                        hid = rest.split(':').next().unwrap_or("").to_string();
                    }
                }
            }
            if hid.is_empty() {
                continue;
            }
            let name_opt = if hid == "PNP0A08" {
                Some("PCI Express Root Complex")
            } else if acpi_skip(&hid) {
                continue;
            } else {
                acpi_name(&hid)
            };
            let status = self.src.attr(p, "status");
            let present = status
                .as_deref()
                .map(|s| {
                    let t = s.trim();
                    !t.is_empty() && t != "0"
                })
                .unwrap_or(true);
            let label = name_opt
                .map(String::from)
                .unwrap_or_else(|| format!("ACPI device {hid}"));
            let mut d = Device::new(p.clone(), label, "system");
            d.kind = "acpi".into();
            d.hidden = name_opt.is_none() || !present;
            d.faded = !present;
            self.fill_common(&mut d, &r);
            d.manufacturer = "(Standard system devices)".into();
            d.hwids = vec![format!("ACPI\\{hid}"), format!("*{hid}")];
            if let Some(m) = r.props.get("MODALIAS") {
                d.compatids = m
                    .split(':')
                    .skip(2)
                    .filter(|c| !c.is_empty())
                    .map(|c| format!("ACPI\\{c}"))
                    .collect();
            }
            if let Some(ap) = self.src.attr(p, "path") {
                d.set_extra("ACPI path", ap);
            }
            if let Some(st) = status {
                d.set_extra("ACPI status", st);
            }
            if hid == "PNP0A08" {
                self.aliases.insert("/devices/pci0000:00".into(), p.clone());
                let pci_roots: Vec<String> = self
                    .recs
                    .iter()
                    .filter(|pr| {
                        pr.path.starts_with("/devices/pci")
                            && pr.path.bytes().filter(|&b| b == b'/').count() == 2
                    })
                    .map(|pr| pr.path.clone())
                    .collect();
                for pr in pci_roots {
                    if self
                        .src
                        .realpath_sys(&format!("/sys{pr}/firmware_node"))
                        .as_deref()
                        == Some(p.as_str())
                    {
                        self.aliases.insert(pr, p.clone());
                    }
                }
            }
            self.add(d);
        }
    }

    fn pci_category(cls: &str) -> &'static str {
        let c2 = cls.get(0..2).unwrap_or("");
        let c4 = cls.get(0..4).unwrap_or("");
        if c2 == "03" {
            return "display";
        }
        if matches!(c4, "0101" | "0106") {
            return "hdc";
        }
        if c2 == "01" {
            return "scsiadapter";
        }
        if matches!(c2, "02" | "0d") {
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

    fn build_pci(&mut self) {
        let indices: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.props.get("SUBSYSTEM").map(String::as_str) == Some("pci"))
            .map(|(i, _)| i)
            .collect();
        for idx in indices {
            let r = self.recs[idx].clone();
            let p = &r.path;
            let cls_raw = r
                .props
                .get("PCI_CLASS")
                .cloned()
                .or_else(|| self.src.attr(p, "class"))
                .unwrap_or_default();
            let cls_num = u32::from_str_radix(cls_raw.trim().trim_start_matches("0x"), 16).unwrap_or(0);
            let cls = format!("{cls_num:06x}");
            let drv = r
                .props
                .get("DRIVER")
                .cloned()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| self.src.link_name(&format!("/sys{p}/driver")));
            let needs = !PCI_NO_DRIVER_NEEDED.iter().any(|pre| cls.starts_with(pre));
            let cat = Self::pci_category(&cls);

            let pci_id = r.props.get("PCI_ID").cloned().unwrap_or_else(|| {
                let v = self.src.attr(p, "vendor").unwrap_or_default();
                let d = self.src.attr(p, "device").unwrap_or_default();
                format!(
                    "{}:{}",
                    v.trim_start_matches("0x"),
                    d.trim_start_matches("0x")
                )
            });
            let mut parts = pci_id.split(':');
            let vid = parts.next().unwrap_or("");
            let did = parts.next().unwrap_or("");
            let mut vendor = r
                .props
                .get("ID_VENDOR_FROM_DATABASE")
                .cloned()
                .unwrap_or_default();
            let mut model = r
                .props
                .get("ID_MODEL_FROM_DATABASE")
                .cloned()
                .unwrap_or_default();
            if vendor.is_empty() || model.is_empty() {
                let (v2, m2) = self.src.ids_lookup("pci.ids", vid, did);
                if vendor.is_empty() {
                    vendor = v2;
                }
                if model.is_empty() {
                    model = m2;
                }
            }
            let mut name = join_name(&short_vendor(&vendor), &model);
            if name.is_empty() {
                name = "PCI Device".into();
            }
            let mut d = Device::new(p.clone(), name, cat);
            d.kind = "pci".into();
            self.fill_common(&mut d, &r);
            d.driver = drv.clone();
            d.manufacturer = if vendor.is_empty() {
                "(Unknown)".into()
            } else {
                vendor.clone()
            };
            let slot = r
                .props
                .get("PCI_SLOT_NAME")
                .cloned()
                .unwrap_or_else(|| basename(p).to_string());
            d.location = parse_pci_location(&slot);

            let rev = self.src.attr(p, "revision").unwrap_or_default();
            let subsys = r.props.get("PCI_SUBSYS_ID").cloned().unwrap_or_default();
            let mut sparts = subsys.split(':');
            let sv = sparts.next().unwrap_or("");
            let sd = sparts.next().unwrap_or("");
            let vh = hexid(vid, 4);
            let dh = hexid(did, 4);
            let sub = if !sv.is_empty() && !sd.is_empty() {
                format!("{}{}", hexid(sd, 4), hexid(sv, 4))
            } else {
                String::new()
            };
            let cls_up = cls.to_ascii_uppercase();
            let cls4_up = cls_up.get(0..4).unwrap_or("").to_string();
            let mut ids = Vec::new();
            if !sub.is_empty() {
                if !rev.is_empty() {
                    ids.push(format!(
                        "PCI\\VEN_{vh}&DEV_{dh}&SUBSYS_{sub}&REV_{}",
                        hexid(&rev, 2)
                    ));
                }
                ids.push(format!("PCI\\VEN_{vh}&DEV_{dh}&SUBSYS_{sub}"));
            }
            ids.push(format!("PCI\\VEN_{vh}&DEV_{dh}&CC_{cls_up}"));
            ids.push(format!("PCI\\VEN_{vh}&DEV_{dh}&CC_{cls4_up}"));
            d.hwids = ids;
            d.compatids = vec![
                format!("PCI\\VEN_{vh}&CC_{cls_up}"),
                format!("PCI\\VEN_{vh}"),
                format!("PCI\\CC_{cls_up}"),
                format!("PCI\\CC_{cls4_up}"),
            ];

            let cls_desc = [
                r.props.get("ID_PCI_CLASS_FROM_DATABASE"),
                r.props.get("ID_PCI_SUBCLASS_FROM_DATABASE"),
                r.props.get("ID_PCI_INTERFACE_FROM_DATABASE"),
            ]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" / ");
            d.set_extra("PCI class", format!("{cls_desc} (0x{cls})"));
            if !sv.is_empty() {
                d.set_extra(
                    "Subsystem",
                    format!("{}:{}", sv.to_ascii_lowercase(), sd.to_ascii_lowercase()),
                );
            }
            d.set_extra("Revision", rev);
            if drv.is_empty() && needs {
                d.problem = Some((28, problem_text(28).into()));
                d.category = "other".into();
            } else if drv.is_empty() {
                d.set_extra(
                    "Driver note",
                    "No driver files are required or have been loaded for this device.",
                );
            }
            d.resources = self.pci_resources(p, &slot);
            if cat == "system" && cls.starts_with("0403") {
                let sv_name = short_vendor(&vendor);
                d.name = if sv_name.is_empty() {
                    "High Definition Audio Controller".into()
                } else {
                    format!("{sv_name} High Definition Audio Controller")
                };
                d.set_extra("Model", model);
            }
            self.add(d);
        }
    }

    fn pci_resources(&mut self, p: &str, slot: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if let Some(res_txt) = self.src.attr(p, "resource") {
            for line in res_txt.lines() {
                let mut it = line.split_whitespace();
                let (Some(sa), Some(sb), Some(sf)) = (it.next(), it.next(), it.next()) else {
                    continue;
                };
                let Ok(a) = u64::from_str_radix(sa.trim_start_matches("0x"), 16) else {
                    continue;
                };
                let Ok(b) = u64::from_str_radix(sb.trim_start_matches("0x"), 16) else {
                    continue;
                };
                let Ok(fl) = u64::from_str_radix(sf.trim_start_matches("0x"), 16) else {
                    continue;
                };
                if a == 0 && b == 0 {
                    continue;
                }
                if (fl & 0x100) != 0 {
                    out.push(("I/O Range".into(), format!("{a:04X} - {b:04X}")));
                } else if (fl & 0x200) != 0 {
                    out.push(("Memory Range".into(), format!("{a:016X} - {b:016X}")));
                }
            }
        }
        let msi = self.src.listdir(&format!("/sys{p}/msi_irqs"));
        let mut nums: Vec<u32> = msi.iter().filter_map(|s| s.parse::<u32>().ok()).collect();
        nums.sort_unstable();
        if !nums.is_empty() {
            for n in nums {
                out.push(("IRQ".into(), format!("0x{n:08X} ({n})")));
            }
        } else if let Some(irq) = self.src.attr(p, "irq") {
            if let Ok(n) = irq.parse::<u32>() {
                if n > 0 {
                    out.push(("IRQ".into(), format!("0x{n:08X} ({n})")));
                }
            }
        }
        if !out.iter().any(|(k, _)| k == "IRQ") {
            let short = if slot.matches(':').count() == 2 {
                slot.split_once(':').map(|(_, r)| r).unwrap_or(slot)
            } else {
                slot
            }
            .to_string();
            let irqs: Vec<u32> = self
                .interrupts()
                .iter()
                .filter(|(_, ln)| ln.split_whitespace().any(|tok| tok == short))
                .map(|(n, _)| *n)
                .collect();
            for n in irqs {
                out.push(("IRQ".into(), format!("0x{n:08X} ({n})")));
            }
        }
        out
    }

    fn usb_name(&mut self, r: &UdevRec) -> (String, String) {
        let mut vendor = sanitize_hw_str(&decode_enc(
            r.props.get("ID_VENDOR_ENC").map(String::as_str).unwrap_or(""),
        ));
        if vendor.is_empty() {
            vendor = r
                .props
                .get("ID_VENDOR_FROM_DATABASE")
                .map(|s| sanitize_hw_str(s))
                .unwrap_or_default();
        }
        let mut model = sanitize_hw_str(&decode_enc(
            r.props.get("ID_MODEL_ENC").map(String::as_str).unwrap_or(""),
        ));
        if model.is_empty()
            || (model.len() == 4 && model.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            if let Some(m) = r.props.get("ID_MODEL_FROM_DATABASE") {
                let clean = sanitize_hw_str(m);
                if !clean.is_empty() {
                    model = clean;
                }
            }
        }
        if let Some(am) = self.src.attr(&r.path, "product") {
            let clean = sanitize_hw_str(&am);
            if !clean.is_empty() {
                model = clean;
            }
        }
        if let Some(av) = self.src.attr(&r.path, "manufacturer") {
            let clean = sanitize_hw_str(&av);
            if !clean.is_empty() {
                vendor = clean;
            }
        }
        if model.is_empty() {
            let vid = r
                .props
                .get("ID_VENDOR_ID")
                .cloned()
                .or_else(|| self.src.attr(&r.path, "idVendor"))
                .unwrap_or_default();
            let pid = r
                .props
                .get("ID_MODEL_ID")
                .cloned()
                .or_else(|| self.src.attr(&r.path, "idProduct"))
                .unwrap_or_default();
            let (v2, m2) = self.src.ids_lookup("usb.ids", &vid, &pid);
            if vendor.is_empty() {
                vendor = v2;
            }
            model = m2;
        }
        let joined = dedupe_words(&join_name(&short_vendor(&vendor), &model));
        (
            if joined.is_empty() {
                "USB Device".into()
            } else {
                joined
            },
            vendor,
        )
    }

    fn usb_ids(&self, r: &UdevRec, mi: Option<&str>) -> Vec<String> {
        let vid_s = r
            .props
            .get("ID_VENDOR_ID")
            .or_else(|| r.props.get("ID_USB_VENDOR_ID"))
            .cloned()
            .or_else(|| self.src.attr(&r.path, "idVendor"))
            .unwrap_or_default();
        let pid_s = r
            .props
            .get("ID_MODEL_ID")
            .or_else(|| r.props.get("ID_USB_MODEL_ID"))
            .cloned()
            .or_else(|| self.src.attr(&r.path, "idProduct"))
            .unwrap_or_default();
        let vid = hexid(&vid_s, 4);
        let pid = hexid(&pid_s, 4);
        let rev = r
            .props
            .get("ID_REVISION")
            .map(|s| s.to_ascii_uppercase())
            .unwrap_or_default();
        let tail = mi.map(|m| format!("&MI_{m}")).unwrap_or_default();
        let mut ids = Vec::new();
        if !rev.is_empty() {
            ids.push(format!("USB\\VID_{vid}&PID_{pid}&REV_{rev}{tail}"));
        }
        ids.push(format!("USB\\VID_{vid}&PID_{pid}{tail}"));
        ids
    }

    fn usb_common(&self, d: &mut Device, r: &UdevRec, speed: &str) {
        if let Ok(sp) = speed.parse::<i64>() {
            d.set_extra("USB speed", format!("{} Mbit/s", format_num_i64(sp)));
        }
        if let Some(v) = self.src.attr(&r.path, "version") {
            d.set_extra("USB version", v.trim().to_string());
        }
        if let Some(bn) = r.props.get("BUSNUM") {
            d.set_extra("Bus number", bn.trim_start_matches('0'));
        }
        if let Some(dn) = r.props.get("DEVNUM") {
            d.set_extra("Address", dn.trim_start_matches('0'));
        }
        if let Some(sn) = r.props.get("ID_SERIAL_SHORT") {
            d.set_extra("Serial number", sn.clone());
        }
        if let Some(mp) = self.src.attr(&r.path, "bMaxPower") {
            if !mp.is_empty() {
                d.set_extra("Power", format!("{mp} maximum"));
            }
        }
    }

    fn build_usb(&mut self) {
        let dev_indices: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.props.get("SUBSYSTEM").map(String::as_str) == Some("usb")
                    && r.props.get("DEVTYPE").map(String::as_str) == Some("usb_device")
            })
            .map(|(i, _)| i)
            .collect();

        for idx in dev_indices {
            let r = self.recs[idx].clone();
            let p = r.path.clone();
            let base = basename(&p).to_string();
            let ifaces: Vec<UdevRec> = self
                .recs
                .iter()
                .filter(|x| {
                    x.props.get("SUBSYSTEM").map(String::as_str) == Some("usb")
                        && x.props.get("DEVTYPE").map(String::as_str) == Some("usb_interface")
                        && parent_dir(&x.path).as_deref() == Some(p.as_str())
                })
                .cloned()
                .collect();
            let dclass = self
                .src
                .attr(&p, "bDeviceClass")
                .unwrap_or_else(|| "00".into())
                .to_ascii_lowercase();
            let (name, vendor) = self.usb_name(&r);
            let speed = self.src.attr(&p, "speed").unwrap_or_default();
            let port = base.rsplit(['.', '-']).next().unwrap_or("");
            let hub = parent_dir(&p)
                .map(|pp| basename(&pp).to_string())
                .unwrap_or_default();
            let loc = if base.contains('-') {
                format!("Port {port} on USB hub {hub}")
            } else {
                String::new()
            };
            let authorized = self.src.attr(&p, "authorized");

            let is_root_hub = base
                .strip_prefix("usb")
                .map(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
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
                    None => "USB Root Hub".into(),
                };
                let mut d = Device::new(p.clone(), label, "usb");
                d.kind = "usb".into();
                self.fill_common(&mut d, &r);
                if let Some(first) = ifaces.first() {
                    d.driver = first
                        .props
                        .get("DRIVER")
                        .cloned()
                        .unwrap_or_else(|| "hub".into());
                    d.module = self.module_of(&first.path, &d.driver);
                }
                d.manufacturer = "(Standard USB HUBs)".into();
                d.icon = Some("usbhub".into());
                let speed_num = speed.parse::<u32>().unwrap_or(0);
                let vid = hexid(
                    r.props.get("ID_VENDOR_ID").map(String::as_str).unwrap_or(""),
                    4,
                );
                let pid = hexid(
                    r.props.get("ID_MODEL_ID").map(String::as_str).unwrap_or(""),
                    4,
                );
                d.hwids = vec![format!(
                    "USB\\ROOT_HUB{}&VID{vid}&PID{pid}",
                    if speed_num >= 5000 { "30" } else { "20" }
                )];
                self.usb_common(&mut d, &r, &speed);
                self.add(d);
                continue;
            }

            if dclass == "09" {
                let fast = speed.parse::<u32>().unwrap_or(0) >= 5000;
                let mut d = Device::new(
                    p.clone(),
                    if fast {
                        "Generic SuperSpeed USB Hub"
                    } else {
                        "Generic USB Hub"
                    },
                    "usb",
                );
                d.kind = "usb".into();
                self.fill_common(&mut d, &r);
                if let Some(first) = ifaces.first() {
                    if let Some(drv) = first.props.get("DRIVER") {
                        if !drv.is_empty() {
                            d.driver = drv.clone();
                        }
                    }
                    d.module = self.module_of(&first.path, &d.driver);
                }
                d.manufacturer = "(Generic USB Hub)".into();
                d.icon = Some("usbhub".into());
                d.location = loc;
                d.hwids = self.usb_ids(&r, None);
                d.compatids = vec!["USB\\Class_09".into(), "USB\\DevClass_09".into()];
                d.set_extra("Bus reported device description", name);
                self.usb_common(&mut d, &r, &speed);
                self.add(d);
                continue;
            }

            let composite = ifaces.len() > 1;
            if composite {
                let mut d = Device::new(p.clone(), "USB Composite Device", "usb");
                d.kind = "usb".into();
                self.fill_common(&mut d, &r);
                d.manufacturer = "(Standard USB Host Controller)".into();
                d.location = loc.clone();
                d.icon = Some("usbdev".into());
                d.hwids = self.usb_ids(&r, None);
                d.compatids = vec![
                    "USB\\COMPOSITE".into(),
                    format!("USB\\Class_{}", dclass.to_ascii_uppercase()),
                ];
                d.set_extra("Bus reported device description", name.clone());
                self.usb_common(&mut d, &r, &speed);
                if authorized.as_deref() == Some("0") {
                    d.problem = Some((22, problem_text(22).into()));
                }
                self.add(d);
            }
            for itf in &ifaces {
                self.build_usb_interface(itf, &r, &name, &vendor, &loc, &speed, composite);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_usb_interface(
        &mut self,
        itf: &UdevRec,
        dev_rec: &UdevRec,
        name: &str,
        vendor: &str,
        loc: &str,
        speed: &str,
        composite: bool,
    ) {
        let p = &itf.path;
        let cls_raw = self.src.attr(p, "bInterfaceClass").unwrap_or_else(|| {
            itf.props
                .get("INTERFACE")
                .and_then(|s| s.split('/').next())
                .unwrap_or("0")
                .to_string()
        });
        let cls = format!(
            "{:02x}",
            u32::from_str_radix(cls_raw.trim(), 16).unwrap_or(0)
        );
        let drv = itf
            .props
            .get("DRIVER")
            .cloned()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.src.link_name(&format!("/sys{p}/driver")));
        let mi = self
            .src
            .attr(p, "bInterfaceNumber")
            .unwrap_or_else(|| "00".into())
            .to_ascii_uppercase();
        if !drv.is_empty() && matches!(cls.as_str(), "03" | "01") {
            return;
        }
        let pre = format!("{p}/");
        let has_shown_child = self.recs.iter().any(|x| {
            x.path.starts_with(&pre)
                && matches!(
                    x.props.get("SUBSYSTEM").map(String::as_str),
                    Some(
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
                )
        });
        if !drv.is_empty() && has_shown_child && cls != "08" {
            return;
        }
        let (label, mut cat) = match cls.as_str() {
            "08" => ("USB Mass Storage Device".to_string(), "usb"),
            "e0" => (name.to_string(), "bluetooth"),
            "0e" => (name.to_string(), "camera"),
            "11" => {
                let l = if name.to_ascii_lowercase().contains("billboard") {
                    name.to_string()
                } else if !name.is_empty() {
                    format!("{name} (USB Billboard Device)")
                } else {
                    "USB Billboard Device".into()
                };
                (l, "usbdevice")
            }
            _ => (name.to_string(), "usbdevice"),
        };
        let needs = !USB_NO_DRIVER_NEEDED.contains(&cls.as_str());
        if drv.is_empty() && needs {
            cat = "other";
        }
        let mut d = Device::new(p.clone(), label, cat);
        d.kind = "usbif".into();
        self.fill_common(&mut d, itf);
        d.driver = drv.clone();
        d.module = self.module_of(p, &drv);
        d.manufacturer = if vendor.is_empty() {
            "(Unknown)".into()
        } else {
            vendor.to_string()
        };
        let mi_num = u32::from_str_radix(&mi, 16).unwrap_or(0);
        d.location = if composite {
            format!("{loc}, interface {mi_num}")
        } else {
            loc.to_string()
        };
        if matches!(cat, "usbdevice" | "usb") {
            d.icon = Some("usbdev".into());
        }
        d.hwids = self.usb_ids(dev_rec, if composite { Some(&mi) } else { None });
        let sub = self
            .src
            .attr(p, "bInterfaceSubClass")
            .unwrap_or_else(|| "00".into())
            .to_ascii_uppercase();
        let proto = self
            .src
            .attr(p, "bInterfaceProtocol")
            .unwrap_or_else(|| "00".into())
            .to_ascii_uppercase();
        let clsu = cls.to_ascii_uppercase();
        d.compatids = vec![
            format!("USB\\Class_{clsu}&SubClass_{sub}&Prot_{proto}"),
            format!("USB\\Class_{clsu}&SubClass_{sub}"),
            format!("USB\\Class_{clsu}"),
        ];
        d.set_extra("Bus reported device description", name.to_string());
        d.set_extra("USB interface class", format!("0x{cls}"));
        if !composite {
            self.usb_common(&mut d, dev_rec, speed);
            d.parent = parent_dir(&dev_rec.path);
        }
        if drv.is_empty() && needs {
            d.problem = Some((28, problem_text(28).into()));
        } else if drv.is_empty() {
            d.set_extra(
                "Driver note",
                "No driver files are required or have been loaded for this device.",
            );
        }
        self.add(d);
    }

    fn build_hid_input(&mut self) {
        let hid_indices: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.props.get("SUBSYSTEM").map(String::as_str) == Some("hid"))
            .map(|(i, _)| i)
            .collect();
        for idx in hid_indices {
            let r = self.recs[idx].clone();
            let p = &r.path;
            let mut hname = dedupe_words(
                r.props
                    .get("HID_NAME")
                    .map(|s| s.trim())
                    .unwrap_or(""),
            );
            if hname.is_empty() {
                hname = "HID device".into();
            }
            let mut d = Device::new(p.clone(), hname.clone(), "hid");
            d.kind = "hid".into();
            self.fill_common(&mut d, &r);
            let hid_id = r
                .props
                .get("HID_ID")
                .map(String::as_str)
                .unwrap_or("0:0:0");
            let mut hp = hid_id.split(':');
            let bus = hp.next().unwrap_or("0");
            let vid = hp.next().unwrap_or("0");
            let pid = hp.next().unwrap_or("0");
            let bus4 = suffix_n(bus, 4).to_ascii_uppercase();
            let busname = match bus4.as_str() {
                "0003" => "USB",
                "0005" => "Bluetooth",
                "0018" => "I2C",
                _ => "",
            };
            d.set_extra("Bus reported device description", hname.clone());
            d.set_extra("HID bus", if busname.is_empty() { bus } else { busname });

            let mut mi_opt: Option<String> = None;
            if let Some(up) = parent_dir(p) {
                if let Some(usbif) = self.rec_by_path(&up).cloned() {
                    if usbif.props.get("DEVTYPE").map(String::as_str) == Some("usb_interface") {
                        let mi = self
                            .src
                            .attr(&usbif.path, "bInterfaceNumber")
                            .unwrap_or_else(|| "00".into())
                            .to_ascii_uppercase();
                        if let Some(devp) = parent_dir(&usbif.path) {
                            if let Some(devr) = self.rec_by_path(&devp) {
                                let mut m = decode_enc(
                                    devr.props.get("ID_VENDOR_ENC").map(String::as_str).unwrap_or(""),
                                );
                                if m.is_empty() {
                                    m = devr
                                        .props
                                        .get("ID_VENDOR_FROM_DATABASE")
                                        .cloned()
                                        .unwrap_or_default();
                                }
                                if !m.is_empty()
                                    && hname
                                        .to_ascii_lowercase()
                                        .starts_with(&format!("{} ", m.to_ascii_lowercase()))
                                {
                                    hname = join_name(&short_vendor(&m), hname[m.len()..].trim());
                                }
                                d.manufacturer = m;
                            }
                        }
                        let mi_n = u32::from_str_radix(&mi, 16).unwrap_or(0);
                        d.location = format!(
                            "{} Input Device, interface {mi_n}",
                            if busname.is_empty() { "USB" } else { busname }
                        );
                        d.name = if busname.is_empty() {
                            hname
                        } else {
                            format!("{hname} ({busname} Input Device)")
                        };
                        mi_opt = Some(mi);
                    }
                }
            }
            let mi_tail = mi_opt.as_deref().map(|m| format!("&MI_{m}")).unwrap_or_default();
            d.hwids = vec![format!(
                "HID\\VID_{}&PID_{}{mi_tail}",
                hexid(suffix_n(vid, 4), 4),
                hexid(suffix_n(pid, 4), 4)
            )];
            d.compatids = vec![
                format!(
                    "HID_DEVICE_SYSTEM_{}",
                    if busname.is_empty() { "BUS" } else { busname }
                ),
                "HID_DEVICE".into(),
            ];
            if d.driver.is_empty() {
                d.problem = Some((28, problem_text(28).into()));
                d.category = "other".into();
            }
            self.add(d);
        }

        let input_indices: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.props.get("SUBSYSTEM").map(String::as_str) == Some("input")
                    && !r.props.contains_key("DEVNAME")
                    && is_input_node(&r.path)
            })
            .map(|(i, _)| i)
            .collect();
        for idx in input_indices {
            let r = self.recs[idx].clone();
            let p = &r.path;
            let raw_name = sanitize_hw_str(
                &r.props
                    .get("NAME")
                    .map(|s| s.trim_matches('"').trim().to_string())
                    .filter(|s| !s.is_empty())
                    .or_else(|| self.src.attr(p, "name"))
                    .unwrap_or_default(),
            );
            let mut name = dedupe_words(&raw_name);
            if name.is_empty() {
                name = "Input device".into();
            }
            let is_bt = r.props.get("ID_BUS").map(String::as_str) == Some("bluetooth");
            let virtual_dev = p.starts_with("/devices/virtual/") && !is_bt;
            let is_kbd = r.props.get("ID_INPUT_KEYBOARD").map(String::as_str) == Some("1");
            let is_mouse = r.props.get("ID_INPUT_MOUSE").map(String::as_str) == Some("1")
                || r.props.get("ID_INPUT_TOUCHPAD").map(String::as_str) == Some("1")
                || r.props.get("ID_INPUT_TABLET").map(String::as_str) == Some("1")
                || r.props.get("ID_INPUT_POINTINGSTICK").map(String::as_str) == Some("1");
            let is_joy = r.props.get("ID_INPUT_JOYSTICK").map(String::as_str) == Some("1");
            let is_key = r.props.get("ID_INPUT_KEY").map(String::as_str) == Some("1");

            let mut cat = if is_kbd {
                if p.contains("i8042") {
                    name = "Standard PS/2 Keyboard".into();
                }
                Some("keyboard")
            } else if is_mouse {
                Some("mouse")
            } else if is_joy {
                name = format!("{name} (game controller)");
                Some("hid")
            } else if is_key && !virtual_dev && p.contains("/0003:") {
                let low = name.to_ascii_lowercase();
                name = if low.contains("system control") {
                    "HID-compliant system controller".into()
                } else {
                    "HID-compliant consumer control device".into()
                };
                Some("hid")
            } else if virtual_dev {
                Some("softwaredevice")
            } else {
                None
            };
            let Some(mut c) = cat.take() else {
                continue;
            };
            if virtual_dev {
                c = "softwaredevice";
            }
            let mut d = Device::new(p.clone(), name, c);
            d.kind = "input".into();
            self.fill_common(&mut d, &r);
            let prod = r.props.get("PRODUCT").map(String::as_str).unwrap_or("0/0/0/0");
            let mut pp = prod.split('/');
            let bus = pp.next().unwrap_or("0");
            let vid = pp.next().unwrap_or("0");
            let pid = pp.next().unwrap_or("0");
            d.hwids = vec![format!(
                "INPUT\\BUS_{}&VID_{}&PID_{}",
                hexid(bus, 4),
                hexid(vid, 4),
                hexid(pid, 4)
            )];
            d.set_extra("Input device name", raw_name);
            if let Some(phys) = r.props.get("PHYS") {
                d.set_extra("Physical path", phys.trim_matches('"'));
            }
            let pre = format!("{p}/");
            let nodes: Vec<String> = self
                .recs
                .iter()
                .filter(|x| x.path.starts_with(&pre))
                .filter_map(|x| x.props.get("DEVNAME").cloned())
                .filter(|s| !s.is_empty())
                .collect();
            if !nodes.is_empty() {
                d.set_extra("Device nodes", nodes.join(", "));
                if d.driver.is_empty() {
                    d.driver = "evdev".into();
                }
            }
            let grand = parent_dir(p).and_then(|u| parent_dir(&u));
            if let Some(gp) = grand {
                if let Some(hidr) = self.rec_by_path(&gp).cloned() {
                    if hidr.props.get("SUBSYSTEM").map(String::as_str) == Some("hid") {
                        if let Some(hdev) = self.devices.get(&gp) {
                            d.manufacturer = hdev.manufacturer.clone();
                            d.location = format!("on {}", hdev.name);
                        } else {
                            d.location = "on HID".into();
                        }
                        if let Some(hdrv) = hidr.props.get("DRIVER") {
                            if !hdrv.is_empty() {
                                d.driver = hdrv.clone();
                            }
                        }
                        d.module = self.module_of(&gp, &d.driver);
                    }
                }
            }
            if p.contains("i8042") {
                d.manufacturer = "(Standard keyboards)".into();
                d.location = "plugged in to keyboard port".into();
                let up = parent_dir(p).unwrap_or_default();
                let drv = self
                    .rec_by_path(&up)
                    .and_then(|x| x.props.get("DRIVER").cloned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "atkbd".into());
                d.driver = drv.clone();
                d.module = self.module_of(&up, &drv);
            } else if virtual_dev {
                d.manufacturer = "(Software device)".into();
                d.location = "Created by a program (uinput)".into();
            }
            if c == "softwaredevice" && !is_kbd && !is_mouse {
                d.hidden = true;
            }
            self.add(d);
        }
    }

    fn build_block(&mut self) {
        let indices: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.props.get("SUBSYSTEM").map(String::as_str) == Some("block")
                    && r.props.get("DEVTYPE").map(String::as_str) == Some("disk")
            })
            .map(|(i, _)| i)
            .collect();
        for idx in indices {
            let r = self.recs[idx].clone();
            let p = &r.path;
            let kname = basename(p);
            if kname.starts_with("loop")
                || kname.starts_with("ram")
                || kname.starts_with("dm-")
                || kname.starts_with("md")
                || kname.starts_with("nbd")
            {
                continue;
            }
            let size = self.src.attr(p, "size");
            if kname.starts_with("zram") {
                let mut d = Device::new(
                    p.clone(),
                    format!("{kname} compressed RAM disk"),
                    "softwaredevice",
                );
                d.kind = "block".into();
                self.fill_common(&mut d, &r);
                d.manufacturer = "(Linux kernel)".into();
                d.driver = "zram".into();
                d.module = Some("zram".into());
                d.icon = Some("disk".into());
                self.fill_disk_extra(&mut d, &r, size.as_deref());
                self.add(d);
                continue;
            }
            let cat = if kname.starts_with("sr") { "cdrom" } else { "disk" };
            let mut model = decode_enc(r.props.get("ID_MODEL_ENC").map(String::as_str).unwrap_or(""));
            if model.is_empty() {
                model = r
                    .props
                    .get("ID_MODEL")
                    .map(|s| s.replace('_', " "))
                    .unwrap_or_default();
            }
            if model.is_empty() {
                model = self
                    .src
                    .attr(p, "device/model")
                    .unwrap_or_else(|| kname.to_string());
            }
            let mut vendor = r
                .props
                .get("ID_VENDOR")
                .map(|s| s.replace('_', " ").trim().to_string())
                .unwrap_or_default();
            let id_bus = r.props.get("ID_BUS").map(String::as_str).unwrap_or("");
            if matches!(id_bus, "ata" | "nvme") || vendor.eq_ignore_ascii_case("ATA") {
                vendor.clear();
            }
            let mut name = join_name(&vendor, model.trim());
            if id_bus == "usb" {
                name = format!("{name} USB Device");
            }
            let mut d = Device::new(p.clone(), name, cat);
            d.kind = "block".into();
            self.fill_common(&mut d, &r);
            let drvp = parent_dir(p).and_then(|u| parent_dir(&u)).unwrap_or_default();
            if kname.starts_with("nvme") {
                d.driver = "nvme".into();
                let ctrl = kname
                    .rfind('n')
                    .filter(|&i| i > 4 && kname[i + 1..].bytes().all(|b| b.is_ascii_digit()))
                    .map(|i| &kname[..i])
                    .unwrap_or(kname);
                let pci = self
                    .src
                    .realpath_sys(&format!("/sys/class/nvme/{ctrl}/device"));
                d.module = pci
                    .as_deref()
                    .and_then(|pp| self.module_of(pp, "nvme"))
                    .or_else(|| Some("nvme".into()));
                if let Some(ref pp) = pci {
                    if let Some(pdev) = self.devices.get(pp) {
                        d.location = format!("on {}", pdev.name);
                    }
                }
            } else {
                let drv = self
                    .rec_by_path(&drvp)
                    .and_then(|x| x.props.get("DRIVER").cloned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        let ln = self.src.link_name(&format!("/sys{drvp}/driver"));
                        if ln.is_empty() { "sd".into() } else { ln }
                    });
                d.module = self
                    .module_of(&drvp, &drv)
                    .or_else(|| if drv == "sd" { Some("sd_mod".into()) } else { None });
                d.driver = drv;
                let hctl = basename(&drvp);
                let hparts: Vec<&str> = hctl.split(':').collect();
                if hparts.len() == 4
                    && hparts
                        .iter()
                        .all(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
                {
                    d.location = format!(
                        "Bus Number {}, Target Id {}, LUN {}",
                        hparts[1], hparts[2], hparts[3]
                    );
                }
            }
            d.manufacturer = if !vendor.is_empty() {
                vendor
            } else {
                model
                    .split_whitespace()
                    .next()
                    .unwrap_or("(Standard disk drives)")
                    .to_string()
            };
            let bus_up = if id_bus.is_empty() { "SCSI" } else { id_bus }.to_ascii_uppercase();
            let id_mod = r
                .props
                .get("ID_MODEL")
                .map(|s| s.replace(' ', "_"))
                .unwrap_or_default();
            d.hwids = vec![format!("{bus_up}\\Disk{id_mod}")];
            d.compatids = vec![if cat == "disk" { "GenDisk" } else { "GenCdRom" }.into()];
            self.fill_disk_extra(&mut d, &r, size.as_deref());
            self.add(d);
        }
    }

    fn fill_disk_extra(&self, d: &mut Device, r: &UdevRec, size: Option<&str>) {
        if let Some(sz) = size {
            if let Ok(sectors) = sz.parse::<u64>() {
                let bytes = sectors.saturating_mul(512);
                let gb = bytes as f64 / 1e9;
                d.set_extra("Capacity", format!("{gb:.1} GB ({})", format_bytes(bytes)));
            }
        }
        if let Some(dn) = r.props.get("DEVNAME") {
            d.set_extra("Device name", dn.clone());
        }
        if let Some(sn) = r.props.get("ID_SERIAL_SHORT") {
            d.set_extra("Serial number", sn.clone());
        }
        if let Some(rv) = r.props.get("ID_REVISION") {
            d.set_extra("Firmware revision", rv.clone());
        }
        if let Some(pt) = r.props.get("ID_PART_TABLE_TYPE") {
            d.set_extra("Partition table", pt.clone());
        }
        if let Some(dp) = d.devpath.clone() {
            let rem = if self.src.attr(&dp, "removable").as_deref() == Some("1") {
                "Yes"
            } else {
                "No"
            };
            d.set_extra("Removable", rem);
            let rot = match self.src.attr(&dp, "queue/rotational").as_deref() {
                Some("1") => "Yes",
                Some("0") => "No (solid state)",
                _ => "",
            };
            d.set_extra("Rotational", rot);
        }
    }

    fn build_cpus(&mut self) {
        let info = self.src.read_large("/proc/cpuinfo").unwrap_or_default();
        let mut names: HashMap<String, String> = HashMap::new();
        let mut vendors: HashMap<String, String> = HashMap::new();
        let mut cur: Option<String> = None;
        for line in info.lines() {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim();
                let val = v.trim();
                if key == "processor" {
                    cur = Some(val.to_string());
                } else if key == "model name" {
                    if let Some(ref c) = cur {
                        let collapsed = val.split_whitespace().collect::<Vec<_>>().join(" ");
                        names.insert(c.clone(), collapsed);
                    }
                } else if key == "vendor_id" {
                    if let Some(ref c) = cur {
                        vendors.insert(c.clone(), val.to_string());
                    }
                }
            }
        }
        let default_name = names
            .values()
            .next()
            .cloned()
            .unwrap_or_else(|| "Processor".into());

        let indices: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.props.get("SUBSYSTEM").map(String::as_str) == Some("cpu")
                    && r.path
                        .strip_prefix("/devices/system/cpu/cpu")
                        .map(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                        .unwrap_or(false)
            })
            .map(|(i, _)| i)
            .collect();
        for idx in indices {
            let r = self.recs[idx].clone();
            let p = &r.path;
            if self.src.attr(p, "online").as_deref() == Some("0") {
                continue;
            }
            let n = p.strip_prefix("/devices/system/cpu/cpu").unwrap_or("0");
            let name = names.get(n).cloned().unwrap_or_else(|| default_name.clone());
            let mut d = Device::new(p.clone(), name.clone(), "processor");
            d.kind = "cpu".into();
            self.fill_common(&mut d, &r);
            let ven = vendors.get(n).cloned().unwrap_or_default();
            d.manufacturer = match ven.as_str() {
                "AuthenticAMD" => "Advanced Micro Devices".into(),
                "GenuineIntel" => "Intel".into(),
                _ => ven.clone(),
            };
            d.location = format!("Logical processor {n}");
            if !ven.is_empty() {
                let norm_name: String = name
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                    .collect();
                d.hwids = vec![format!("ACPI\\{ven}_-_{norm_name}")];
            }
            d.compatids = vec!["ACPI\\Processor".into()];
            d.set_extra("Logical processor", n);
            if let Some(core) = self.src.attr(p, "topology/core_id") {
                let pkg = self
                    .src
                    .attr(p, "topology/physical_package_id")
                    .unwrap_or_default();
                d.set_extra("Core / package", format!("core {core}, package {pkg}"));
            }
            if let Some(sd) = self.src.attr(p, "cpufreq/scaling_driver") {
                d.set_extra("Frequency driver", sd);
            }
            if let Some(mx) = self.src.attr(p, "cpufreq/cpuinfo_max_freq") {
                if let Ok(khz) = mx.parse::<i64>() {
                    d.set_extra("Maximum frequency", format!("{} MHz", format_num_i64(khz / 1000)));
                }
            }
            d.parent = None;
            self.add(d);
        }
    }

    fn build_monitors(&mut self) {
        let indices: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.props.get("SUBSYSTEM").map(String::as_str) == Some("drm")
                    && r.props.get("DEVTYPE").map(String::as_str) == Some("drm_connector")
            })
            .map(|(i, _)| i)
            .collect();
        for idx in indices {
            let r = self.recs[idx].clone();
            let p = &r.path;
            if self.src.attr(p, "status").as_deref() != Some("connected") {
                continue;
            }
            let edid_bytes = self.src.read_bytes(&format!("/sys{p}/edid"));
            let edid = edid_bytes
                .as_deref()
                .and_then(|b| parse_edid(b, &mut self.src));
            let base = basename(p);
            let conn = base.split_once('-').map(|(_, rest)| rest).unwrap_or(base);
            let name = match &edid {
                Some(e) if !e.name.is_empty() => {
                    let ms = short_vendor(&e.maker);
                    join_name(if ms.is_empty() { &e.code } else { &ms }, &e.name)
                }
                _ => "Generic PnP Monitor".into(),
            };
            let mut d = Device::new(p.clone(), name, "monitor");
            d.kind = "monitor".into();
            self.fill_common(&mut d, &r);
            let gpu = parent_dir(p)
                .and_then(|u| parent_dir(&u))
                .and_then(|u| parent_dir(&u))
                .unwrap_or_default();
            let gdrv = self
                .rec_by_path(&gpu)
                .and_then(|x| x.props.get("DRIVER").cloned())
                .unwrap_or_default();
            d.driver = gdrv.clone();
            d.module = self.module_of(&gpu, &gdrv);
            if gdrv == "nvidia" && self.src.exists("/sys/module/nvidia_drm") {
                d.module = Some("nvidia_drm".into());
            }
            d.manufacturer = edid
                .as_ref()
                .map(|e| e.maker.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "(Standard monitor types)".into());
            d.location = format!("{conn} connector");
            if let Some(e) = edid {
                d.hwids = vec![e.hwid];
                d.compatids = vec!["*PNP09FF".into()];
                d.set_extra("Monitor name (EDID)", e.name);
                d.set_extra("Manufacturer code", e.code);
                d.set_extra("Product code", e.product);
                d.set_extra("Serial number", e.serial);
                let manuf_dt = if e.week <= 53 {
                    format!("week {}, {}", e.week, e.year)
                } else {
                    e.year.to_string()
                };
                d.set_extra("Manufactured", manuf_dt);
                d.set_extra("EDID version", e.version);
                if e.width_cm > 0 {
                    let inch = ((e.width_cm as f64).hypot(e.height_cm as f64)) / 2.54;
                    d.set_extra(
                        "Screen size",
                        format!("{} x {} cm ({inch:.1}\")", e.width_cm, e.height_cm),
                    );
                }
            }
            d.set_extra("Connector", conn);
            if let Some(modes) = self.src.attr(p, "modes") {
                if let Some(first) = modes.lines().next() {
                    d.set_extra("Preferred mode", first.trim());
                }
            }
            self.add(d);
        }
    }

    fn build_sound(&mut self) {
        let indices: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.props.get("SUBSYSTEM").map(String::as_str) == Some("sound")
                    && basename(&r.path)
                        .strip_prefix("card")
                        .map(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                        .unwrap_or(false)
            })
            .map(|(i, _)| i)
            .collect();
        for idx in indices {
            let r = self.recs[idx].clone();
            let p = &r.path;
            let n = basename(p).strip_prefix("card").unwrap_or("0");
            let parent = parent_dir(p).and_then(|u| parent_dir(&u)).unwrap_or_default();
            let prec = self.rec_by_path(&parent).cloned();
            let vendor = r
                .props
                .get("ID_VENDOR_FROM_DATABASE")
                .cloned()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    prec.as_ref()
                        .and_then(|x| x.props.get("ID_VENDOR_FROM_DATABASE").cloned())
                })
                .unwrap_or_default();
            let mut codecs = Vec::new();
            // Fast path: cached kernel sysfs HDA codec attributes (0.5 ms vs 250 ms D3 wake-up!)
            for f in self.src.listdir(&format!("/sys/class/sound/card{n}")) {
                if f.starts_with(&format!("hwC{n}D")) {
                    let v = self
                        .src
                        .read(&format!("/sys/class/sound/card{n}/{f}/vendor_name"))
                        .unwrap_or_default();
                    let c = self
                        .src
                        .read(&format!("/sys/class/sound/card{n}/{f}/chip_name"))
                        .unwrap_or_default();
                    let full = format!("{v} {c}").trim().to_string();
                    if !full.is_empty() {
                        codecs.push(full);
                    }
                }
            }
            if codecs.is_empty() {
                for f in self.src.listdir(&format!("/proc/asound/card{n}")) {
                    if f.starts_with("codec#") {
                        if let Some(t) = self.src.read(&format!("/proc/asound/card{n}/{f}")) {
                            for line in t.lines() {
                                if let Some(rest) = line.strip_prefix("Codec:") {
                                    codecs.push(rest.trim().to_string());
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            let is_pci = prec
                .as_ref()
                .and_then(|x| x.props.get("SUBSYSTEM").map(String::as_str))
                == Some("pci");
            let (name, manuf) = if is_pci {
                let real: Vec<&String> = codecs
                    .iter()
                    .filter(|c| {
                        let low = c.to_ascii_lowercase();
                        !low.contains("hdmi") && !low.contains("nvidia") && !low.contains("ati r")
                    })
                    .collect();
                if let Some(first) = real.first() {
                    let m = first
                        .split_whitespace()
                        .next()
                        .unwrap_or("(Generic)")
                        .to_string();
                    (format!("{first} High Definition Audio"), m)
                } else {
                    let sv = short_vendor(&vendor);
                    (
                        format!(
                            "{} High Definition Audio",
                            if sv.is_empty() { "High Definition" } else { &sv }
                        ),
                        if vendor.is_empty() { "(Generic)".into() } else { vendor.clone() },
                    )
                }
            } else {
                let nm = {
                    let e = decode_enc(r.props.get("ID_MODEL_ENC").map(String::as_str).unwrap_or(""));
                    if !e.is_empty() {
                        e
                    } else {
                        self.src
                            .read(&format!("/proc/asound/card{n}/id"))
                            .unwrap_or_else(|| "Audio device".into())
                    }
                };
                let mf = {
                    let e = decode_enc(r.props.get("ID_VENDOR_ENC").map(String::as_str).unwrap_or(""));
                    if !e.is_empty() { e } else { vendor.clone() }
                };
                (nm, mf)
            };
            let mut d = Device::new(p.clone(), name, "media");
            d.kind = "sound".into();
            self.fill_common(&mut d, &r);
            if let Some(ref ctl) = prec {
                if let Some(cdrv) = ctl.props.get("DRIVER") {
                    if !cdrv.is_empty() {
                        d.driver = cdrv.clone();
                    }
                }
                d.module = self.module_of(&ctl.path, &d.driver);
                if let Some(cdev) = self.devices.get(&ctl.path) {
                    d.location = format!("on {}", cdev.name);
                } else {
                    d.location = format!("ALSA card {n}");
                }
            } else {
                d.location = format!("ALSA card {n}");
            }
            d.manufacturer = manuf;
            let cid = self
                .src
                .read(&format!("/proc/asound/card{n}/id"))
                .unwrap_or_default();
            d.set_extra("ALSA card", format!("{n} ({cid})"));
            if !codecs.is_empty() {
                d.set_extra("Codecs", codecs.join(", "));
            }
            let mut hwids = vec![format!("SOUND\\CARD{n}")];
            for c in &codecs {
                let norm: String = c
                    .chars()
                    .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
                    .collect();
                hwids.push(format!("HDAUDIO\\{norm}"));
            }
            d.hwids = hwids;
            let card_clone = d.clone();
            self.add(d);
            self.build_endpoints(n, &card_clone);
        }
    }

    fn build_endpoints(&mut self, n: &str, card: &Device) {
        let base = format!("/proc/asound/card{n}");
        let entries = self.src.listdir(&base);
        let mut hdmi_present: Vec<String> = Vec::new();
        for f in &entries {
            if f.starts_with("eld#") {
                if let Some(t) = self.src.read(&format!("{base}/{f}")) {
                    let mut present = false;
                    let mut mname = String::new();
                    for line in t.lines() {
                        if line.starts_with("monitor_present") && line.ends_with('1') {
                            present = true;
                        } else if let Some(rest) = line.strip_prefix("monitor_name") {
                            mname = rest.trim().to_string();
                        }
                    }
                    if present {
                        hdmi_present.push(mname);
                    }
                }
            }
        }
        let mut hdmi_index = 0usize;
        for f in &entries {
            let Some(rest) = f.strip_prefix("pcm") else {
                continue;
            };
            if rest.len() < 2 {
                continue;
            }
            let dir_ch = rest.as_bytes()[rest.len() - 1];
            if dir_ch != b'p' && dir_ch != b'c' {
                continue;
            }
            let pcm_num = &rest[..rest.len() - 1];
            if !pcm_num.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let info = self.src.read(&format!("{base}/{f}/info")).unwrap_or_default();
            let pname = info
                .lines()
                .find_map(|l| l.strip_prefix("name:").map(|s| s.trim().to_string()))
                .unwrap_or_else(|| f.clone());
            let low = pname.to_ascii_lowercase();
            let is_hdmi = low.contains("hdmi") || low.split_whitespace().any(|w| w == "dp");
            let playback = dir_ch == b'p';
            let card_dp = card.devpath.as_deref().unwrap_or("");
            let label = if is_hdmi {
                if hdmi_index >= hdmi_present.len() {
                    hdmi_index += 1;
                    continue;
                }
                let mn = if hdmi_present[hdmi_index].is_empty() {
                    "Digital Display"
                } else {
                    &hdmi_present[hdmi_index]
                };
                hdmi_index += 1;
                format!("{mn} ({})", card.name)
            } else if playback {
                let kind_lbl = if low.contains("analog") || card_dp.contains("usb") {
                    "Speakers"
                } else if low.contains("digital") {
                    "Digital Output"
                } else {
                    "Speakers"
                };
                format!("{kind_lbl} ({})", card.name)
            } else {
                let kind_lbl = if low.split_whitespace().any(|w| w == "alt") {
                    "Line In"
                } else {
                    "Microphone"
                };
                format!("{kind_lbl} ({})", card.name)
            };
            let dchar = dir_ch as char;
            let pid = format!("{card_dp}/pcmC{n}D{pcm_num}{dchar}");
            let mut d = Device::new(pid, label, "audioendpoint");
            d.kind = "endpoint".into();
            d.driver = card.driver.clone();
            d.module = card.module.clone();
            d.manufacturer = card.manufacturer.clone();
            d.location = format!(
                "PCM device {pcm_num} ({pname}), {}",
                if playback { "playback" } else { "capture" }
            );
            d.set_extra("ALSA device", format!("hw:{n},{pcm_num}"));
            d.set_extra("Stream", if playback { "playback" } else { "capture" });
            d.hwids = vec![format!("SWD\\MMDEVAPI\\hw:{n},{pcm_num}{dchar}")];
            d.conn_parent = Some(card.id.clone());
            d.parent = card.devpath.clone();
            self.add(d);
        }
    }

    fn build_net(&mut self) {
        let indices: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.props.get("SUBSYSTEM").map(String::as_str) == Some("net"))
            .map(|(i, _)| i)
            .collect();
        for idx in indices {
            let r = self.recs[idx].clone();
            let p = &r.path;
            let ifname = r
                .props
                .get("INTERFACE")
                .cloned()
                .unwrap_or_else(|| basename(p).to_string());
            let dev_key = parent_dir(p).and_then(|u| parent_dir(&u)).unwrap_or_default();
            if let Some(d) = self.devices.get_mut(&dev_key) {
                if matches!(d.category.as_str(), "system" | "usbdevice" | "other")
                    && !d.driver.is_empty()
                {
                    d.category = "net".into();
                }
                if d.get_extra("Network interface").is_none() {
                    d.set_extra("Network interface", ifname);
                }
                if let Some(mac) = self.src.attr(p, "address") {
                    d.set_extra("MAC address", mac);
                }
                if let Some(sp) = self.src.attr(p, "speed") {
                    if let Ok(n) = sp.parse::<i64>() {
                        if n > 0 {
                            d.set_extra("Link speed", format!("{} Mbit/s", format_num_i64(n)));
                        }
                    }
                }
                if let Some(st) = self.src.attr(p, "operstate") {
                    d.set_extra("Link state", st);
                }
                continue;
            }
            if p.starts_with("/devices/virtual/") {
                let name = if ifname == "lo" {
                    "Loopback adapter (lo)".into()
                } else {
                    let kind = r
                        .props
                        .get("ID_NET_DRIVER")
                        .or_else(|| r.props.get("DEVTYPE"))
                        .map(String::as_str)
                        .unwrap_or("virtual");
                    format!("{} virtual adapter ({ifname})", capitalize(kind))
                };
                let mut d = Device::new(p.clone(), name, "net");
                d.kind = "net".into();
                self.fill_common(&mut d, &r);
                d.manufacturer = "(Linux kernel)".into();
                d.hidden = true;
                d.set_extra("Network interface", ifname);
                self.add(d);
            }
        }
    }

    fn build_misc(&mut self) {
        // TTY ports
        let tty_idx: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.props.get("SUBSYSTEM").map(String::as_str) == Some("tty"))
            .map(|(i, _)| i)
            .collect();
        for idx in tty_idx {
            let r = self.recs[idx].clone();
            let p = &r.path;
            let n = basename(p);
            let name = if let Some(rest) = n.strip_prefix("ttyS") {
                if !rest.is_empty()
                    && rest.bytes().all(|b| b.is_ascii_digit())
                    && self.src.attr(p, "type").as_deref().unwrap_or("0") != "0"
                {
                    format!("Communications Port ({n})")
                } else {
                    continue;
                }
            } else if n
                .strip_prefix("ttyUSB")
                .or_else(|| n.strip_prefix("ttyACM"))
                .map(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
                .unwrap_or(false)
            {
                format!("USB Serial Device ({n})")
            } else {
                continue;
            };
            let drp = parent_dir(p).and_then(|u| parent_dir(&u)).unwrap_or_default();
            let mut d = Device::new(p.clone(), name, "ports");
            d.kind = "tty".into();
            self.fill_common(&mut d, &r);
            d.driver = self
                .rec_by_path(&drp)
                .and_then(|x| x.props.get("DRIVER").cloned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| self.src.link_name(&format!("/sys{drp}/driver")));
            d.module = self.module_of(&drp, &d.driver);
            d.manufacturer = "(Standard port types)".into();
            if let Some(dn) = r.props.get("DEVNAME") {
                d.set_extra("Device name", dn.clone());
            }
            self.add(d);
        }

        // Parallel ports
        let par_idx: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.props.get("SUBSYSTEM").map(String::as_str) == Some("parport")
                    && basename(&r.path)
                        .strip_prefix("parport")
                        .map(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                        .unwrap_or(false)
            })
            .map(|(i, _)| i)
            .collect();
        for idx in par_idx {
            let r = self.recs[idx].clone();
            let n = basename(&r.path);
            let mut d = Device::new(r.path.clone(), format!("Printer Port ({n})"), "ports");
            d.kind = "parport".into();
            self.fill_common(&mut d, &r);
            d.manufacturer = "(Standard port types)".into();
            self.add(d);
        }

        // TPM
        let tpm_idx: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.props.get("SUBSYSTEM").map(String::as_str) == Some("tpm")
                    && basename(&r.path)
                        .strip_prefix("tpm")
                        .map(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                        .unwrap_or(false)
            })
            .map(|(i, _)| i)
            .collect();
        for idx in tpm_idx {
            let r = self.recs[idx].clone();
            let p = &r.path;
            let major = self
                .src
                .attr(p, "tpm_version_major")
                .unwrap_or_else(|| "2".into());
            let mut d = Device::new(
                p.clone(),
                format!("Trusted Platform Module {major}.0"),
                "security",
            );
            d.kind = "tpm".into();
            self.fill_common(&mut d, &r);
            let parent = parent_dir(p).and_then(|u| parent_dir(&u)).unwrap_or_default();
            d.driver = self
                .rec_by_path(&parent)
                .and_then(|x| x.props.get("DRIVER").cloned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "tpm".into());
            d.module = self.module_of(&parent, &d.driver);
            d.manufacturer = "(Standard)".into();
            self.add(d);
        }

        // Batteries
        let ps_idx: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.props.get("SUBSYSTEM").map(String::as_str) == Some("power_supply"))
            .map(|(i, _)| i)
            .collect();
        let mut bats = Vec::new();
        for idx in ps_idx {
            let r = self.recs[idx].clone();
            let p = &r.path;
            let typ = r
                .props
                .get("POWER_SUPPLY_TYPE")
                .cloned()
                .or_else(|| self.src.attr(p, "type"))
                .unwrap_or_default();
            let scope = r
                .props
                .get("POWER_SUPPLY_SCOPE")
                .cloned()
                .or_else(|| self.src.attr(p, "scope"))
                .unwrap_or_default();
            if scope.eq_ignore_ascii_case("device") {
                continue;
            }
            if typ == "Battery" {
                let model = r
                    .props
                    .get("POWER_SUPPLY_MODEL_NAME")
                    .cloned()
                    .or_else(|| self.src.attr(p, "model_name"))
                    .unwrap_or_default();
                let name = if model.is_empty() {
                    "ACPI-Compliant Control Method Battery".into()
                } else {
                    format!("ACPI-Compliant Control Method Battery ({model})")
                };
                bats.push((r, name));
            } else if typ == "Mains" {
                bats.push((r, "AC Adapter".into()));
            }
        }
        if bats.iter().any(|(_, n)| n.contains("Battery")) {
            for (r, name) in bats {
                let p = &r.path;
                let mut d = Device::new(p.clone(), name, "battery");
                d.kind = "power".into();
                self.fill_common(&mut d, &r);
                let parent = parent_dir(p).and_then(|u| parent_dir(&u)).unwrap_or_default();
                d.driver = self
                    .rec_by_path(&parent)
                    .and_then(|x| x.props.get("DRIVER").cloned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "battery".into());
                d.module = self.module_of(&parent, &d.driver);
                d.manufacturer = r
                    .props
                    .get("POWER_SUPPLY_MANUFACTURER")
                    .cloned()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "(Standard system devices)".into());
                if let Some(cap) = r
                    .props
                    .get("POWER_SUPPLY_CAPACITY")
                    .cloned()
                    .or_else(|| self.src.attr(p, "capacity"))
                {
                    let cstr = if cap.bytes().all(|b| b.is_ascii_digit()) {
                        format!("{cap}%")
                    } else {
                        cap
                    };
                    d.set_extra("Charge", cstr);
                }
                self.add(d);
            }
        }

        // Bluetooth
        let bt_idx: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.props.get("SUBSYSTEM").map(String::as_str) == Some("bluetooth")
                    && basename(&r.path)
                        .strip_prefix("hci")
                        .map(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                        .unwrap_or(false)
            })
            .map(|(i, _)| i)
            .collect();
        for idx in bt_idx {
            let r = self.recs[idx].clone();
            let p = &r.path;
            let usbif = parent_dir(p).and_then(|u| parent_dir(&u)).unwrap_or_default();
            let usbdev = parent_dir(&usbif).unwrap_or_default();
            let urec = self.rec_by_path(&usbdev).cloned().unwrap_or(UdevRec {
                path: usbdev.clone(),
                props: HashMap::new(),
            });
            let (nm, vendor) = self.usb_name(&urec);
            let label = if nm.to_ascii_lowercase().contains("bluetooth") {
                nm
            } else {
                format!("{nm} Bluetooth Adapter")
            };
            let mut d = Device::new(p.clone(), label, "bluetooth");
            d.kind = "bt".into();
            self.fill_common(&mut d, &r);
            d.driver = self
                .rec_by_path(&usbif)
                .and_then(|x| x.props.get("DRIVER").cloned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "btusb".into());
            d.module = self.module_of(&usbif, &d.driver);
            d.manufacturer = vendor;
            if let Some(addr) = self.src.attr(p, "address") {
                d.set_extra("Bluetooth address", addr);
            }
            self.add(d);
        }

        // Cameras (video4linux)
        let v4l_idx: Vec<usize> = self
            .recs
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.props.get("SUBSYSTEM").map(String::as_str) == Some("video4linux")
                    && basename(&r.path)
                        .strip_prefix("video")
                        .map(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                        .unwrap_or(false)
            })
            .map(|(i, _)| i)
            .collect();
        for idx in v4l_idx {
            let r = self.recs[idx].clone();
            if !r
                .props
                .get("ID_V4L_CAPABILITIES")
                .map(|s| s.contains("capture"))
                .unwrap_or(false)
            {
                continue;
            }
            let p = &r.path;
            let idx_attr = self.src.attr(p, "index");
            if !matches!(idx_attr.as_deref(), None | Some("0")) {
                continue;
            }
            let name = self
                .src
                .attr(p, "name")
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let e = decode_enc(r.props.get("ID_MODEL_ENC").map(String::as_str).unwrap_or(""));
                    if e.is_empty() { None } else { Some(e) }
                })
                .unwrap_or_else(|| "Camera".into());
            let mut d = Device::new(p.clone(), name, "camera");
            d.kind = "v4l".into();
            self.fill_common(&mut d, &r);
            let usbif = parent_dir(p).and_then(|u| parent_dir(&u)).unwrap_or_default();
            d.driver = self
                .rec_by_path(&usbif)
                .and_then(|x| x.props.get("DRIVER").cloned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "uvcvideo".into());
            d.module = self.module_of(&usbif, &d.driver);
            let mut m = decode_enc(r.props.get("ID_VENDOR_ENC").map(String::as_str).unwrap_or(""));
            if m.is_empty() {
                m = r
                    .props
                    .get("ID_VENDOR_FROM_DATABASE")
                    .cloned()
                    .unwrap_or_default();
            }
            d.manufacturer = m;
            if let Some(dn) = r.props.get("DEVNAME") {
                d.set_extra("Device name", dn.clone());
            }
            self.add(d);
        }

        // Print queues
        for q in self.src.printers() {
            let mut d = Device::new(format!("printqueue:{q}"), q.clone(), "printqueue");
            d.kind = "printqueue".into();
            d.manufacturer = "CUPS".into();
            d.location = "Print queue".into();
            d.driver = "cups".into();
            d.conn_parent = Some("computer".into());
            d.hwids = vec![format!("PRINTENUM\\{q}")];
            self.add(d);
        }
    }

    fn build_connections(&mut self) {
        let keys: Vec<String> = self.devices.keys().cloned().collect();
        let existing: HashSet<String> = keys.iter().cloned().collect();
        for id in keys {
            if id == "computer" {
                continue;
            }
            let (already, start_p) = {
                let d = &self.devices[&id];
                let sp = d
                    .parent
                    .clone()
                    .or_else(|| d.devpath.as_deref().and_then(parent_dir));
                (d.conn_parent.is_some(), sp)
            };
            if already {
                continue;
            }
            let mut cur = start_p;
            let mut found = None;
            while let Some(p) = cur {
                if p == "/" || p == "/devices" || p.is_empty() {
                    break;
                }
                if let Some(alias) = self.aliases.get(&p) {
                    if alias != &id {
                        found = Some(alias.clone());
                        break;
                    }
                }
                if existing.contains(&p) && p != id {
                    found = Some(p);
                    break;
                }
                cur = parent_dir(&p);
            }
            if let Some(d) = self.devices.get_mut(&id) {
                d.conn_parent = Some(found.unwrap_or_else(|| "computer".into()));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Queries
    // -----------------------------------------------------------------------

    pub fn visible(&self, show_hidden: bool) -> Vec<&Device> {
        self.devices
            .values()
            .filter(|d| show_hidden || !d.hidden)
            .collect()
    }

    pub fn categories(&self, show_hidden: bool) -> Vec<(String, Vec<&Device>)> {
        let mut by_cat: HashMap<String, Vec<&Device>> = HashMap::new();
        for d in self.visible(show_hidden) {
            by_cat.entry(d.category.clone()).or_default().push(d);
        }
        for list in by_cat.values_mut() {
            list.sort_by(|a, b| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
                    .then_with(|| a.id.cmp(&b.id))
            });
        }
        let mut cats: Vec<(String, Vec<&Device>)> = by_cat.into_iter().collect();
        cats.sort_by(|a, b| {
            category_name(&a.0)
                .to_ascii_lowercase()
                .cmp(&category_name(&b.0).to_ascii_lowercase())
        });
        cats
    }

    pub fn counts(&self, show_hidden: bool) -> (usize, usize, usize, BTreeMap<String, usize>) {
        let cats = self.categories(show_hidden);
        let mut total = 0usize;
        let mut by_cat = BTreeMap::new();
        for (k, v) in &cats {
            total += v.len();
            by_cat.insert(category_name(k).to_string(), v.len());
        }
        let problems = self
            .visible(show_hidden)
            .iter()
            .filter(|d| d.problem.is_some())
            .count();
        (total, cats.len(), problems, by_cat)
    }

    pub fn shown_parent(&self, d: &Device, show_hidden: bool) -> Option<String> {
        if d.id == "computer" {
            return None;
        }
        let mut cur = d.conn_parent.as_deref().and_then(|id| self.devices.get(id));
        let mut steps = 0;
        while let Some(p) = cur {
            if !p.hidden || show_hidden || p.id == "computer" || steps >= 64 {
                return Some(p.id.clone());
            }
            cur = p.conn_parent.as_deref().and_then(|id| self.devices.get(id));
            steps += 1;
        }
        Some("computer".into())
    }

    pub fn children(&self, dev_id: &str, show_hidden: bool) -> Vec<&Device> {
        let mut out: Vec<&Device> = self
            .visible(show_hidden)
            .into_iter()
            .filter(|d| {
                d.id != dev_id
                    && d.id != "computer"
                    && self.shown_parent(d, show_hidden).as_deref() == Some(dev_id)
            })
            .collect();
        out.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    pub fn resources_by_type(&self, show_hidden: bool) -> Vec<(String, Vec<(String, &Device)>)> {
        let mut map: HashMap<String, Vec<(String, &Device)>> = HashMap::new();
        for d in self.visible(show_hidden) {
            for (kind, txt) in &d.resources {
                map.entry(kind.clone()).or_default().push((txt.clone(), d));
            }
        }
        for v in map.values_mut() {
            v.sort_by(|a, b| {
                range_sort_key(&a.0)
                    .cmp(&range_sort_key(&b.0))
                    .then_with(|| a.1.name.cmp(&b.1.name))
            });
        }
        let mut out: Vec<(String, Vec<(String, &Device)>)> = map.into_iter().collect();
        out.sort_by(|a, b| resource_group_name(&a.0).cmp(resource_group_name(&b.0)));
        out
    }

    pub fn find(&self, query: &str) -> Option<&Device> {
        let t = query.trim();
        if t.is_empty() {
            return None;
        }
        let p = t.strip_prefix("/sys").unwrap_or(t);
        if let Some(d) = self.devices.get(p) {
            return Some(d);
        }
        let low = t.to_ascii_lowercase();
        let mut all: Vec<&Device> = self.devices.values().collect();
        all.sort_by(|a, b| a.hidden.cmp(&b.hidden).then_with(|| a.name.cmp(&b.name)));
        if let Some(d) = all.iter().find(|d| d.name.to_ascii_lowercase() == low) {
            return Some(d);
        }
        all.into_iter()
            .find(|d| d.name.to_ascii_lowercase().contains(&low))
    }

    pub fn snapshot(&self) -> Vec<(String, String, String, Option<u32>, bool)> {
        let mut v: Vec<_> = self
            .devices
            .values()
            .map(|d| {
                (
                    d.id.clone(),
                    d.name.clone(),
                    d.category.clone(),
                    d.problem.as_ref().map(|(c, _)| *c),
                    d.hidden,
                )
            })
            .collect();
        v.sort();
        v
    }
}

// ---------------------------------------------------------------------------
// Lazy Details, Driver Info, Events
// ---------------------------------------------------------------------------

pub fn driver_info(scan: &Scan, dev: &Device) -> DriverInfo {
    let mut out = DriverInfo {
        name: dev.driver.clone(),
        module: dev.module.clone().unwrap_or_default(),
        provider: String::new(),
        date: String::new(),
        version: String::new(),
        signer: String::new(),
        files: Vec::new(),
        description: String::new(),
        license: String::new(),
        builtin: false,
        none: false,
    };
    if dev.driver.is_empty() && dev.module.is_none() {
        out.none = true;
        return out;
    }
    let rel = scan.src.kernel_release();
    let Some(ref module) = dev.module else {
        out.builtin = true;
        out.provider = "The Linux kernel".into();
        out.version = rel.clone();
        let vml = format!("/boot/vmlinuz-{rel}");
        out.date = file_mtime_date(&scan.src.path(&vml));
        out.files.push((
            vml,
            format!("kernel image (driver {} is built in)", dev.driver),
        ));
        return out;
    };
    let info = scan.src.modinfo(module);
    let mut fn_path = info
        .get("filename")
        .and_then(|v| v.first())
        .cloned()
        .unwrap_or_default();
    if fn_path == "(builtin)" || fn_path.is_empty() {
        out.builtin = true;
        fn_path = format!("/boot/vmlinuz-{rel}");
    }
    let ver = info
        .get("version")
        .and_then(|v| v.first())
        .cloned()
        .filter(|s| !s.is_empty())
        .or_else(|| scan.src.read(&format!("/sys/module/{module}/version")))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| rel.clone());
    out.version = ver;
    out.description = info
        .get("description")
        .and_then(|v| v.first())
        .cloned()
        .unwrap_or_default();
    out.license = info
        .get("license")
        .and_then(|v| v.first())
        .cloned()
        .unwrap_or_default();
    let intree = info
        .get("intree")
        .and_then(|v| v.first())
        .map(String::as_str)
        == Some("Y");
    if intree {
        out.provider = "The Linux kernel".into();
    } else {
        let authors = info.get("author").cloned().unwrap_or_default();
        let joined = format!("{} {fn_path}", authors.join(" ")).to_ascii_lowercase();
        if joined.contains("nvidia") {
            out.provider = "NVIDIA Corporation".into();
        } else if let Some(first) = authors.first().filter(|s| !s.is_empty()) {
            let cleaned = strip_angle_email(first);
            out.provider = if cleaned.is_empty() {
                "Out-of-tree module".into()
            } else {
                cleaned
            };
        } else {
            out.provider = "Out-of-tree module".into();
        }
    }
    out.signer = info
        .get("signer")
        .and_then(|v| v.first())
        .cloned()
        .unwrap_or_default();
    out.date = file_mtime_date(&scan.src.path(&fn_path));
    out.files.push((
        fn_path,
        if out.description.is_empty() {
            module.clone()
        } else {
            out.description.clone()
        },
    ));
    if let Some(deps) = info.get("depends").and_then(|v| v.first()) {
        for dep in deps.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let di = scan.src.modinfo(dep);
            if let Some(dfn) = di.get("filename").and_then(|v| v.first()).filter(|s| !s.is_empty()) {
                let ddesc = di
                    .get("description")
                    .and_then(|v| v.first())
                    .cloned()
                    .unwrap_or_else(|| dep.to_string());
                out.files.push((dfn.clone(), ddesc));
            }
        }
    }
    out
}

pub fn details(scan: &Scan, dev: &Device) -> Vec<(String, Vec<String>)> {
    let mut rows: Vec<(String, Vec<String>)> = Vec::new();
    rows.push(("Device description".into(), vec![dev.name.clone()]));
    if !dev.hwids.is_empty() {
        rows.push(("Hardware Ids".into(), dev.hwids.clone()));
    }
    if !dev.compatids.is_empty() {
        rows.push(("Compatible Ids".into(), dev.compatids.clone()));
    }
    rows.push(("Class".into(), vec![dev.category_name().to_string()]));
    rows.push(("Manufacturer".into(), vec![dev.manufacturer.clone()]));
    if let Some(ref dp) = dev.devpath {
        rows.push(("Device instance path".into(), vec![dp.clone()]));
        rows.push(("Sysfs path".into(), vec![format!("/sys{dp}")]));
    }
    if let Some(dn) = dev.props.get("DEVNAME").filter(|s| !s.is_empty()) {
        rows.push(("Physical device object name".into(), vec![dn.clone()]));
    }
    if !dev.location.is_empty() {
        rows.push(("Location information".into(), vec![dev.location.clone()]));
    }
    if let Some(lp) = dev.props.get("ID_PATH").filter(|s| !s.is_empty()) {
        rows.push(("Location paths".into(), vec![lp.clone()]));
    }
    rows.push((
        "Driver".into(),
        vec![if dev.driver.is_empty() {
            "(none)".into()
        } else {
            dev.driver.clone()
        }],
    ));
    if let Some(ref m) = dev.module {
        rows.push(("Kernel module".into(), vec![m.clone()]));
    }
    if !dev.subsystem.is_empty() {
        rows.push(("Bus / subsystem".into(), vec![dev.subsystem.clone()]));
    }
    if let Some(ma) = dev.props.get("MODALIAS").filter(|s| !s.is_empty()) {
        rows.push(("Modalias".into(), vec![ma.clone()]));
    }
    if let Some(ref dp) = dev.devpath {
        let mut pvals = Vec::new();
        if let Some(ps) = scan.src.attr(dp, "power_state").filter(|s| !s.is_empty()) {
            pvals.push(format!("Current power state: {ps}"));
        }
        if let Some(rt) = scan
            .src
            .attr(dp, "power/runtime_status")
            .filter(|s| !s.is_empty())
        {
            pvals.push(format!("Runtime status: {rt}"));
        }
        if let Some(ctl) = scan
            .src
            .attr(dp, "power/control")
            .filter(|s| !s.is_empty())
        {
            pvals.push(format!("Power control: {ctl}"));
        }
        if !pvals.is_empty() {
            rows.push(("Power data".into(), pvals));
        }
    }
    rows.push(("Status".into(), vec![dev.status_text().to_string()]));
    if let Some((code, _)) = dev.problem {
        rows.push(("Problem code".into(), vec![code.to_string()]));
    }
    if let Some(parent) = dev
        .conn_parent
        .as_deref()
        .and_then(|pid| scan.devices.get(pid))
    {
        rows.push((
            "Parent".into(),
            vec![format!(
                "{}  ({})",
                parent.name,
                parent.devpath.as_deref().unwrap_or(&parent.id)
            )],
        ));
    }
    let kids = scan.children(&dev.id, true);
    if !kids.is_empty() {
        rows.push((
            "Children".into(),
            kids.iter()
                .map(|k| format!("{}  ({})", k.name, k.devpath.as_deref().unwrap_or(&k.id)))
                .collect(),
        ));
    }
    if let Some(parent) = dev
        .conn_parent
        .as_deref()
        .and_then(|pid| scan.devices.get(pid))
    {
        let sibs: Vec<String> = scan
            .children(&parent.id, true)
            .into_iter()
            .filter(|s| s.id != dev.id)
            .map(|s| format!("{}  ({})", s.name, s.devpath.as_deref().unwrap_or(&s.id)))
            .collect();
        if !sibs.is_empty() {
            rows.push(("Siblings".into(), sibs));
        }
    }
    for (k, v) in &dev.extra {
        if !v.is_empty() {
            rows.push((k.clone(), vec![v.clone()]));
        }
    }
    if !dev.props.is_empty() {
        let mut pairs: Vec<String> = dev
            .props
            .iter()
            .filter(|(k, _)| !k.starts_with('_'))
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        pairs.sort();
        rows.push(("All udev properties".into(), pairs));
    }
    rows
}

/// Strip control characters and cap length for `journalctl -g` search patterns.
pub fn sanitize_kernel_log_pattern(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(256)
        .collect()
}

/// Escape an untrusted device string as a literal PCRE2 pattern for `journalctl -g`
/// so malicious USB/BT HID descriptors cannot inject regex backtracking (ReDoS).
pub fn escape_pcre2_literal(raw: &str) -> String {
    let clean = sanitize_kernel_log_pattern(raw);
    if clean.is_empty() {
        return String::new();
    }
    let inner = clean.replace("\\E", "\\E\\\\E\\Q");
    format!("\\Q{inner}\\E")
}

pub fn events_for_device(scan: &Scan, dev: &Device) -> Vec<(String, String)> {
    let dp = dev.devpath.as_deref().unwrap_or("");
    let b = basename(dp);
    let pat = match dev.kind.as_str() {
        "pci" | "hid" if !b.is_empty() => b.to_string(),
        "usb" | "usbif" if !b.is_empty() => {
            let port = b.split(':').next().unwrap_or(b);
            format!("usb {port}:")
        }
        "block" if !b.is_empty() => b.to_string(),
        "input" => match dev.get_extra("Input device name") {
            Some(n) if !n.is_empty() => format!("input: {n}"),
            _ => return Vec::new(),
        },
        "net" => dev
            .get_extra("Network interface")
            .unwrap_or(b)
            .to_string(),
        _ => return Vec::new(),
    };
    if pat.is_empty() {
        return Vec::new();
    }
    scan.src.kernel_log(&pat, 150)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub fn read_disabled_paths(src: &Source) -> HashSet<String> {
    let mut out = HashSet::new();
    let p = src.path("/var/lib/nfua-devmgr/disabled.json");
    if let Ok(txt) = fs::read_to_string(p) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
            if let Some(obj) = v.get("disabled").and_then(|d| d.as_object()) {
                for k in obj.keys() {
                    out.insert(k.clone());
                }
            }
        }
    }
    out
}

fn parent_dir(p: &str) -> Option<String> {
    let trimmed = p.trim_end_matches('/');
    let idx = trimmed.rfind('/')?;
    if idx == 0 {
        Some("/".into())
    } else {
        Some(trimmed[..idx].to_string())
    }
}

fn basename(p: &str) -> &str {
    p.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

/// Last `n` characters of `s` (char-safe: a non-ASCII uevent value never panics).
pub(crate) fn suffix_n(s: &str, n: usize) -> &str {
    let count = s.chars().count();
    if count > n {
        let start = s.char_indices().nth(count - n).map_or(0, |(i, _)| i);
        &s[start..]
    } else {
        s
    }
}

fn is_input_node(p: &str) -> bool {
    let b = basename(p);
    b.strip_prefix("input")
        .map(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
        .unwrap_or(false)
}

fn parse_pci_location(slot: &str) -> String {
    let parts: Vec<&str> = slot.split(':').collect();
    if parts.len() == 3 {
        if let (Ok(bus), Some((dev_s, fn_s))) = (u32::from_str_radix(parts[1], 16), parts[2].split_once('.')) {
            if let (Ok(dev_no), Ok(fn_no)) = (u32::from_str_radix(dev_s, 16), u32::from_str_radix(fn_s, 16)) {
                return format!("PCI bus {bus}, device {dev_no}, function {fn_no}");
            }
        }
    }
    slot.to_string()
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        None => String::new(),
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
    }
}

fn range_sort_key(text: &str) -> u64 {
    if let (Some(a), Some(b)) = (text.find('('), text.find(')')) {
        if b > a + 1 {
            if let Ok(n) = text[a + 1..b].parse::<u64>() {
                return n;
            }
        }
    }
    if let Some(first) = text.split_whitespace().next() {
        if let Ok(n) = u64::from_str_radix(first.trim_start_matches("0x"), 16) {
            return n;
        }
    }
    0
}

fn strip_angle_email(s: &str) -> String {
    let mut out = String::new();
    let mut in_angle = false;
    for ch in s.chars() {
        if ch == '<' {
            in_angle = true;
        } else if ch == '>' {
            in_angle = false;
        } else if !in_angle {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

fn file_mtime_date(path: &Path) -> String {
    let Ok(meta) = fs::metadata(path) else {
        return String::new();
    };
    let Ok(mt) = meta.modified() else {
        return String::new();
    };
    let Ok(dur) = mt.duration_since(std::time::UNIX_EPOCH) else {
        return String::new();
    };
    let secs = dur.as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        if libc::localtime_r(&secs, &mut tm).is_null() {
            return String::new();
        }
    }
    format!("{:02}/{:02}/{:04}", tm.tm_mon + 1, tm.tm_mday, tm.tm_year + 1900)
}

#[cfg(test)]
mod pcre2_tests {
    use super::*;

    #[test]
    fn escape_pcre2_literal_blocks_redos_and_breakout() {
        assert_eq!(escape_pcre2_literal(""), "");
        assert_eq!(escape_pcre2_literal("\n\r\t\x00"), "");
        assert_eq!(
            escape_pcre2_literal("input: (a+)+$"),
            "\\Qinput: (a+)+$\\E"
        );
        assert_eq!(
            escape_pcre2_literal("foo\\E(a+)+\\Qbar\nbaz"),
            "\\Qfoo\\E\\\\E\\Q(a+)+\\Qbarbaz\\E"
        );
        let long = "x".repeat(400);
        assert_eq!(sanitize_kernel_log_pattern(&long).len(), 256);
    }
}
