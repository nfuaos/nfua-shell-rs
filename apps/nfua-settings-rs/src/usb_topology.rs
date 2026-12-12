//! **Devices > USB**: read-only USB ports & controller cleanliness poller.
//!
//! Everything here is read without root from `/sys/bus/usb/devices`, `/sys/bus/pci/devices`,
//! `/proc/interrupts`, `/proc/irq/<n>/{effective_,smp_}affinity_list` and `/dev/hidraw*`
//! (`NFUA_SETTINGS_ROOT` prefixes every path so tests run against a fake tree).
//!
//! * [`scan`] builds one [`UsbBus`] per root hub (`usb1`, `usb2`, ...) with its PCI host
//!   controller, the controller's placement ([`ControllerClass`]: CPU-Direct, Chipset or a
//!   discrete PCIe xHCI), its IRQ + CPU affinity and every device hanging off it.
//! * Each device gets a class label, its port path / hub depth, bus speed, the fastest HID
//!   interrupt-IN `bInterval` turned into a polling rate ([`poll_hz`]), autosuspend state and
//!   raw HID (`/dev/hidraw*`) access.
//! * [`grade_bus`] gives every bus a 0-100 cleanliness score and a [`Verdict`]; [`best_move_tip`]
//!   suggests a cleaner controller for a gaming mouse / receiver sitting on a busy one.
//!
//! The second half of the file draws the page in the Settings window (Dark & Light, 100-200 %).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use nfua_common_rs::shm_surface::ShmSurface;
use nfua_common_rs::text::{FontRole, TextEngine};
use nfua_common_rs::theme;

use crate::assets::fill_round_rect;
use crate::mouseprops::mouse_esports::{self, HidrawAccess};
use crate::render::{blend_rgb, draw_styled_btn, draw_styled_card, sc, wrap_lines, AdvTheme, HitRect, RenderView};

/// Hit id of the `[ Refresh Ports ]` button (runs on release, see `lib.rs`).
pub const REFRESH_HIT: &str = "live:usb_refresh";

/// PCI vendor ids of the two x86 CPU / chipset platform makers. Any other vendor on a USB host
/// controller means a discrete (add-in or board-mounted) PCIe controller.
const PLATFORM_VENDORS: [u16; 2] = [0x1022, 0x8086];

// ---------------------------------------------------------------------------
// Pure helpers: speeds, polling math, class labels
// ---------------------------------------------------------------------------

/// `speed` sysfs value (Mbit/s) as a short label: `1.5 Mbps`, `480 Mbps`, `10 Gbps`.
pub fn speed_label(mbps: f64) -> String {
    if mbps <= 0.0 {
        "Unknown speed".into()
    } else if mbps >= 1000.0 {
        let g = mbps / 1000.0;
        if (g - g.round()).abs() < 0.05 {
            format!("{} Gbps", g.round() as u64)
        } else {
            format!("{g:.1} Gbps")
        }
    } else if (mbps - mbps.round()).abs() < 0.05 {
        format!("{} Mbps", mbps.round() as u64)
    } else {
        format!("{mbps:.1} Mbps")
    }
}

pub use nfua_common_rs::input_timing::{parse_b_interval, poll_hz};

/// `8000 Hz`, `1000 Hz`, `500 Hz`.
pub fn hz_label(hz: u32) -> String {
    format!("{hz} Hz")
}

/// What a device is, from its device class and interface classes / protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevClass {
    HidMouse,
    HidKeyboard,
    Hid,
    Audio,
    Video,
    Storage,
    Hub,
    Bluetooth,
    Network,
    Printer,
    Billboard,
    Vendor,
    Other,
}

impl DevClass {
    pub fn label(self) -> &'static str {
        match self {
            DevClass::HidMouse => "HID Mouse/Dongle",
            DevClass::HidKeyboard => "HID Keyboard",
            DevClass::Hid => "HID",
            DevClass::Audio => "USB Audio",
            DevClass::Video => "Webcam/Video",
            DevClass::Storage => "Storage",
            DevClass::Hub => "Hub",
            DevClass::Bluetooth => "Bluetooth",
            DevClass::Network => "Network/Serial",
            DevClass::Printer => "Printer",
            DevClass::Billboard => "Billboard",
            DevClass::Vendor => "Vendor-specific",
            DevClass::Other => "Other",
        }
    }

    /// Heavy isochronous / bulk traffic (or a hub) that competes with a mouse for the controller.
    pub fn contends(self) -> bool {
        matches!(self, DevClass::Audio | DevClass::Video | DevClass::Storage | DevClass::Hub)
    }

    pub fn is_hid(self) -> bool {
        matches!(self, DevClass::HidMouse | DevClass::HidKeyboard | DevClass::Hid)
    }
}

/// One USB interface as seen in sysfs: class, sub-class, protocol (two hex digits each) and
/// whether it exposes a REL_X/REL_Y pointer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IfaceInfo {
    pub class: String,
    pub subclass: String,
    pub protocol: String,
    pub pointer: bool,
}

/// Classify a device. Priority: hub > audio > video > storage > Bluetooth > mouse > keyboard > HID.
pub fn classify_device(dev_class: &str, ifaces: &[IfaceInfo]) -> DevClass {
    let has = |c: &str| dev_class == c || ifaces.iter().any(|i| i.class == c);
    if has("09") {
        return DevClass::Hub;
    }
    if ifaces.iter().any(|i| i.class == "01") {
        return DevClass::Audio;
    }
    if has("0e") {
        return DevClass::Video;
    }
    if has("08") {
        return DevClass::Storage;
    }
    if dev_class == "e0" || ifaces.iter().any(|i| i.class == "e0" && i.subclass == "01" && i.protocol == "01") {
        return DevClass::Bluetooth;
    }
    let hid: Vec<&IfaceInfo> = ifaces.iter().filter(|i| i.class == "03").collect();
    if hid.iter().any(|i| i.protocol == "02" || i.pointer) {
        return DevClass::HidMouse;
    }
    if hid.iter().any(|i| i.protocol == "01") {
        return DevClass::HidKeyboard;
    }
    if !hid.is_empty() {
        return DevClass::Hid;
    }
    if has("02") || has("0a") || has("e0") {
        return DevClass::Network;
    }
    if has("07") {
        return DevClass::Printer;
    }
    if has("11") {
        return DevClass::Billboard;
    }
    if has("ff") {
        return DevClass::Vendor;
    }
    DevClass::Other
}

/// Port path of a device directory (`1-5.1` → bus 1, ports `[5, 1]`). `None` for interfaces
/// (`1-5:1.0`) and root hubs (`usb1`).
pub fn parse_port_path(name: &str) -> Option<(u32, Vec<u32>)> {
    if name.contains(':') {
        return None;
    }
    let (bus, ports) = name.split_once('-')?;
    let bus = bus.parse().ok()?;
    let ports: Option<Vec<u32>> = ports.split('.').map(|p| p.parse().ok()).collect();
    let ports = ports?;
    (!ports.is_empty()).then_some((bus, ports))
}

// ---------------------------------------------------------------------------
// Pure helpers: PCI placement
// ---------------------------------------------------------------------------

/// Where a USB host controller sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerClass {
    /// On a CPU root port / inside the CPU's own I/O die: shortest path to the cores.
    CpuDirect,
    /// Inside the chipset (behind the CPU-chipset link).
    Chipset,
    /// A discrete PCIe USB controller (add-in card or extra chip on the board).
    PcieXhci,
    /// Not a PCI device (SoC / platform controller or a virtual one).
    Integrated,
}

impl ControllerClass {
    pub fn label(self) -> &'static str {
        match self {
            ControllerClass::CpuDirect => "CPU-Direct",
            ControllerClass::Chipset => "Chipset",
            ControllerClass::PcieXhci => "PCIe xHCI",
            ControllerClass::Integrated => "Integrated",
        }
    }
}

/// Is this a PCI address (`0000:2d:00.3`)?
pub fn is_bdf(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 12
        && b[4] == b':'
        && b[7] == b':'
        && b[10] == b'.'
        && s.chars().enumerate().all(|(i, c)| matches!(i, 4 | 7 | 10) || c.is_ascii_hexdigit())
}

/// PCI addresses on a canonical sysfs device path, root first
/// (`/sys/devices/pci0000:00/0000:00:08.1/0000:2d:00.3/usb3` → `[00:08.1, 2d:00.3]`).
pub fn pci_chain(path: &str) -> Vec<String> {
    path.split('/').filter(|s| is_bdf(s)).map(str::to_string).collect()
}

/// Facts the placement heuristic looks at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PciTopo {
    /// PCI addresses from the root complex down to the controller (controller included).
    pub hops: usize,
    pub vendor: u16,
    /// Device (slot) and function number of the controller.
    pub slot: u8,
    pub function: u8,
    /// 24-bit class codes of the other functions on the controller's bus.
    pub sibling_classes: Vec<u32>,
}

/// Slot of the CPU-integrated USB4 / Type-C subsystem on the root bus of recent mobile and
/// desktop platforms; every other root-bus USB controller there belongs to the chipset.
const ROOT_BUS_CPU_SLOT: u8 = 0x0d;

/// CPU-Direct vs Chipset vs discrete PCIe, from the PCI tree alone.
///
/// * A vendor other than the platform makers → [`ControllerClass::PcieXhci`].
/// * On the root bus itself (1 hop): the chipset-integrated controller, except the CPU's own
///   USB4 / Type-C slot.
/// * Three or more hops: behind a PCIe switch → chipset.
/// * Two hops (on a root port): siblings tell them apart. A bridge or SATA/storage function next
///   to it means the chipset's I/O hub; instrumentation, crypto or audio functions next to it mean
///   the CPU's I/O die. With no siblings it sits right on a CPU root port.
pub fn classify_controller(t: &PciTopo) -> ControllerClass {
    if t.hops == 0 {
        return ControllerClass::Integrated;
    }
    if !PLATFORM_VENDORS.contains(&t.vendor) {
        return ControllerClass::PcieXhci;
    }
    if t.hops == 1 {
        return if t.slot == ROOT_BUS_CPU_SLOT { ControllerClass::CpuDirect } else { ControllerClass::Chipset };
    }
    if t.hops >= 3 {
        return ControllerClass::Chipset;
    }
    let base = |c: u32| c >> 16;
    let sub = |c: u32| c >> 8;
    let chipset_hint = t.sibling_classes.iter().any(|&c| sub(c) == 0x0604 || base(c) == 0x01);
    if chipset_hint {
        return ControllerClass::Chipset;
    }
    ControllerClass::CpuDirect
}

/// Host controller interface from the PCI class code.
pub fn hc_kind(class: u32) -> &'static str {
    match class {
        0x0c0300 => "UHCI",
        0x0c0310 => "OHCI",
        0x0c0320 => "EHCI",
        0x0c0330 => "xHCI",
        0x0c0340 => "USB4",
        _ => "USB",
    }
}

// ---------------------------------------------------------------------------
// Pure helpers: IRQs
// ---------------------------------------------------------------------------

/// One `/proc/interrupts` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrqLine {
    pub irq: u32,
    pub total: u64,
    pub desc: String,
}

/// Parse the numbered lines of `/proc/interrupts` (per-CPU counts summed).
pub fn parse_interrupts(text: &str) -> Vec<IrqLine> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((head, rest)) = line.trim_start().split_once(':') else {
            continue;
        };
        let Ok(irq) = head.trim().parse::<u32>() else {
            continue;
        };
        let mut total = 0u64;
        let mut toks = rest.split_whitespace().peekable();
        while let Some(n) = toks.peek().and_then(|t| t.parse::<u64>().ok()) {
            total += n;
            toks.next();
        }
        let desc = toks.collect::<Vec<_>>().join(" ");
        out.push(IrqLine { irq, total, desc });
    }
    out
}

fn is_hcd_desc(desc: &str) -> bool {
    let d = desc.to_ascii_lowercase();
    d.contains("hcd") || d.contains("xhci") || d.contains("ehci") || d.contains("ohci") || d.contains("uhci")
}

/// The controller's busiest interrupt: first among its MSI vectors / legacy IRQ (`candidates`),
/// then any host-controller line naming its PCI address (`0000:02:00.0` or `02:00.0`).
pub fn pick_irq(lines: &[IrqLine], candidates: &[u32], bdf: &str) -> Option<(u32, u64)> {
    let short = bdf.get(5..).unwrap_or(bdf);
    let by_vector: Vec<&IrqLine> = lines.iter().filter(|l| candidates.contains(&l.irq) && is_hcd_desc(&l.desc)).collect();
    let pool: Vec<&IrqLine> = if by_vector.is_empty() {
        lines
            .iter()
            .filter(|l| is_hcd_desc(&l.desc) && !bdf.is_empty() && l.desc.split(|c: char| c.is_whitespace() || c == '-').any(|t| t == bdf || t == short || t.ends_with(&format!(":{bdf}"))))
            .collect()
    } else {
        by_vector
    };
    pool.iter().max_by(|a, b| a.total.cmp(&b.total).then(b.irq.cmp(&a.irq))).map(|l| (l.irq, l.total))
}

/// `CPU 11`, `CPUs 0-15`, `CPUs 2,5`.
pub fn cpu_label(list: &str) -> String {
    let t = list.trim();
    if t.is_empty() {
        "CPU ?".into()
    } else if t.chars().all(|c| c.is_ascii_digit()) {
        format!("CPU {t}")
    } else {
        format!("CPUs {t}")
    }
}

// ---------------------------------------------------------------------------
// Scan model
// ---------------------------------------------------------------------------

/// One connected USB device (root hubs excluded).
#[derive(Debug, Clone, PartialEq)]
pub struct UsbDevice {
    pub sysname: String,
    pub bus: u32,
    /// Hubs between the root port and this device (0 = plugged straight into the root hub).
    pub depth: usize,
    pub manufacturer: String,
    pub product: String,
    pub vid: String,
    pub pid: String,
    pub speed_mbps: f64,
    pub class: DevClass,
    pub power_control: String,
    /// Fastest HID interrupt-IN endpoint `bInterval` (lowest value).
    pub b_interval: Option<u8>,
    pub hidraw: Vec<String>,
    pub hid_access: Option<HidrawAccess>,
}

impl UsbDevice {
    pub fn name(&self) -> String {
        let m = self.manufacturer.trim();
        let p = self.product.trim();
        match (m.is_empty(), p.is_empty()) {
            (_, false) if !m.is_empty() && !p.to_lowercase().contains(&m.to_lowercase()) => format!("{m} {p}"),
            (_, false) => p.to_string(),
            (false, true) => m.to_string(),
            (true, true) => self.vid_pid(),
        }
    }

    pub fn vid_pid(&self) -> String {
        format!("{}:{}", self.vid, self.pid)
    }

    pub fn port_label(&self) -> String {
        match self.depth {
            0 => "Direct".into(),
            1 => "Via Hub".into(),
            n => format!("Via Hub ×{n}"),
        }
    }

    pub fn poll_hz(&self) -> Option<u32> {
        self.b_interval.map(|b| poll_hz(self.speed_mbps, b))
    }

    pub fn autosuspend(&self) -> bool {
        self.power_control == "auto"
    }

    pub fn is_gaming_pointer(&self) -> bool {
        self.class == DevClass::HidMouse
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PciInfo {
    pub bdf: String,
    pub vendor: u16,
    pub device: u16,
    pub class: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrqInfo {
    pub irq: u32,
    pub total: u64,
    pub cpus: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    CleanDirect,
    SharedBus,
    Bottleneck,
    Empty,
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Verdict::CleanDirect => "CLEAN DIRECT",
            Verdict::SharedBus => "SHARED BUS",
            Verdict::Bottleneck => "BOTTLENECK",
            Verdict::Empty => "EMPTY",
        }
    }
}

/// Score, verdict and the human reasons behind them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grade {
    pub score: u8,
    pub verdict: Verdict,
    pub reasons: Vec<String>,
    pub advice: String,
}

/// One root hub (`usbN`) and what hangs off it.
#[derive(Debug, Clone, PartialEq)]
pub struct UsbBus {
    pub bus: u32,
    pub speed_mbps: f64,
    pub driver: String,
    pub pci: Option<PciInfo>,
    pub class: ControllerClass,
    pub irq: Option<IrqInfo>,
    pub devices: Vec<UsbDevice>,
    pub grade: Grade,
    /// Other root buses served by the same host controller (xHCI has a USB 2 and a USB 3 bus).
    pub sibling_buses: Vec<u32>,
}

impl UsbBus {
    pub fn kind(&self) -> &'static str {
        self.pci.as_ref().map(|p| hc_kind(p.class)).unwrap_or("USB")
    }

    /// `Bus 003 · CPU-Direct xHCI · 480 Mbps`.
    pub fn header(&self) -> String {
        let place = match self.class {
            ControllerClass::PcieXhci => "PCIe".to_string(),
            c => c.label().to_string(),
        };
        format!("Bus {:03} · {place} {} · {}", self.bus, self.kind(), speed_label(self.speed_mbps))
    }

    /// `IRQ 48 (CPU 12)`.
    pub fn irq_label(&self) -> String {
        match &self.irq {
            Some(i) => format!("IRQ {} ({})", i.irq, cpu_label(&i.cpus)),
            None => "IRQ —".into(),
        }
    }

    fn controller_key(&self) -> String {
        self.pci.as_ref().map(|p| p.bdf.clone()).unwrap_or_else(|| format!("bus{}", self.bus))
    }
}

/// The whole picture for the page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsbTopology {
    pub buses: Vec<UsbBus>,
    pub tip: Option<String>,
}

impl UsbTopology {
    /// Distinct host controllers (an xHCI's USB 2 + USB 3 buses count once).
    pub fn controller_count(&self) -> usize {
        let mut keys: Vec<String> = self.buses.iter().map(UsbBus::controller_key).collect();
        keys.sort();
        keys.dedup();
        keys.len()
    }

    pub fn active_count(&self) -> usize {
        self.buses.iter().filter(|b| !b.devices.is_empty()).count()
    }

    pub fn count(&self, v: Verdict) -> usize {
        self.buses.iter().filter(|b| b.grade.verdict == v).count()
    }

    pub fn device_count(&self) -> usize {
        self.buses.iter().map(|b| b.devices.len()).sum()
    }
}

// ---------------------------------------------------------------------------
// Grading
// ---------------------------------------------------------------------------

/// Grade one bus. `controller_peers` = devices on the other buses of the same host controller:
/// they share its scheduler and its interrupt, so they count as contention too.
pub fn grade_bus(bus_speed_mbps: f64, devices: &[UsbDevice], controller_peers: &[&UsbDevice]) -> Grade {
    let mut reasons = Vec::new();
    let mut score: i32 = 100;
    let all: Vec<&UsbDevice> = devices.iter().chain(controller_peers.iter().copied()).collect();
    if devices.is_empty() {
        let busy = all.iter().any(|d| d.class.contends());
        return Grade {
            score: if busy { 80 } else { 100 },
            verdict: Verdict::Empty,
            reasons,
            advice: if busy {
                "Free ports, but this controller already serves busy devices on its other bus.".into()
            } else if bus_speed_mbps >= 480.0 {
                "Free root ports: a good home for a high-rate mouse receiver.".into()
            } else {
                "Free legacy root ports (slow bus).".into()
            },
        };
    }
    let mut bottleneck = false;
    if bus_speed_mbps > 0.0 && bus_speed_mbps < 480.0 {
        bottleneck = true;
        score -= 45;
        reasons.push(format!("Root bus is only {} (no High-Speed)", speed_label(bus_speed_mbps)));
    }
    for m in devices.iter().filter(|d| d.is_gaming_pointer()) {
        if m.depth > 0 {
            bottleneck = true;
            score -= 35;
            reasons.push(format!("{} is behind an external hub", m.name()));
        }
        if m.speed_mbps > 0.0 && m.speed_mbps <= 12.0 {
            bottleneck = true;
            score -= 25;
            reasons.push(format!("{} runs at {} (caps polling at 1000 Hz)", m.name(), speed_label(m.speed_mbps)));
        }
        if m.autosuspend() {
            bottleneck = true;
            score -= 25;
            reasons.push(format!("{} has USB autosuspend on (power/control = auto)", m.name()));
        }
    }
    let contenders: Vec<&&UsbDevice> = all.iter().filter(|d| d.class.contends()).collect();
    for c in &contenders {
        score -= 12;
        reasons.push(format!("Shares the controller with {} ({})", c.name(), c.class.label()));
    }
    let verdict = if bottleneck {
        Verdict::Bottleneck
    } else if !contenders.is_empty() {
        Verdict::SharedBus
    } else {
        Verdict::CleanDirect
    };
    let advice = match verdict {
        Verdict::Bottleneck => {
            "Plug the mouse / receiver straight into a High-Speed root port and keep it Always Awake.".into()
        }
        Verdict::SharedBus => {
            "Shares controller with audio/hub/storage — move 4K/8K dongle to a clean controller for lowest jitter".into()
        }
        _ => "Nothing else competes for this controller.".into(),
    };
    Grade {
        score: score.clamp(0, 100) as u8,
        verdict,
        reasons,
        advice,
    }
}

/// Fill in each bus's grade (with its controller peers) and the page-wide tip.
pub fn finish(mut buses: Vec<UsbBus>) -> UsbTopology {
    buses.sort_by_key(|b| b.bus);
    let snapshot = buses.clone();
    for b in &mut buses {
        let key = b.controller_key();
        let peers: Vec<&UsbDevice> = snapshot
            .iter()
            .filter(|o| o.bus != b.bus && o.controller_key() == key)
            .flat_map(|o| o.devices.iter())
            .collect();
        b.sibling_buses = snapshot.iter().filter(|o| o.bus != b.bus && o.controller_key() == key).map(|o| o.bus).collect();
        b.grade = grade_bus(b.speed_mbps, &b.devices, &peers);
    }
    let tip = best_move_tip(&buses);
    UsbTopology { buses, tip }
}

/// When a mouse / receiver sits on a shared or bottlenecked bus while a cleaner High-Speed
/// controller exists, name the move. Prefers CPU-Direct, then an empty bus, then the lowest bus.
pub fn best_move_tip(buses: &[UsbBus]) -> Option<String> {
    let (src, mouse) = buses.iter().find_map(|b| {
        if !matches!(b.grade.verdict, Verdict::SharedBus | Verdict::Bottleneck) {
            return None;
        }
        b.devices.iter().filter(|d| d.is_gaming_pointer()).max_by_key(|d| d.poll_hz().unwrap_or(0)).map(|m| (b, m))
    })?;
    let src_key = src.controller_key();
    let usable = |b: &&UsbBus| {
        b.controller_key() != src_key
            && b.speed_mbps >= 480.0
            && (b.grade.verdict == Verdict::Empty || (b.grade.verdict == Verdict::CleanDirect && !b.devices.iter().any(UsbDevice::is_gaming_pointer)))
            && b.grade.score >= 80
    };
    // A USB 2 device lands on the High-Speed bus of the target controller; any bus of it works.
    let target = buses.iter().filter(usable).min_by_key(|b| {
        (
            b.class != ControllerClass::CpuDirect,
            b.grade.verdict != Verdict::Empty,
            b.bus,
        )
    })?;
    let rate = mouse.poll_hz().map(|h| format!(" ({})", hz_label(h))).unwrap_or_default();
    Some(format!(
        "Esport tip: {}{rate} sits on Bus {:03} ({}). Move it to a port on Bus {:03} ({} {}, {}) for the lowest jitter.",
        mouse.name(),
        src.bus,
        src.grade.verdict.label(),
        target.bus,
        target.class.label(),
        target.kind(),
        if target.devices.is_empty() { "empty".to_string() } else { "clean".to_string() },
    ))
}

// ---------------------------------------------------------------------------
// Sysfs scan
// ---------------------------------------------------------------------------

fn read_trim(p: &Path) -> String {
    fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default()
}

fn sorted_dir(p: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(p).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    v.sort();
    v
}

fn file_name(p: &Path) -> String {
    p.file_name().and_then(|s| s.to_str()).unwrap_or_default().to_string()
}

fn parse_hex_u32(raw: &str) -> u32 {
    u32::from_str_radix(raw.trim().trim_start_matches("0x"), 16).unwrap_or(0)
}

/// Root of all reads: `NFUA_SETTINGS_ROOT`, else `/`.
pub fn sys_root() -> PathBuf {
    env::var("NFUA_SETTINGS_ROOT").ok().filter(|s| !s.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// Scan the live system (or the fake tree under `NFUA_SETTINGS_ROOT`).
pub fn load() -> UsbTopology {
    scan(&sys_root())
}

fn read_iface(intf: &Path) -> IfaceInfo {
    IfaceInfo {
        class: read_trim(&intf.join("bInterfaceClass")).to_ascii_lowercase(),
        subclass: read_trim(&intf.join("bInterfaceSubClass")).to_ascii_lowercase(),
        protocol: read_trim(&intf.join("bInterfaceProtocol")).to_ascii_lowercase(),
        pointer: mouse_esports::interface_is_mouse(intf),
    }
}

/// Lowest `bInterval` among interrupt-IN endpoints of this interface.
fn iface_b_interval(intf: &Path) -> Option<u8> {
    sorted_dir(intf)
        .into_iter()
        .filter(|p| file_name(p).starts_with("ep_"))
        .filter(|ep| read_trim(&ep.join("type")).eq_ignore_ascii_case("interrupt") && read_trim(&ep.join("direction")).eq_ignore_ascii_case("in"))
        .filter_map(|ep| parse_b_interval(&read_trim(&ep.join("bInterval"))))
        .min()
}

fn scan_device(root: &Path, dev: &Path, bus: u32, depth: usize) -> UsbDevice {
    let name = file_name(dev);
    let prefix = format!("{name}:");
    let intfs: Vec<PathBuf> = sorted_dir(dev).into_iter().filter(|p| file_name(p).starts_with(&prefix)).collect();
    let ifaces: Vec<IfaceInfo> = intfs.iter().map(|i| read_iface(i)).collect();
    let class = classify_device(&read_trim(&dev.join("bDeviceClass")).to_ascii_lowercase(), &ifaces);
    let mut b_interval = None;
    let mut hidraw = Vec::new();
    for (i, info) in intfs.iter().zip(&ifaces) {
        if info.class == "03" {
            if let Some(b) = iface_b_interval(i) {
                b_interval = Some(b_interval.map_or(b, |cur: u8| cur.min(b)));
            }
            hidraw.extend(mouse_esports::hidraw_nodes(i));
        }
    }
    let hid_access = class.is_hid().then(|| mouse_esports::hidraw_access(root, &hidraw));
    UsbDevice {
        sysname: name,
        bus,
        depth,
        manufacturer: read_trim(&dev.join("manufacturer")),
        product: read_trim(&dev.join("product")),
        vid: read_trim(&dev.join("idVendor")),
        pid: read_trim(&dev.join("idProduct")),
        speed_mbps: read_trim(&dev.join("speed")).parse().unwrap_or(0.0),
        class,
        power_control: read_trim(&dev.join("power/control")),
        b_interval,
        hidraw,
        hid_access,
    }
}

fn pci_topo(pci_dir: &Path, bdf: &str, hops: usize, vendor: u16) -> PciTopo {
    let bus_prefix = &bdf[..8];
    let sibling_classes = pci_dir
        .parent()
        .map(sorted_dir)
        .unwrap_or_default()
        .into_iter()
        .map(|p| file_name(&p))
        .filter(|n| is_bdf(n) && n != bdf && n.starts_with(bus_prefix))
        .map(|n| parse_hex_u32(&read_trim(&pci_dir.with_file_name(&n).join("class"))))
        .collect();
    let slot = u8::from_str_radix(&bdf[8..10], 16).unwrap_or(0);
    let function = bdf[11..].parse().unwrap_or(0);
    PciTopo { hops, vendor, slot, function, sibling_classes }
}

fn read_irq(root: &Path, pci_dir: &Path, bdf: &str, lines: &[IrqLine]) -> Option<IrqInfo> {
    let mut cands: Vec<u32> = sorted_dir(&pci_dir.join("msi_irqs")).iter().filter_map(|p| file_name(p).parse().ok()).collect();
    if let Ok(n) = read_trim(&pci_dir.join("irq")).parse::<u32>() {
        cands.push(n);
    }
    let (irq, total) = pick_irq(lines, &cands, bdf)?;
    let base = root.join(format!("proc/irq/{irq}"));
    let mut cpus = read_trim(&base.join("effective_affinity_list"));
    if cpus.is_empty() {
        cpus = read_trim(&base.join("smp_affinity_list"));
    }
    Some(IrqInfo { irq, total, cpus })
}

/// Scan `<root>/sys/bus/usb/devices` into graded buses.
pub fn scan(root: &Path) -> UsbTopology {
    let base = root.join("sys/bus/usb/devices");
    let entries = sorted_dir(&base);
    let irq_lines = parse_interrupts(&fs::read_to_string(root.join("proc/interrupts")).unwrap_or_default());
    let mut buses: Vec<UsbBus> = Vec::new();
    for e in &entries {
        let name = file_name(e);
        let Some(num) = name.strip_prefix("usb").and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let canon = fs::canonicalize(e).unwrap_or_else(|_| e.clone());
        let pci_dir = canon.parent().map(Path::to_path_buf).unwrap_or_default();
        let pci_name = file_name(&pci_dir);
        let (pci, class, irq, driver) = if is_bdf(&pci_name) {
            let vendor = parse_hex_u32(&read_trim(&pci_dir.join("vendor"))) as u16;
            let device = parse_hex_u32(&read_trim(&pci_dir.join("device"))) as u16;
            let pclass = parse_hex_u32(&read_trim(&pci_dir.join("class")));
            let hops = pci_chain(&canon.to_string_lossy()).len();
            let topo = pci_topo(&pci_dir, &pci_name, hops, vendor);
            let driver = fs::read_link(pci_dir.join("driver")).map(|p| file_name(&p)).unwrap_or_default();
            let irq = read_irq(root, &pci_dir, &pci_name, &irq_lines);
            (Some(PciInfo { bdf: pci_name.clone(), vendor, device, class: pclass }), classify_controller(&topo), irq, driver)
        } else {
            let driver = fs::read_link(pci_dir.join("driver")).map(|p| file_name(&p)).unwrap_or_default();
            (None, ControllerClass::Integrated, None, driver)
        };
        buses.push(UsbBus {
            bus: read_trim(&e.join("busnum")).parse().unwrap_or(num),
            speed_mbps: read_trim(&e.join("speed")).parse().unwrap_or(0.0),
            driver,
            pci,
            class,
            irq,
            devices: Vec::new(),
            grade: Grade { score: 100, verdict: Verdict::Empty, reasons: Vec::new(), advice: String::new() },
            sibling_buses: Vec::new(),
        });
    }
    for e in &entries {
        let name = file_name(e);
        let Some((bus, ports)) = parse_port_path(&name) else {
            continue;
        };
        if !e.join("idVendor").exists() {
            continue;
        }
        let dev = scan_device(root, e, bus, ports.len() - 1);
        if let Some(b) = buses.iter_mut().find(|b| b.bus == bus) {
            b.devices.push(dev);
        }
    }
    for b in &mut buses {
        b.devices.sort_by(|a, c| {
            let ka: Vec<u32> = parse_port_path(&a.sysname).map(|p| p.1).unwrap_or_default();
            let kc: Vec<u32> = parse_port_path(&c.sysname).map(|p| p.1).unwrap_or_default();
            ka.cmp(&kc)
        });
    }
    finish(buses)
}

// ---------------------------------------------------------------------------
// Page rendering
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ink {
    Ok,
    Warn,
    Err,
    Dim,
    Accent,
}

fn ink(at: &AdvTheme, k: Ink) -> (u8, u8, u8) {
    match k {
        Ink::Ok => at.ok,
        Ink::Warn => at.warn,
        Ink::Err => at.err,
        Ink::Dim => at.dim,
        Ink::Accent => at.accent,
    }
}

fn verdict_ink(v: Verdict) -> Ink {
    match v {
        Verdict::CleanDirect => Ink::Ok,
        Verdict::SharedBus => Ink::Warn,
        Verdict::Bottleneck => Ink::Err,
        Verdict::Empty => Ink::Dim,
    }
}

/// Status dot colour of one device row.
fn device_ink(d: &UsbDevice) -> Ink {
    if d.is_gaming_pointer() {
        if d.depth > 0 || d.autosuspend() || (d.speed_mbps > 0.0 && d.speed_mbps <= 12.0) {
            Ink::Err
        } else {
            Ink::Ok
        }
    } else if d.class.contends() {
        Ink::Warn
    } else {
        Ink::Dim
    }
}

#[cfg(test)]
pub(crate) fn device_chips(d: &UsbDevice) -> Vec<(String, Ink)> {
    device_chips_for("en", d)
}

/// The localized chips shown under a device name: `(text, ink)`.
pub(crate) fn device_chips_for(loc: &str, d: &UsbDevice) -> Vec<(String, Ink)> {
    let mut v = vec![(
        crate::l10n::tr_usb_dev_class(loc, d.class).to_string(),
        if d.is_gaming_pointer() { Ink::Accent } else { Ink::Dim },
    )];
    let port_ink = if d.depth == 0 {
        Ink::Ok
    } else if d.is_gaming_pointer() {
        Ink::Err
    } else {
        Ink::Warn
    };
    v.push((crate::l10n::tr_usb_port_place(loc, d), port_ink));
    let sp_ink = if d.speed_mbps >= 480.0 {
        Ink::Ok
    } else if d.is_gaming_pointer() {
        Ink::Err
    } else {
        Ink::Dim
    };
    v.push((crate::l10n::tr_usb_speed_label(loc, d.speed_mbps), sp_ink));
    if let Some(hz) = d.poll_hz() {
        let txt = crate::l10n::tr_usb_poll_cap(loc, hz);
        let k = if hz >= 1000 { Ink::Ok } else if d.is_gaming_pointer() { Ink::Warn } else { Ink::Dim };
        v.push((txt, k));
    }
    match d.power_control.as_str() {
        "on" => v.push((crate::l10n::tr_for(loc, "Always Awake").into(), Ink::Ok)),
        "auto" => v.push((
            crate::l10n::tr_for(loc, "Autosuspend").into(),
            if d.is_gaming_pointer() { Ink::Err } else { Ink::Warn },
        )),
        _ => {}
    }
    match d.hid_access {
        Some(HidrawAccess::Ready) => v.push((crate::l10n::tr_for(loc, "WebHID Ready").into(), Ink::Ok)),
        Some(HidrawAccess::Partial { ok, total }) => v.push((format!("hidraw {ok}/{total}"), Ink::Warn)),
        Some(HidrawAccess::Denied) => v.push((crate::l10n::tr_for(loc, "No hidraw uaccess").into(), Ink::Warn)),
        Some(HidrawAccess::NoNodes) | None => {}
    }
    v
}

/// Width of a chip / pill for `label` at `size`.
fn chip_w(text: &mut TextEngine, label: &str, size: f32, scale: f32, role: FontRole) -> i32 {
    text.measure_width(label, size, scale, role) + sc(16, scale)
}

/// A tinted rounded chip; returns its width.
#[allow(clippy::too_many_arguments)]
fn draw_chip(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    at: &AdvTheme,
    x: i32,
    y: i32,
    h: i32,
    label: &str,
    col: (u8, u8, u8),
    size: f32,
    role: FontRole,
    strong: bool,
    scale: f32,
) -> i32 {
    let w = chip_w(text, label, size, scale, role);
    let bg = if strong { col } else { blend_rgb(col, at.card_bg, if at.light { 0.13 } else { 0.20 }) };
    let fg = if strong { theme::contrast_ink(col) } else { theme::ensure_visible_on_bg(col, bg, 4.5) };
    fill_round_rect(surf, x, y, w, h, (h / 2) as f32, bg, 255);
    let (a, _, lh) = text.line_metrics(size, scale, role);
    surf.draw_text(text, x + sc(8, scale), y + (h - lh) / 2 + a, x + w, label, size, scale, role, fg);
    w
}

/// Lay chips out left to right, wrapping at `x + w`. Returns the bottom edge.
#[allow(clippy::too_many_arguments)]
fn draw_chip_flow(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    at: &AdvTheme,
    x: i32,
    y: i32,
    w: i32,
    ph: i32,
    chips: &[(String, Ink)],
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let h = s(20);
    let gap = s(6);
    let (mut cx, mut cy) = (x, y);
    for (label, k) in chips {
        let cw = chip_w(text, label, 11.5, scale, FontRole::UiRegular);
        if cx > x && cx + cw > x + w {
            cx = x;
            cy += h + gap;
        }
        if cy + h > 0 && cy < ph {
            draw_chip(surf, text, at, cx, cy, h, label, ink(at, *k), 11.5, FontRole::UiRegular, false, scale);
        }
        cx += cw + gap;
    }
    cy + h
}

/// Measure-only twin of [`draw_chip_flow`] (row heights are needed before drawing the card).
fn chip_flow_height(text: &mut TextEngine, w: i32, chips: &[(String, Ink)], scale: f32) -> i32 {
    let s = |v: i32| sc(v, scale);
    let h = s(20);
    let gap = s(6);
    let (mut cx, mut rows) = (0, 1);
    for (label, _) in chips {
        let cw = chip_w(text, label, 11.5, scale, FontRole::UiRegular);
        if cx > 0 && cx + cw > w {
            cx = 0;
            rows += 1;
        }
        cx += cw + gap;
    }
    rows * h + (rows - 1) * gap
}

#[allow(clippy::too_many_arguments)]
fn draw_line(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    x: i32,
    y: i32,
    max_x: i32,
    s: &str,
    size: f32,
    role: FontRole,
    col: (u8, u8, u8),
    scale: f32,
) {
    let (a, _, _) = text.line_metrics(size, scale, role);
    let el = text.elide_right(s, (max_x - x).max(1), size, scale, role);
    surf.draw_text(text, x, y + a, max_x, &el, size, scale, role, col);
}

/// Draw the whole USB page body. Returns the next free y.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_page(
    surf: &mut ShmSurface,
    text: &mut TextEngine,
    hits: &mut Vec<HitRect>,
    at: &AdvTheme,
    view: &RenderView<'_>,
    x: i32,
    mut y: i32,
    w: i32,
    ph: i32,
    scale: f32,
) -> i32 {
    let s = |v: i32| sc(v, scale);
    let vis = |yy: i32, hh: i32| yy + hh > 0 && yy < ph;
    let loc = crate::l10n::view_locale(view.active_locale);
    let topo = view.usb_topology;
    let pad = s(16);

    // --- Summary strip --------------------------------------------------------------------
    let strip_h = s(76);
    if vis(y, strip_h) {
        draw_styled_card(surf, at, x, y, w, strip_h, at.card_bg, at.border);
        let ref_lbl = crate::l10n::tr_for(loc, "Refresh Ports");
        let bw = (text.measure_width(ref_lbl, 13.5, scale, FontRole::UiRegular) + s(28))
            .max(s(132))
            .min((w / 3).max(s(120)));
        let bh = s(32);
        let bx = x + w - pad - bw;
        draw_styled_btn(surf, text, hits, at, REFRESH_HIT, ref_lbl, bx, y + (strip_h - bh) / 2, bw, bh, true, true, view.hover_id, scale);
        let stats: Vec<(String, &str, (u8, u8, u8))> = match topo {
            None => vec![("…".into(), crate::l10n::tr_for(loc, "Scanning USB buses"), at.dim)],
            Some(t) => {
                let bott = t.count(Verdict::Bottleneck);
                vec![
                    (format!("{}", t.active_count()), crate::l10n::tr_for(loc, "Active buses"), at.text),
                    (format!("{}", t.controller_count()), crate::l10n::tr_for(loc, "Controllers"), at.text),
                    (format!("{}", t.count(Verdict::CleanDirect)), crate::l10n::tr_for(loc, "Clean Direct"), at.ok),
                    (format!("{}", t.device_count()), crate::l10n::tr_for(loc, "Devices"), at.text),
                    (format!("{bott}"), crate::l10n::tr_for(loc, "Bottlenecks"), if bott > 0 { at.err } else { at.ok }),
                ]
            }
        };
        let avail = (bx - x - pad - s(8)).max(s(80));
        let tile_w = (avail / stats.len().max(1) as i32).max(s(70));
        let (va, _, vlh) = text.line_metrics(22.0, scale, FontRole::UiBold);
        let (la, _, llh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
        let top = y + (strip_h - vlh - llh - s(2)) / 2;
        for (i, (val, lbl, col)) in stats.iter().enumerate() {
            let tx = x + pad + i as i32 * tile_w;
            if tx + s(40) > bx {
                break;
            }
            if i > 0 {
                surf.fill_rect(tx - s(10), y + s(14), 1, strip_h - s(28), at.divider);
            }
            let vc = theme::ensure_visible_on_bg(*col, at.card_bg, 4.5);
            surf.draw_text(text, tx, top + va, tx + tile_w - s(12), val, 22.0, scale, FontRole::UiBold, vc);
            let el = text.elide_right(lbl, (tile_w - s(14)).max(s(24)), 12.0, scale, FontRole::UiRegular);
            surf.draw_text(text, tx, top + vlh + s(2) + la, tx + tile_w - s(12), &el, 12.0, scale, FontRole::UiRegular, at.dim);
        }
    }
    y += strip_h + s(12);

    let Some(topo) = topo else {
        return y;
    };
    if topo.buses.is_empty() {
        let h = s(46);
        if vis(y, h) {
            draw_styled_card(surf, at, x, y, w, h, at.card_bg, at.border);
            draw_line(
                surf, text, x + pad, y + s(14), x + w - pad,
                crate::l10n::tr_for(loc, "No USB root hubs found under /sys/bus/usb/devices."),
                13.5, FontRole::UiRegular, at.dim, scale,
            );
        }
        return y + h + s(12);
    }

    // --- Esport tip banner ----------------------------------------------------------------
    if let Some(tip) = crate::l10n::tr_usb_tip(loc, topo) {
        let lines = wrap_lines(text, &tip, w - pad * 2 - s(10), 13.0, scale, FontRole::UiBold, 4);
        let (_, _, lh) = text.line_metrics(13.0, scale, FontRole::UiBold);
        let h = s(20) + lines.len() as i32 * (lh + s(2));
        if vis(y, h) {
            let bg = blend_rgb(at.accent, at.card_bg, if at.light { 0.10 } else { 0.18 });
            draw_styled_card(surf, at, x, y, w, h, bg, blend_rgb(at.accent, at.border, 0.6));
            surf.fill_rect(x, y, s(4), h, at.accent);
            let col = theme::ensure_visible_on_bg(at.text, bg, 4.5);
            let mut ty = y + s(10);
            for ln in &lines {
                draw_line(surf, text, x + pad + s(4), ty, x + w - pad, ln, 13.0, FontRole::UiBold, col, scale);
                ty += lh + s(2);
            }
        }
        y += h + s(12);
    }

    // --- Per-bus cards --------------------------------------------------------------------
    let (_, _, hlh) = text.line_metrics(15.0, scale, FontRole::UiBold);
    let (_, _, slh) = text.line_metrics(12.0, scale, FontRole::UiRegular);
    let (_, _, nlh) = text.line_metrics(13.5, scale, FontRole::UiRegular);
    let pill_h = s(22);
    for bus in &topo.buses {
        let inner_w = w - pad * 2;
        let dot = s(8);
        let chips_x_off = dot + s(10);
        let chip_rows: Vec<Vec<(String, Ink)>> = bus.devices.iter().map(|d| device_chips_for(loc, d)).collect();
        let row_hs: Vec<i32> = chip_rows
            .iter()
            .map(|c| s(10) + nlh + s(6) + chip_flow_height(text, inner_w - chips_x_off, c, scale) + s(10))
            .collect();
        let show_advice = matches!(bus.grade.verdict, Verdict::SharedBus | Verdict::Bottleneck);
        let reasons: Vec<String> = if show_advice {
            bus.grade
                .reasons
                .iter()
                .take(3)
                .map(|r| crate::l10n::tr_usb_bus_reason(loc, r).into_owned())
                .collect()
        } else {
            Vec::new()
        };
        let advice_tr = crate::l10n::tr_usb_bus_advice(loc, &bus.grade.advice);
        let advice_lines = if show_advice {
            wrap_lines(text, &advice_tr, inner_w, 12.5, scale, FontRole::UiBold, 3)
        } else {
            Vec::new()
        };
        let (_, _, alh) = text.line_metrics(12.5, scale, FontRole::UiBold);
        let head_h = s(14) + hlh.max(pill_h) + s(4) + slh + s(12);
        let advice_h = if show_advice { advice_lines.len() as i32 * (alh + s(2)) + reasons.len() as i32 * (slh + s(3)) + s(10) } else { 0 };
        let body_h = if bus.devices.is_empty() { slh + s(16) } else { row_hs.iter().sum::<i32>() };
        let card_h = head_h + advice_h + body_h + s(4);
        if vis(y, card_h) {
            let vk = verdict_ink(bus.grade.verdict);
            let vcol = ink(at, vk);
            let border = if bus.grade.verdict == Verdict::Empty { at.border } else { blend_rgb(vcol, at.border, 0.55) };
            draw_styled_card(surf, at, x, y, w, card_h, at.card_bg, border);
            surf.fill_rect(x, y, s(4), card_h, if bus.grade.verdict == Verdict::Empty { at.divider } else { vcol });

            // Header: title + verdict pill (+ score).
            let pill = crate::l10n::tr_usb_verdict(loc, bus.grade.verdict);
            let pw = chip_w(text, pill, 11.5, scale, FontRole::UiBold);
            let score_txt = crate::l10n::tr_usb_score(loc, u32::from(bus.grade.score));
            let sw = text.measure_width(&score_txt, 12.0, scale, FontRole::UiBold);
            let px = x + w - pad - pw;
            let hy = y + s(14);
            let header_txt = crate::l10n::tr_usb_bus_header(loc, bus);
            draw_line(surf, text, x + pad, hy + (hlh.max(pill_h) - hlh) / 2, px - sw - s(20), &header_txt, 15.0, FontRole::UiBold, at.text, scale);
            let pill_bg = if bus.grade.verdict == Verdict::Empty { blend_rgb(at.dim, at.card_bg, 0.35) } else { vcol };
            draw_chip(surf, text, at, px, hy + (hlh.max(pill_h) - pill_h) / 2, pill_h, pill, pill_bg, 11.5, FontRole::UiBold, true, scale);
            let sc_col = theme::ensure_visible_on_bg(if bus.grade.verdict == Verdict::Empty { at.dim } else { vcol }, at.card_bg, 4.5);
            draw_line(surf, text, px - sw - s(10), hy + (hlh.max(pill_h) - slh) / 2, px - s(4), &score_txt, 12.0, FontRole::UiBold, sc_col, scale);

            // Sub-line: IRQ, driver, PCI address, sibling bus.
            let mut sub = vec![crate::l10n::tr_usb_irq_label(loc, bus)];
            if !bus.driver.is_empty() {
                sub.push(bus.driver.clone());
            }
            if let Some(p) = &bus.pci {
                sub.push(format!("PCI {} [{:04x}:{:04x}]", p.bdf, p.vendor, p.device));
            }
            if !bus.sibling_buses.is_empty() {
                sub.push(crate::l10n::tr_usb_sibling_bus(loc, &bus.sibling_buses));
            }
            let sy = hy + hlh.max(pill_h) + s(4);
            draw_line(surf, text, x + pad, sy, x + w - pad, &sub.join("  ·  "), 12.0, FontRole::UiRegular, at.dim, scale);
            let mut ry = y + head_h;

            if show_advice {
                let acol = theme::ensure_visible_on_bg(vcol, at.card_bg, 4.5);
                for ln in &advice_lines {
                    draw_line(surf, text, x + pad, ry, x + w - pad, ln, 12.5, FontRole::UiBold, acol, scale);
                    ry += alh + s(2);
                }
                for r in &reasons {
                    draw_line(surf, text, x + pad + s(12), ry + s(1), x + w - pad, &format!("• {r}"), 12.0, FontRole::UiRegular, at.dim, scale);
                    ry += slh + s(3);
                }
                ry += s(10);
            }

            surf.fill_rect(x + pad, ry - s(6), inner_w, 1, at.divider);
            if bus.devices.is_empty() {
                let no_dev = crate::l10n::tr_usb_no_devices(loc, &bus.grade.advice);
                draw_line(surf, text, x + pad, ry + s(4), x + w - pad, &no_dev, 12.0, FontRole::UiRegular, at.dim, scale);
            }
            for (i, (d, chips)) in bus.devices.iter().zip(&chip_rows).enumerate() {
                let rh = row_hs[i];
                if i > 0 {
                    surf.fill_rect(x + pad + chips_x_off, ry, inner_w - chips_x_off, 1, at.divider);
                }
                if vis(ry, rh) {
                    let ny = ry + s(10);
                    let dcol = ink(at, device_ink(d));
                    fill_round_rect(surf, x + pad, ny + (nlh - dot) / 2, dot, dot, (dot / 2) as f32, dcol, 255);
                    let nx = x + pad + chips_x_off;
                    let vp = format!("({})", d.vid_pid());
                    let vpw = text.measure_width(&vp, 12.0, scale, FontRole::UiRegular);
                    let name = text.elide_right(&d.name(), (inner_w - chips_x_off - vpw - s(10)).max(s(40)), 13.5, scale, FontRole::UiRegular);
                    let nw = text.measure_width(&name, 13.5, scale, FontRole::UiRegular);
                    draw_line(surf, text, nx, ny, x + w - pad, &name, 13.5, FontRole::UiRegular, at.text, scale);
                    draw_line(surf, text, nx + nw + s(8), ny + (nlh - slh) / 2, x + w - pad, &vp, 12.0, FontRole::UiRegular, at.dim, scale);
                    draw_chip_flow(surf, text, at, nx, ny + nlh + s(6), inner_w - chips_x_off, ph, chips, scale);
                }
                ry += rh;
            }
        }
        y += card_h + s(12);
    }

    // Legend footer.
    let legend = crate::l10n::tr_for(
        loc,
        "Read-only: sysfs, /proc/interrupts and /dev/hidraw, no root. Polling = fastest HID interrupt endpoint (bInterval). CPU-Direct controllers have the shortest path to the cores; keep a 4K/8K receiver alone on one.",
    );
    let lines = wrap_lines(text, legend, w, 12.0, scale, FontRole::UiRegular, 4);
    for ln in &lines {
        if vis(y, slh) {
            draw_line(surf, text, x, y, x + w, ln, 12.0, FontRole::UiRegular, at.dim, scale);
        }
        y += slh + s(2);
    }
    y + s(12)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str, class: DevClass, speed: f64, pc: &str, b: Option<u8>) -> UsbDevice {
        let (bus, ports) = parse_port_path(name).unwrap();
        UsbDevice {
            sysname: name.into(),
            bus,
            depth: ports.len() - 1,
            manufacturer: String::new(),
            product: format!("Test {}", class.label()),
            vid: "1234".into(),
            pid: "5678".into(),
            speed_mbps: speed,
            class,
            power_control: pc.into(),
            b_interval: b,
            hidraw: Vec::new(),
            hid_access: None,
        }
    }

    fn bus(n: u32, bdf: &str, class: ControllerClass, speed: f64, devices: Vec<UsbDevice>) -> UsbBus {
        UsbBus {
            bus: n,
            speed_mbps: speed,
            driver: "xhci_hcd".into(),
            pci: Some(PciInfo { bdf: bdf.into(), vendor: 0x1022, device: 1, class: 0x0c0330 }),
            class,
            irq: None,
            devices,
            grade: Grade { score: 0, verdict: Verdict::Empty, reasons: vec![], advice: String::new() },
            sibling_buses: vec![],
        }
    }

    #[test]
    fn speed_labels() {
        assert_eq!(speed_label(1.5), "1.5 Mbps");
        assert_eq!(speed_label(12.0), "12 Mbps");
        assert_eq!(speed_label(480.0), "480 Mbps");
        assert_eq!(speed_label(5000.0), "5 Gbps");
        assert_eq!(speed_label(10000.0), "10 Gbps");
        assert_eq!(speed_label(20000.0), "20 Gbps");
        assert_eq!(speed_label(0.0), "Unknown speed");
    }

    #[test]
    fn polling_math_matches_the_usb_spec() {
        // High-Speed: 125 µs micro-frames, 2^(b-1).
        assert_eq!(poll_hz(480.0, 1), 8000);
        assert_eq!(poll_hz(480.0, 2), 4000);
        assert_eq!(poll_hz(480.0, 3), 2000);
        assert_eq!(poll_hz(480.0, 4), 1000);
        assert_eq!(poll_hz(480.0, 7), 125);
        assert_eq!(poll_hz(5000.0, 1), 8000, "SuperSpeed uses the same micro-frame formula");
        assert_eq!(poll_hz(480.0, 16), 1, "huge intervals never divide by zero");
        assert_eq!(poll_hz(480.0, 0), 8000, "bInterval 0 is clamped to 1");
        // Full / Low-Speed: 1 ms frames.
        assert_eq!(poll_hz(12.0, 1), 1000);
        assert_eq!(poll_hz(12.0, 2), 500);
        assert_eq!(poll_hz(12.0, 8), 125);
        assert_eq!(poll_hz(1.5, 10), 100);
        assert_eq!(poll_hz(12.0, 0), 1000);
        assert_eq!(parse_b_interval("0a"), Some(10));
        assert_eq!(parse_b_interval("01\n"), Some(1));
        assert_eq!(parse_b_interval(""), None);
        assert_eq!(hz_label(4000), "4000 Hz");
    }

    #[test]
    fn device_classes() {
        let i = |c: &str, p: &str| IfaceInfo { class: c.into(), subclass: "00".into(), protocol: p.into(), pointer: false };
        assert_eq!(classify_device("09", &[i("09", "00")]), DevClass::Hub);
        assert_eq!(classify_device("00", &[i("01", "00"), i("01", "00"), i("03", "00")]), DevClass::Audio, "headset with HID buttons");
        assert_eq!(classify_device("ef", &[i("0e", "00"), i("01", "00")]), DevClass::Audio);
        assert_eq!(classify_device("ef", &[i("0e", "00")]), DevClass::Video);
        assert_eq!(classify_device("00", &[i("08", "50")]), DevClass::Storage);
        let bt = IfaceInfo { class: "e0".into(), subclass: "01".into(), protocol: "01".into(), pointer: false };
        assert_eq!(classify_device("e0", &[bt]), DevClass::Bluetooth);
        assert_eq!(classify_device("00", &[i("03", "02"), i("03", "01")]), DevClass::HidMouse, "receiver = mouse + keyboard");
        let report_mouse = IfaceInfo { class: "03".into(), subclass: "00".into(), protocol: "00".into(), pointer: true };
        assert_eq!(classify_device("00", &[report_mouse]), DevClass::HidMouse);
        assert_eq!(classify_device("00", &[i("03", "01")]), DevClass::HidKeyboard);
        assert_eq!(classify_device("00", &[i("03", "00")]), DevClass::Hid);
        assert_eq!(classify_device("00", &[i("11", "00")]), DevClass::Billboard);
        assert_eq!(classify_device("ff", &[i("ff", "00")]), DevClass::Vendor);
        assert_eq!(classify_device("00", &[]), DevClass::Other);
        assert!(DevClass::Hub.contends() && DevClass::Storage.contends() && !DevClass::HidMouse.contends());
    }

    #[test]
    fn port_paths() {
        assert_eq!(parse_port_path("3-4"), Some((3, vec![4])));
        assert_eq!(parse_port_path("1-5.1"), Some((1, vec![5, 1])));
        assert_eq!(parse_port_path("2-1.4.3"), Some((2, vec![1, 4, 3])));
        assert_eq!(parse_port_path("1-5:1.0"), None);
        assert_eq!(parse_port_path("usb1"), None);
        assert_eq!(parse_port_path("1-0:1.0"), None);
        let d = dev("2-1.4.3", DevClass::HidMouse, 480.0, "on", Some(1));
        assert_eq!((d.depth, d.port_label().as_str()), (2, "Via Hub ×2"));
        assert_eq!(dev("3-4", DevClass::Hid, 12.0, "on", None).port_label(), "Direct");
        assert_eq!(dev("1-5.1", DevClass::Hid, 12.0, "on", None).port_label(), "Via Hub");
    }

    #[test]
    fn device_names_fall_back_to_ids() {
        let mut d = dev("1-1", DevClass::Hid, 12.0, "on", None);
        d.manufacturer = "Acme".into();
        d.product = "Pointer".into();
        assert_eq!(d.name(), "Acme Pointer");
        d.product = "Acme Pointer".into();
        assert_eq!(d.name(), "Acme Pointer", "no doubled maker name");
        d.product.clear();
        assert_eq!(d.name(), "Acme");
        d.manufacturer.clear();
        assert_eq!(d.name(), "1234:5678");
    }

    #[test]
    fn pci_placement_heuristic() {
        assert!(is_bdf("0000:2d:00.3") && !is_bdf("pci0000:00") && !is_bdf("usb3"));
        assert_eq!(
            pci_chain("/sys/devices/pci0000:00/0000:00:08.1/0000:2d:00.3/usb3"),
            vec!["0000:00:08.1".to_string(), "0000:2d:00.3".to_string()]
        );
        // CPU I/O die: root port → controller with instrumentation / crypto / audio siblings.
        let cpu = PciTopo { hops: 2, vendor: 0x1022, slot: 0, function: 3, sibling_classes: vec![0x130000, 0x108000, 0x040300] };
        assert_eq!(classify_controller(&cpu), ControllerClass::CpuDirect);
        // Chipset I/O hub: the controller sits next to SATA and the downstream bridge.
        let chip = PciTopo { hops: 2, vendor: 0x1022, slot: 0, function: 0, sibling_classes: vec![0x010601, 0x060400] };
        assert_eq!(classify_controller(&chip), ControllerClass::Chipset);
        // Behind a PCIe switch.
        let deep = PciTopo { hops: 4, vendor: 0x1022, ..Default::default() };
        assert_eq!(classify_controller(&deep), ControllerClass::Chipset);
        // Root-bus controller: chipset-integrated, except the CPU's USB4 / Type-C slot.
        let pch = PciTopo { hops: 1, vendor: 0x8086, slot: 0x14, ..Default::default() };
        assert_eq!(classify_controller(&pch), ControllerClass::Chipset);
        let tcss = PciTopo { hops: 1, vendor: 0x8086, slot: 0x0d, ..Default::default() };
        assert_eq!(classify_controller(&tcss), ControllerClass::CpuDirect);
        // Lone platform controller on a root port.
        let lone = PciTopo { hops: 2, vendor: 0x8086, ..Default::default() };
        assert_eq!(classify_controller(&lone), ControllerClass::CpuDirect);
        // Any other vendor = discrete PCIe controller, wherever it sits.
        let card = PciTopo { hops: 3, vendor: 0x1b21, ..Default::default() };
        assert_eq!(classify_controller(&card), ControllerClass::PcieXhci);
        assert_eq!(classify_controller(&PciTopo::default()), ControllerClass::Integrated);
        assert_eq!(hc_kind(0x0c0330), "xHCI");
        assert_eq!(hc_kind(0x0c0320), "EHCI");
    }

    const INTERRUPTS: &str = "            CPU0       CPU1       CPU2
   0:         41          0          0  IR-IO-APIC    2-edge      timer
  39:        100        200          0  IR-PCI-MSIX-0000:02:00.0    0-edge      xhci_hcd
  48:          5      70000         10  IR-PCI-MSIX-0000:2d:00.3    0-edge      xhci_hcd
  49:          0          0          0  IR-PCI-MSIX-0000:2d:00.3    1-edge      xhci_hcd
  60:        900          0          0  IR-PCI-MSI 1048576-edge      ehci_hcd:usb5
  70:        123          0          0  IR-PCI-MSIX-0000:2b:00.0    0-edge      gpu_drv
 NMI:          0          0          0   Non-maskable interrupts
";

    #[test]
    fn interrupts_parse_and_match_controllers() {
        let lines = parse_interrupts(INTERRUPTS);
        assert_eq!(lines.len(), 6, "named rows like NMI are skipped");
        assert_eq!(lines[1], IrqLine { irq: 39, total: 300, desc: "IR-PCI-MSIX-0000:02:00.0 0-edge xhci_hcd".into() });
        // By PCI address: the busiest vector wins.
        assert_eq!(pick_irq(&lines, &[], "0000:2d:00.3"), Some((48, 70015)));
        assert_eq!(pick_irq(&lines, &[], "0000:02:00.0"), Some((39, 300)));
        // By the device's own MSI vector list (older kernels do not print the address).
        assert_eq!(pick_irq(&lines, &[60], "0000:00:12.0"), Some((60, 900)));
        // A vector that is not a host controller is never picked.
        assert_eq!(pick_irq(&lines, &[70], "0000:2b:00.0"), None);
        assert_eq!(pick_irq(&lines, &[], "0000:09:00.0"), None);
        assert_eq!(cpu_label("11"), "CPU 11");
        assert_eq!(cpu_label("0-15"), "CPUs 0-15");
        assert_eq!(cpu_label(""), "CPU ?");
    }

    #[test]
    fn grading_clean_shared_bottleneck_empty() {
        let mouse = dev("3-4", DevClass::HidMouse, 480.0, "on", Some(1));
        let g = grade_bus(480.0, std::slice::from_ref(&mouse), &[]);
        assert_eq!((g.verdict, g.score), (Verdict::CleanDirect, 100));

        let audio = dev("1-3", DevClass::Audio, 12.0, "on", None);
        let g = grade_bus(480.0, &[mouse.clone(), audio.clone()], &[]);
        assert_eq!(g.verdict, Verdict::SharedBus);
        assert!(g.advice.starts_with("Shares controller with audio/hub/storage"));
        assert_eq!(g.score, 88);

        // Contention on the other bus of the same controller counts too.
        let disk = dev("2-1", DevClass::Storage, 5000.0, "on", None);
        let g = grade_bus(480.0, std::slice::from_ref(&mouse), &[&disk]);
        assert_eq!(g.verdict, Verdict::SharedBus);

        let hubbed = dev("1-5.2", DevClass::HidMouse, 480.0, "on", Some(1));
        assert_eq!(grade_bus(480.0, &[hubbed], &[]).verdict, Verdict::Bottleneck);
        let slow = dev("1-2", DevClass::HidMouse, 12.0, "on", Some(1));
        let g = grade_bus(480.0, &[slow], &[]);
        assert_eq!(g.verdict, Verdict::Bottleneck);
        assert!(g.reasons[0].contains("caps polling at 1000 Hz"));
        let sleepy = dev("1-2", DevClass::HidMouse, 480.0, "auto", Some(1));
        assert_eq!(grade_bus(480.0, &[sleepy], &[]).verdict, Verdict::Bottleneck);
        // A slow root bus (companion controller) is a bottleneck for anything on it.
        let kb = dev("5-1", DevClass::HidKeyboard, 12.0, "on", Some(8));
        assert_eq!(grade_bus(12.0, &[kb], &[]).verdict, Verdict::Bottleneck);
        // Autosuspend on a keyboard is not a gaming bottleneck.
        let kb_auto = dev("3-2", DevClass::HidKeyboard, 12.0, "auto", Some(8));
        assert_eq!(grade_bus(480.0, &[kb_auto], &[]).verdict, Verdict::CleanDirect);

        let g = grade_bus(10000.0, &[], &[]);
        assert_eq!((g.verdict, g.score), (Verdict::Empty, 100));
        let g = grade_bus(10000.0, &[], &[&audio]);
        assert_eq!((g.verdict, g.score), (Verdict::Empty, 80));
        assert!(g.advice.contains("busy devices"), "{}", g.advice);
        assert!(grade_bus(480.0, &[mouse, audio, disk.clone(), disk], &[]).score < 100);
    }

    #[test]
    fn tip_points_at_the_cleanest_other_controller() {
        let mouse = dev("1-4", DevClass::HidMouse, 480.0, "on", Some(1));
        let hub = dev("1-5", DevClass::Hub, 480.0, "auto", None);
        let buses = vec![
            bus(1, "0000:02:00.0", ControllerClass::Chipset, 480.0, vec![mouse, hub]),
            bus(2, "0000:02:00.0", ControllerClass::Chipset, 10000.0, vec![]),
            bus(4, "0000:2d:00.3", ControllerClass::CpuDirect, 10000.0, vec![]),
            bus(3, "0000:2d:00.3", ControllerClass::CpuDirect, 480.0, vec![]),
            bus(5, "0000:05:00.0", ControllerClass::PcieXhci, 480.0, vec![]),
        ];
        let t = finish(buses);
        assert_eq!(t.buses.iter().map(|b| b.bus).collect::<Vec<_>>(), vec![1, 2, 3, 4, 5], "sorted by bus");
        assert_eq!(t.buses[0].grade.verdict, Verdict::SharedBus);
        assert_eq!(t.buses[0].sibling_buses, vec![2]);
        assert_eq!(t.buses[1].grade.verdict, Verdict::Empty);
        assert_eq!(t.buses[1].grade.score, 80, "the empty USB 3 bus shares a busy controller");
        let tip = t.tip.clone().expect("a tip");
        assert!(tip.contains("Bus 001") && tip.contains("Bus 003") && tip.contains("CPU-Direct") && tip.contains("8000 Hz"), "{tip}");
        assert_eq!(t.controller_count(), 3);
        assert_eq!(t.active_count(), 1);
        assert_eq!(t.count(Verdict::Empty), 4);

        // Already clean: no tip.
        let clean = finish(vec![
            bus(3, "0000:2d:00.3", ControllerClass::CpuDirect, 480.0, vec![dev("3-4", DevClass::HidMouse, 480.0, "on", Some(1))]),
            bus(1, "0000:02:00.0", ControllerClass::Chipset, 480.0, vec![]),
        ]);
        assert_eq!(clean.tip, None);
        // Nowhere better to go: no tip.
        let stuck = finish(vec![bus(1, "0000:02:00.0", ControllerClass::Chipset, 480.0, vec![
            dev("1-4", DevClass::HidMouse, 480.0, "on", Some(1)),
            dev("1-5", DevClass::Hub, 480.0, "auto", None),
        ])]);
        assert_eq!(stuck.tip, None);
    }

    #[test]
    fn chips_show_port_speed_polling_power_and_hid_access() {
        let mut m = dev("3-4", DevClass::HidMouse, 480.0, "on", Some(1));
        m.hid_access = Some(HidrawAccess::Ready);
        let labels: Vec<String> = device_chips(&m).into_iter().map(|c| c.0).collect();
        assert_eq!(labels, ["HID Mouse/Dongle", "Port 3-4 · Direct", "480 Mbps", "8000 Hz capable", "Always Awake", "WebHID Ready"]);
        let mut k = dev("1-5.1", DevClass::HidKeyboard, 12.0, "auto", Some(2));
        k.hid_access = Some(HidrawAccess::Denied);
        let labels: Vec<String> = device_chips(&k).into_iter().map(|c| c.0).collect();
        assert_eq!(labels, ["HID Keyboard", "Port 1-5.1 · Via Hub", "12 Mbps", "500 Hz", "Autosuspend", "No hidraw uaccess"]);
    }

    // ---- full sysfs scan on a fake tree --------------------------------------------------

    fn tmp(tag: &str) -> PathBuf {
        let p = env::temp_dir().join(format!("nfua-usb-topo-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    fn ep(dir: &Path, name: &str, kind: &str, direction: &str, b: &str) {
        write(&dir.join(name).join("type"), &format!("{kind}\n"));
        write(&dir.join(name).join("direction"), &format!("{direction}\n"));
        write(&dir.join(name).join("bInterval"), &format!("{b}\n"));
    }

    #[test]
    fn scan_reads_a_fake_two_controller_tree() {
        let root = tmp("scan");
        let devs = root.join("sys/bus/usb/devices");
        fs::create_dir_all(&devs).unwrap();
        let pci = root.join("sys/devices/pci0000:00");
        // Chipset xHCI 02:00.0 next to SATA + a bridge; CPU xHCI 2d:00.3 next to SoC functions.
        let chip = pci.join("0000:00:01.2/0000:02:00.0");
        for (f, v) in [("vendor", "0x1022"), ("device", "0x43ee"), ("class", "0x0c0330")] {
            write(&chip.join(f), v);
        }
        write(&pci.join("0000:00:01.2/0000:02:00.1/class"), "0x010601");
        write(&pci.join("0000:00:01.2/0000:02:00.2/class"), "0x060400");
        fs::create_dir_all(chip.join("msi_irqs/39")).unwrap();
        let cpu = pci.join("0000:00:08.1/0000:2d:00.3");
        for (f, v) in [("vendor", "0x1022"), ("device", "0x149c"), ("class", "0x0c0330")] {
            write(&cpu.join(f), v);
        }
        write(&pci.join("0000:00:08.1/0000:2d:00.0/class"), "0x130000");
        write(&pci.join("0000:00:08.1/0000:2d:00.4/class"), "0x040300");
        for (n, parent, speed) in [(1, &chip, "480"), (2, &chip, "10000"), (3, &cpu, "480"), (4, &cpu, "10000")] {
            let hub = parent.join(format!("usb{n}"));
            write(&hub.join("busnum"), &format!("{n}\n"));
            write(&hub.join("speed"), &format!("{speed}\n"));
            write(&hub.join("idVendor"), "1d6b\n");
            std::os::unix::fs::symlink(&hub, devs.join(format!("usb{n}"))).unwrap();
        }
        write(&root.join("proc/interrupts"), INTERRUPTS);
        write(&root.join("proc/irq/39/smp_affinity_list"), "0-15\n");
        write(&root.join("proc/irq/48/effective_affinity_list"), "11\n");
        write(&root.join("proc/irq/48/smp_affinity_list"), "0-15\n");

        // Bus 1: a hub at 1-5 with an audio device + HID behind it.
        let d = devs.join("1-5");
        for (f, v) in [("idVendor", "aaaa"), ("idProduct", "0001"), ("speed", "480"), ("bDeviceClass", "09"), ("product", "Test Hub"), ("power/control", "auto")] {
            write(&d.join(f), v);
        }
        write(&d.join("1-5:1.0/bInterfaceClass"), "09");
        let a = devs.join("1-5.1");
        for (f, v) in [("idVendor", "bbbb"), ("idProduct", "0002"), ("speed", "12"), ("bDeviceClass", "00"), ("product", "Test Audio"), ("power/control", "on")] {
            write(&a.join(f), v);
        }
        write(&a.join("1-5.1:1.0/bInterfaceClass"), "01");
        write(&a.join("1-5.1:1.3/bInterfaceClass"), "03");
        write(&a.join("1-5.1:1.3/bInterfaceProtocol"), "00");
        ep(&a.join("1-5.1:1.3"), "ep_87", "Interrupt", "in", "02");
        // Bus 3: a lone high-rate receiver, mouse + keyboard interfaces, both 8 kHz.
        let r = devs.join("3-4");
        for (f, v) in [("idVendor", "cccc"), ("idProduct", "0003"), ("speed", "480"), ("bDeviceClass", "00"), ("manufacturer", "Test"), ("product", "Test Receiver"), ("power/control", "on")] {
            write(&r.join(f), v);
        }
        for (i, proto) in [("3-4:1.0", "02"), ("3-4:1.1", "01")] {
            write(&r.join(i).join("bInterfaceClass"), "03");
            write(&r.join(i).join("bInterfaceProtocol"), proto);
        }
        ep(&r.join("3-4:1.0"), "ep_81", "Interrupt", "in", "01");
        ep(&r.join("3-4:1.0"), "ep_02", "Interrupt", "out", "01");
        ep(&r.join("3-4:1.1"), "ep_82", "Interrupt", "in", "04");
        write(&r.join("3-4:1.0/0003:CCCC:0003.0001/hidraw/hidraw0/dev"), "240:0");
        write(&root.join("dev/hidraw0"), "");
        // Interfaces and root-hub interfaces are not devices.
        write(&devs.join("1-0:1.0/bInterfaceClass"), "09");

        let t = scan(&root);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(t.buses.len(), 4);
        let b1 = &t.buses[0];
        assert_eq!((b1.bus, b1.class, b1.kind()), (1, ControllerClass::Chipset, "xHCI"));
        assert_eq!(b1.header(), "Bus 001 · Chipset xHCI · 480 Mbps");
        assert_eq!(b1.irq, Some(IrqInfo { irq: 39, total: 300, cpus: "0-15".into() }), "smp_affinity_list fallback");
        assert_eq!(b1.devices.iter().map(|d| d.sysname.as_str()).collect::<Vec<_>>(), ["1-5", "1-5.1"]);
        assert_eq!(b1.devices[0].class, DevClass::Hub);
        let audio = &b1.devices[1];
        assert_eq!((audio.class, audio.depth, audio.b_interval, audio.poll_hz()), (DevClass::Audio, 1, Some(2), Some(500)));
        assert_eq!(b1.grade.verdict, Verdict::SharedBus);

        let b3 = &t.buses[2];
        assert_eq!(b3.class, ControllerClass::CpuDirect);
        assert_eq!(b3.header(), "Bus 003 · CPU-Direct xHCI · 480 Mbps");
        assert_eq!(b3.irq_label(), "IRQ 48 (CPU 11)");
        assert_eq!(b3.sibling_buses, vec![4]);
        let rx = &b3.devices[0];
        assert_eq!(rx.name(), "Test Receiver");
        assert_eq!((rx.class, rx.depth, rx.b_interval, rx.poll_hz()), (DevClass::HidMouse, 0, Some(1), Some(8000)));
        assert_eq!(rx.hidraw, vec!["hidraw0".to_string()]);
        assert_eq!(rx.hid_access, Some(HidrawAccess::Ready));
        assert_eq!(b3.grade.verdict, Verdict::CleanDirect);
        assert_eq!(t.buses[3].header(), "Bus 004 · CPU-Direct xHCI · 10 Gbps");
        assert_eq!(t.controller_count(), 2);
        assert_eq!(t.tip, None, "the receiver is already on the clean CPU-Direct controller");
    }

    #[test]
    fn scan_of_an_empty_root_is_empty() {
        let root = tmp("empty");
        let t = scan(&root);
        let _ = fs::remove_dir_all(&root);
        assert!(t.buses.is_empty() && t.tip.is_none());
        assert_eq!(t.device_count(), 0);
    }
}
