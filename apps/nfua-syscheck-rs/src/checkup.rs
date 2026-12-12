//! 1-Click Full PC Checkup: seven end-to-end checks run one after another, folded into one
//! "What's good · What's off · Where to look" scorecard.
//!
//! Everything here is read-only except the short stress burns, which reuse `stress.rs` with its
//! thermal cutoffs and sandbox caps. The run is cancelled through one shared `AtomicBool`.

use crate::stress::{self, StressConfig, StressHandle, StressKind, StressSnapshot};
use crate::{audio_net, eac, gpu_display, safety, storage_mem, sysroot};
use serde::Serialize;
use std::ffi::CString;
use std::net::{SocketAddr, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const STEP_COUNT: usize = 7;
/// Package / GPU temperature that turns a burn result amber.
pub const WARN_TEMP_C: f32 = 88.0;
/// Burn length per stress step.
pub const NORMAL_SECS: u64 = 10;
pub const QUICK_SECS: u64 = 3;
/// Agent / test / read-only sessions never burn longer than this.
pub const SANDBOX_SECS: u64 = 3;

// ---------------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl Status {
    /// Pill text on the scorecard.
    pub fn pill(self) -> &'static str {
        match self {
            Status::Pass => "PASS",
            Status::Warn => "WARN",
            Status::Fail => "ISSUE",
            Status::Skip => "SKIP",
        }
    }

    /// Issues first, then warnings, then passes, then skipped checks.
    pub fn sort_rank(self) -> u8 {
        match self {
            Status::Fail => 0,
            Status::Warn => 1,
            Status::Pass => 2,
            Status::Skip => 3,
        }
    }

    fn worst(self, other: Status) -> Status {
        let r = |s: Status| match s {
            Status::Fail => 3,
            Status::Warn => 2,
            Status::Pass => 1,
            Status::Skip => 0,
        };
        if r(other) > r(self) {
            other
        } else {
            self
        }
    }
}

/// Where the `Open →` button of a row leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Jump {
    /// Launch `nfua-settings` with these arguments.
    Settings(&'static [&'static str]),
    /// Switch System Check to this tab.
    Tab(usize),
}

impl Jump {
    pub fn describe(self) -> String {
        match self {
            Jump::Settings(args) => format!("nfua-settings {}", args.join(" ")),
            Jump::Tab(t) if t == crate::STRESS_TAB => "System Check › Stress & Stability".into(),
            Jump::Tab(t) if t == crate::EAC_TAB => "System Check › Anti-Cheat Readiness".into(),
            Jump::Tab(2) => "System Check › Audio & Network".into(),
            Jump::Tab(t) => format!("System Check › tab {t}"),
        }
    }
}

pub const DISPLAY_ARGS: &[&str] = &["--page", "advanced-display"];
pub const USB_ARGS: &[&str] = &["--page", "usb"];
pub const MOUSE_ARGS: &[&str] = &["--mouse-properties", "--tab", "esports"];
pub const STORAGE_ARGS: &[&str] = &["--page", "storage"];
const NET_TAB: usize = 2;

#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
    pub step: usize,
    pub id: &'static str,
    pub title: &'static str,
    pub status: Status,
    /// Short live metrics line.
    pub metrics: String,
    /// One line "where to look / fix"; empty on PASS.
    pub advice: String,
    /// Human description of the jump target.
    pub open: String,
    pub elapsed_ms: u64,
    #[serde(skip)]
    pub jump: Jump,
}

/// What a step found, before the orchestrator stamps step number and timing on it.
#[derive(Debug, Clone, PartialEq)]
pub struct Finding {
    pub status: Status,
    pub metrics: String,
    pub advice: String,
    pub jump: Jump,
}

impl Finding {
    pub fn new(status: Status, metrics: impl Into<String>, advice: impl Into<String>, jump: Jump) -> Self {
        let advice = if status == Status::Pass { String::new() } else { advice.into() };
        Self {
            status,
            metrics: metrics.into(),
            advice,
            jump,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CheckupOptions {
    pub quick: bool,
    /// Agent / test harness / read-only session: short burns, no GPU load.
    pub sandbox: bool,
    /// Exact burn length (unit tests).
    #[doc(hidden)]
    pub burn_override: Option<Duration>,
}

impl CheckupOptions {
    pub fn new(quick: bool) -> Self {
        Self {
            quick,
            sandbox: safety::gate(false).is_some(),
            burn_override: None,
        }
    }

    pub fn burn(&self) -> Duration {
        if let Some(d) = self.burn_override {
            return d;
        }
        let s = if self.quick { QUICK_SECS } else { NORMAL_SECS };
        Duration::from_secs(if self.sandbox { s.min(SANDBOX_SECS) } else { s })
    }
}

/// Progress events, in order: `Step`, any number of `Live`, then `Done` — per step.
#[derive(Debug, Clone)]
pub enum Event {
    Step { index: usize },
    Live { index: usize, detail: String, frac: f32 },
    Done(CheckResult),
}

pub struct StepCtx<'a> {
    pub index: usize,
    pub opts: &'a CheckupOptions,
    pub cancel: &'a AtomicBool,
    pub emit: &'a dyn Fn(Event),
}

impl StepCtx<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn live(&self, detail: String, frac: f32) {
        (self.emit)(Event::Live {
            index: self.index,
            detail,
            frac: frac.clamp(0.0, 1.0),
        });
    }
}

pub type StepFn = fn(&StepCtx) -> Finding;

pub struct StepDef {
    pub id: &'static str,
    pub title: &'static str,
    pub run: StepFn,
    /// Where `Open →` goes when the step was skipped or stopped.
    pub default_jump: Jump,
}

pub const STEPS: [StepDef; STEP_COUNT] = [
    StepDef { id: "display", title: "Monitor & Cable Link", run: step_display, default_jump: Jump::Settings(DISPLAY_ARGS) },
    StepDef { id: "usb", title: "USB Ports & Polling Cleanliness", run: step_usb, default_jump: Jump::Settings(USB_ARGS) },
    StepDef { id: "mouse", title: "Mouse 1:1 Flatness", run: step_mouse, default_jump: Jump::Settings(MOUSE_ARGS) },
    StepDef { id: "cpu", title: "CPU Stability Burn", run: step_cpu, default_jump: Jump::Tab(crate::STRESS_TAB) },
    StepDef { id: "ram", title: "RAM Bit-Flip Check", run: step_ram, default_jump: Jump::Tab(crate::STRESS_TAB) },
    StepDef { id: "gpu", title: "GPU Thermal & Shader Stress", run: step_gpu, default_jump: Jump::Tab(crate::STRESS_TAB) },
    StepDef { id: "storage_net_ac", title: "Storage SMART, Network Jitter & Anti-Cheat", run: step_storage_net_ac, default_jump: Jump::Settings(STORAGE_ARGS) },
];

/// `Step 4/7: CPU Stability Burn...`
pub fn step_label(index: usize) -> String {
    let title = STEPS.get(index).map_or("", |s| s.title);
    format!("Step {}/{}: {title}...", index + 1, STEP_COUNT)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Overall {
    AllClear,
    Attention,
    Critical,
    Stopped,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub overall: Overall,
    pub headline: String,
    pub passed: usize,
    pub warnings: usize,
    pub issues: usize,
    pub skipped: usize,
    pub cancelled: bool,
    pub quick: bool,
    pub sandbox: bool,
    pub elapsed_s: f64,
    /// Scorecard order: issues, warnings, passes, skipped.
    pub results: Vec<CheckResult>,
}

/// Overall verdict and banner text.
pub fn verdict(results: &[CheckResult], cancelled: bool) -> (Overall, String) {
    let n = |s: Status| results.iter().filter(|r| r.status == s).count();
    let (fail, warn, pass, skip) = (n(Status::Fail), n(Status::Warn), n(Status::Pass), n(Status::Skip));
    let plural = |k: usize| if k == 1 { "" } else { "S" };
    if fail > 0 {
        (Overall::Critical, format!("{fail} CRITICAL ISSUE{} FOUND — FIX RECOMMENDED", plural(fail)))
    } else if warn > 0 {
        (Overall::Attention, format!("{warn} ITEM{} NEED{} ATTENTION — SEE WHERE TO LOOK BELOW", plural(warn), if warn == 1 { "S" } else { "" }))
    } else if cancelled {
        (Overall::Stopped, format!("CHECKUP STOPPED — {}/{} STEPS RUN", results.len() - skip, STEP_COUNT))
    } else if skip > 0 {
        (Overall::AllClear, format!("ALL CLEAR — PC IS ESPORT READY ({pass}/{STEP_COUNT} Passed · {skip} Skipped)"))
    } else {
        (Overall::AllClear, format!("ALL CLEAR — PC IS ESPORT READY ({pass}/{STEP_COUNT} Passed)"))
    }
}

/// Stable sort: FAIL, WARN, PASS, SKIP; step order within each group.
pub fn scorecard_order(results: &mut [CheckResult]) {
    results.sort_by_key(|r| (r.status.sort_rank(), r.step));
}

pub fn build_report(mut results: Vec<CheckResult>, cancelled: bool, opts: &CheckupOptions, elapsed: Duration) -> Report {
    let (overall, headline) = verdict(&results, cancelled);
    scorecard_order(&mut results);
    let n = |s: Status| results.iter().filter(|r| r.status == s).count();
    Report {
        overall,
        headline,
        passed: n(Status::Pass),
        warnings: n(Status::Warn),
        issues: n(Status::Fail),
        skipped: n(Status::Skip),
        cancelled,
        quick: opts.quick,
        sandbox: opts.sandbox,
        elapsed_s: elapsed.as_secs_f64(),
        results,
    }
}

/// Run every step with the given step functions (tests inject fakes).
pub fn run_steps(steps: &[(&'static str, &'static str, StepFn, Jump)], opts: &CheckupOptions, cancel: &AtomicBool, emit: &dyn Fn(Event)) -> Report {
    let t0 = Instant::now();
    let mut results = Vec::with_capacity(steps.len());
    let mut cancelled = false;
    for (index, &(id, title, run, default_jump)) in steps.iter().enumerate() {
        let started = Instant::now();
        let finding = if cancelled || cancel.load(Ordering::Relaxed) {
            cancelled = true;
            Finding::new(Status::Skip, "Not run — checkup stopped", "", default_jump)
        } else {
            emit(Event::Step { index });
            let ctx = StepCtx { index, opts, cancel, emit };
            let f = run(&ctx);
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
            }
            f
        };
        let res = CheckResult {
            step: index + 1,
            id,
            title,
            status: finding.status,
            metrics: finding.metrics,
            advice: finding.advice,
            open: finding.jump.describe(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            jump: finding.jump,
        };
        emit(Event::Done(res.clone()));
        results.push(res);
    }
    build_report(results, cancelled, opts, t0.elapsed())
}

/// Run the real seven checks.
pub fn run(opts: &CheckupOptions, cancel: &AtomicBool, emit: &dyn Fn(Event)) -> Report {
    let steps: Vec<(&'static str, &'static str, StepFn, Jump)> =
        STEPS.iter().map(|s| (s.id, s.title, s.run, s.default_jump)).collect();
    run_steps(&steps, opts, cancel, emit)
}

pub fn text_lines(r: &Report) -> Vec<String> {
    let mut out = vec![
        format!("Full PC Checkup{}", if r.quick { " (quick)" } else { "" }),
        r.headline.clone(),
        format!(
            "{} passed · {} warning(s) · {} issue(s) · {} skipped · {:.1} s{}",
            r.passed,
            r.warnings,
            r.issues,
            r.skipped,
            r.elapsed_s,
            if r.sandbox { " · sandbox caps" } else { "" }
        ),
        String::new(),
    ];
    for c in &r.results {
        out.push(format!("[{:<5}] {}/{} {} — {}", c.status.pill(), c.step, STEP_COUNT, c.title, c.metrics));
        if !c.advice.is_empty() {
            out.push(format!("        Where to look: {} → {}", c.advice, c.open));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 1. Monitor & cable link
// ---------------------------------------------------------------------------

/// One connected output as the check sees it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MonitorFacts {
    pub connector: String,
    pub monitor: String,
    pub mode: String,
    pub hz: Option<f64>,
    pub max_hz: Option<f64>,
    pub link: String,
    pub dsc: String,
    pub link_errors: u32,
}

pub fn eval_display(monitors: &[MonitorFacts], hardware_gpu: bool) -> Finding {
    let jump = Jump::Settings(DISPLAY_ARGS);
    if !hardware_gpu {
        return Finding::new(
            Status::Fail,
            "No hardware GPU driver · software rendering",
            "Desktop and games render on the CPU: install / repair the GPU driver.",
            jump,
        );
    }
    if monitors.is_empty() {
        return Finding::new(Status::Skip, "No connected display link found", "No monitor reported over DRM / RandR.", jump);
    }
    let mut status = Status::Pass;
    let mut advice = Vec::new();
    let mut parts = Vec::new();
    for m in monitors {
        let hz = match (m.hz, m.max_hz) {
            (Some(h), Some(mx)) => format!("{h:.0} Hz (max {mx:.0})"),
            (Some(h), None) => format!("{h:.0} Hz"),
            _ => "Hz unknown".into(),
        };
        let mut p = format!("{} · {hz}", m.connector);
        if !m.link.is_empty() && m.link != "Active link" {
            p.push_str(&format!(" · {}", m.link));
        }
        if !m.dsc.is_empty() && m.dsc != "Unknown" {
            p.push_str(&format!(" · {}", m.dsc));
        }
        parts.push(p);
        if let (Some(h), Some(mx)) = (m.hz, m.max_hz) {
            if mx - h > 1.0 {
                status = status.worst(Status::Warn);
                advice.push(format!("{} runs at {h:.0} Hz but supports {mx:.0} Hz: raise the refresh rate", m.connector));
            }
        }
        if m.link_errors > 0 {
            status = status.worst(Status::Warn);
            advice.push(format!("{} logged {} link errors: reseat or replace the cable", m.connector, m.link_errors));
        }
    }
    Finding::new(status, parts.join("  |  "), advice.join("; "), jump)
}

fn step_display(_ctx: &StepCtx) -> Finding {
    let cards = gpu_display::drm_cards();
    let hardware = cards.iter().any(|c| c.real_gpu);
    let links = gpu_display::display_links();
    let monitors: Vec<MonitorFacts> = links
        .connectors
        .iter()
        .filter(|c| c.enabled)
        .map(|c| {
            let d = links
                .displays
                .get(&c.connector)
                .or_else(|| links.displays.get(&c.connector.replace("HDMI-A-", "HDMI-")));
            MonitorFacts {
                connector: c.connector.clone(),
                monitor: c.monitor.clone(),
                mode: c.mode.clone(),
                hz: d.and_then(|d| d.refresh),
                max_hz: d.and_then(|d| d.max_refresh),
                link: c.link.clone(),
                dsc: c.dsc_state.clone(),
                link_errors: c.ced_errors.unwrap_or(0),
            }
        })
        .collect();
    // Outputs RandR knows but DRM sysfs does not (some proprietary drivers).
    let mut monitors = monitors;
    if monitors.is_empty() {
        for d in links.displays.values().filter(|d| d.width > 0) {
            monitors.push(MonitorFacts {
                connector: d.name.clone(),
                monitor: d.name.clone(),
                mode: format!("{}x{}", d.width, d.height),
                hz: d.refresh,
                max_hz: d.max_refresh,
                ..Default::default()
            });
        }
    }
    eval_display(&monitors, hardware)
}

// ---------------------------------------------------------------------------
// 2. USB ports & polling cleanliness
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbClass {
    Pointer,
    Hid,
    /// Audio, webcam, storage or hub: traffic that competes with a mouse.
    Busy,
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsbDev {
    pub name: String,
    pub bus: u32,
    /// Hubs between the root port and the device.
    pub depth: usize,
    pub speed_mbps: f64,
    pub class: UsbClass,
    pub power_control: String,
    pub b_interval: Option<u8>,
    pub hidraw_total: usize,
    pub hidraw_ok: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsbBusFacts {
    pub bus: u32,
    pub speed_mbps: f64,
    /// Host controller key (PCI address); an xHCI's USB 2 + USB 3 buses share it.
    pub controller: String,
    pub placement: &'static str,
    pub devices: Vec<UsbDev>,
}

/// Highest report rate of an interrupt endpoint (see the USB spec's frame / micro-frame rules).
pub fn poll_hz(speed_mbps: f64, b_interval: u8) -> u32 {
    if speed_mbps >= 480.0 {
        let exp = u32::from(b_interval.clamp(1, 16)) - 1;
        (8000u32 >> exp.min(13)).max(1)
    } else {
        1000 / u32::from(b_interval.max(1))
    }
}

pub fn speed_label(mbps: f64) -> String {
    if mbps <= 0.0 {
        "? Mbps".into()
    } else if mbps >= 1000.0 {
        format!("{} Gbps", (mbps / 1000.0).round() as u64)
    } else if (mbps - mbps.round()).abs() < 0.05 {
        format!("{} Mbps", mbps.round() as u64)
    } else {
        format!("{mbps:.1} Mbps")
    }
}

pub fn eval_usb(buses: &[UsbBusFacts]) -> Finding {
    let jump = Jump::Settings(USB_ARGS);
    let ctrl_busy = |key: &str| {
        buses
            .iter()
            .filter(|b| b.controller == key)
            .flat_map(|b| b.devices.iter())
            .any(|d| d.class == UsbClass::Busy)
    };
    let ctrl_has_pointer = |key: &str| {
        buses
            .iter()
            .filter(|b| b.controller == key)
            .flat_map(|b| b.devices.iter())
            .any(|d| d.class == UsbClass::Pointer)
    };
    let pointers: Vec<(&UsbBusFacts, &UsbDev)> = buses
        .iter()
        .flat_map(|b| b.devices.iter().filter(|d| d.class == UsbClass::Pointer).map(move |d| (b, d)))
        .collect();
    if pointers.is_empty() {
        return Finding::new(Status::Skip, "No USB mouse or receiver found", "Plug in a USB mouse / receiver to grade its port.", jump);
    }
    let mut status = Status::Pass;
    let mut advice = Vec::new();
    let mut parts = Vec::new();
    for (b, m) in &pointers {
        let rate = m.b_interval.map(|bi| poll_hz(m.speed_mbps, bi));
        let awake = if m.power_control == "auto" { "Autosuspend On" } else { "Always Awake" };
        let mut p = format!("Bus {:03} {} · {}", b.bus, b.placement, speed_label(m.speed_mbps));
        if let Some(r) = rate {
            p.push_str(&format!(" · {r} Hz capable"));
        }
        p.push_str(&format!(" · {awake}"));
        if m.depth > 0 {
            p.push_str(" · via hub");
        }
        parts.push(p);
        let mut warn = |s: String| {
            status = status.worst(Status::Warn);
            advice.push(s);
        };
        if m.depth > 0 {
            warn(format!("{} sits behind a hub: plug it straight into a rear root port", m.name));
        }
        if m.speed_mbps > 0.0 && m.speed_mbps <= 12.0 {
            warn(format!("{} is capped at {} (1000 Hz max)", m.name, speed_label(m.speed_mbps)));
        }
        if m.power_control == "auto" {
            warn(format!("{} has USB autosuspend on: set it Always Awake", m.name));
        }
        if m.hidraw_total == 0 || m.hidraw_ok < m.hidraw_total {
            warn(format!("{} has no raw HID (hidraw) access for its config tools", m.name));
        }
        if ctrl_busy(&b.controller) {
            let cleaner = buses.iter().find(|o| {
                o.controller != b.controller && o.speed_mbps >= 480.0 && !ctrl_busy(&o.controller) && !ctrl_has_pointer(&o.controller)
            });
            if let Some(c) = cleaner {
                warn(format!(
                    "{} shares its controller with audio / webcam / hub traffic: move it to Bus {:03} ({})",
                    m.name, c.bus, c.placement
                ));
            }
        }
    }
    Finding::new(status, parts.join("  |  "), advice.join("; "), jump)
}

fn read_trim(abs: &str) -> String {
    sysroot::read_text(abs).unwrap_or_default()
}

fn rw_access(abs: &str) -> bool {
    let p = sysroot::path(abs);
    let Ok(c) = CString::new(p.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: plain access(2) on a NUL-terminated path.
    unsafe { libc::access(c.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
}

fn rel_has_xy(rel_hex: &str) -> bool {
    rel_hex
        .split_whitespace()
        .last()
        .and_then(|w| u64::from_str_radix(w, 16).ok())
        .is_some_and(|v| v & 3 == 3)
}

fn is_bdf(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 12 && b[4] == b':' && b[7] == b':' && b[10] == b'.'
}

/// Controller placement from the PCI path (same heuristic as the Settings USB page, compact).
fn placement(canon: &str, vendor: u16, siblings_hint_chipset: bool) -> &'static str {
    let hops = canon.split('/').filter(|s| is_bdf(s)).count();
    if hops == 0 {
        "Integrated"
    } else if ![0x1022u16, 0x8086].contains(&vendor) {
        "PCIe xHCI"
    } else if hops == 1 {
        let slot = canon.split('/').rfind(|s| is_bdf(s)).and_then(|b| u8::from_str_radix(&b[8..10], 16).ok());
        if slot == Some(0x0d) {
            "CPU-Direct"
        } else {
            "Chipset"
        }
    } else if hops >= 3 || siblings_hint_chipset {
        "Chipset"
    } else {
        "CPU-Direct"
    }
}

pub fn scan_usb() -> Vec<UsbBusFacts> {
    let base = "/sys/bus/usb/devices";
    let entries = sysroot::listdir(base);
    let mut buses = Vec::new();
    for name in &entries {
        let Some(num) = name.strip_prefix("usb").and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        let canon = sysroot::realpath_under_sysroot(&format!("{base}/{name}"));
        let parent = canon.rsplit_once('/').map(|(p, _)| p.to_string()).unwrap_or_default();
        let pci = parent.rsplit('/').next().unwrap_or("").to_string();
        let (controller, place) = if is_bdf(&pci) {
            let vendor = u16::from_str_radix(read_trim(&format!("{parent}/vendor")).trim_start_matches("0x"), 16).unwrap_or(0);
            let grand = parent.rsplit_once('/').map(|(g, _)| g.to_string()).unwrap_or_default();
            let hint = sysroot::listdir(&grand).iter().filter(|n| is_bdf(n) && **n != pci && n[..8] == pci[..8]).any(|n| {
                let c = u32::from_str_radix(read_trim(&format!("{grand}/{n}/class")).trim_start_matches("0x"), 16).unwrap_or(0);
                c >> 8 == 0x0604 || c >> 16 == 0x01
            });
            (pci.clone(), placement(&canon, vendor, hint))
        } else {
            (format!("bus{num}"), "Integrated")
        };
        buses.push(UsbBusFacts {
            bus: read_trim(&format!("{base}/{name}/busnum")).parse().unwrap_or(num),
            speed_mbps: read_trim(&format!("{base}/{name}/speed")).parse().unwrap_or(0.0),
            controller,
            placement: place,
            devices: Vec::new(),
        });
    }
    for name in &entries {
        if name.contains(':') || name.starts_with("usb") {
            continue;
        }
        let dir = format!("{base}/{name}");
        if !sysroot::exists(&format!("{dir}/idVendor")) {
            continue;
        }
        let Some((bus_s, ports)) = name.split_once('-') else {
            continue;
        };
        let Ok(bus) = bus_s.parse::<u32>() else {
            continue;
        };
        let depth = ports.split('.').count().saturating_sub(1);
        let prefix = format!("{name}:");
        let mut pointer = false;
        let mut hid = false;
        let mut busy = read_trim(&format!("{dir}/bDeviceClass")).eq_ignore_ascii_case("09");
        let mut b_interval: Option<u8> = None;
        let mut hidraw = Vec::new();
        for intf in sysroot::listdir(&dir).into_iter().filter(|n| n.starts_with(&prefix)) {
            let ip = format!("{dir}/{intf}");
            let class = read_trim(&format!("{ip}/bInterfaceClass")).to_ascii_lowercase();
            if matches!(class.as_str(), "01" | "0e" | "08" | "09") {
                busy = true;
            }
            if class != "03" {
                continue;
            }
            hid = true;
            if read_trim(&format!("{ip}/bInterfaceProtocol")) == "02" {
                pointer = true;
            }
            for sub in sysroot::listdir(&ip) {
                for inp in sysroot::listdir(&format!("{ip}/{sub}/input")) {
                    if rel_has_xy(&read_trim(&format!("{ip}/{sub}/input/{inp}/capabilities/rel"))) {
                        pointer = true;
                    }
                }
                for node in sysroot::listdir(&format!("{ip}/{sub}/hidraw")) {
                    if node.starts_with("hidraw") {
                        hidraw.push(node);
                    }
                }
                if sub.starts_with("ep_")
                    && read_trim(&format!("{ip}/{sub}/type")).eq_ignore_ascii_case("interrupt")
                    && read_trim(&format!("{ip}/{sub}/direction")).eq_ignore_ascii_case("in")
                {
                    let raw = read_trim(&format!("{ip}/{sub}/bInterval"));
                    if let Some(v) = u8::from_str_radix(raw.trim(), 16).ok().or_else(|| raw.parse().ok()) {
                        b_interval = Some(b_interval.map_or(v, |c: u8| c.min(v)));
                    }
                }
            }
        }
        let class = if busy {
            UsbClass::Busy
        } else if pointer {
            UsbClass::Pointer
        } else if hid {
            UsbClass::Hid
        } else {
            UsbClass::Other
        };
        let product = read_trim(&format!("{dir}/product"));
        let name_s = if product.is_empty() {
            format!("{}:{}", read_trim(&format!("{dir}/idVendor")), read_trim(&format!("{dir}/idProduct")))
        } else {
            product
        };
        let hidraw_ok = hidraw.iter().filter(|n| rw_access(&format!("/dev/{n}"))).count();
        let dev = UsbDev {
            name: name_s,
            bus,
            depth,
            speed_mbps: read_trim(&format!("{dir}/speed")).parse().unwrap_or(0.0),
            class,
            power_control: read_trim(&format!("{dir}/power/control")),
            b_interval,
            hidraw_total: hidraw.len(),
            hidraw_ok,
        };
        if let Some(b) = buses.iter_mut().find(|b| b.bus == bus) {
            b.devices.push(dev);
        }
    }
    buses.sort_by_key(|b| b.bus);
    buses
}

fn step_usb(_ctx: &StepCtx) -> Finding {
    eval_usb(&scan_usb())
}

// ---------------------------------------------------------------------------
// 3. Mouse 1:1 flatness
// ---------------------------------------------------------------------------

/// Slave pointer devices from `xinput list`: `(id, name)`. Virtual / key-only devices are left out.
pub fn parse_xinput_pointers(text: &str) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        if !line.contains("slave  pointer") {
            continue;
        }
        let Some((left, right)) = line.split_once("id=") else {
            continue;
        };
        let Some(id) = right.split_whitespace().next().and_then(|t| t.parse::<u32>().ok()) else {
            continue;
        };
        let name = left
            .trim_matches(|c: char| c.is_whitespace() || !c.is_ascii())
            .trim()
            .to_string();
        let low = name.to_ascii_lowercase();
        if ["xtest", "virtual core", "consumer control", "system control", "power button", "keyboard"]
            .iter()
            .any(|k| low.contains(k))
        {
            continue;
        }
        out.push((id, name));
    }
    out
}

/// `(accel profile flat?, accel speed)` from `xinput list-props`; `None` when the device has no
/// libinput acceleration (not a relative pointer).
pub fn parse_accel_props(text: &str) -> Option<(bool, f64)> {
    let val = |key: &str| {
        text.lines()
            .find(|l| l.trim_start().starts_with(key) && !l.contains("Default"))
            .and_then(|l| l.rsplit_once(':'))
            .map(|(_, v)| v.trim().to_string())
    };
    let profile = val("libinput Accel Profile Enabled (")?;
    let speed: f64 = val("libinput Accel Speed (")?.parse().ok()?;
    let nums: Vec<i64> = profile
        .replace(',', " ")
        .split_whitespace()
        .filter_map(|t| t.parse::<f64>().ok().map(|f| f.round() as i64))
        .collect();
    let flat = nums.len() >= 2 && nums[0] == 0 && nums[1] == 1;
    Some((flat, speed))
}

pub fn eval_mouse(devices: &[(String, bool, f64)]) -> Finding {
    let jump = Jump::Settings(MOUSE_ARGS);
    if devices.is_empty() {
        return Finding::new(Status::Skip, "No libinput pointer found", "No relative pointer reported by the X server.", jump);
    }
    let mut status = Status::Pass;
    let mut advice = Vec::new();
    let mut parts = Vec::new();
    for (name, flat, speed) in devices {
        parts.push(format!("{name} · {} · speed {speed:+.2}", if *flat { "Flat" } else { "Adaptive" }));
        if !*flat {
            status = Status::Warn;
            advice.push(format!("{name} uses adaptive acceleration: switch to Flat"));
        }
        if speed.abs() >= 0.005 {
            status = Status::Warn;
            advice.push(format!("{name} speed is {speed:+.2}: set it to 0.00 for true 1:1"));
        }
    }
    Finding::new(status, parts.join("  |  "), advice.join("; "), jump)
}

fn run_xinput(args: &[&str]) -> Option<String> {
    let out = Command::new("xinput").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn step_mouse(_ctx: &StepCtx) -> Finding {
    let jump = Jump::Settings(MOUSE_ARGS);
    if sysroot::is_mocked() || std::env::var("DISPLAY").unwrap_or_default().is_empty() {
        return Finding::new(Status::Skip, "No X display to query", "Run the checkup inside the desktop session.", jump);
    }
    let Some(list) = run_xinput(&["list"]) else {
        return Finding::new(Status::Skip, "xinput is not available", "Install the xinput tool to read pointer settings.", jump);
    };
    let mut devs = Vec::new();
    for (id, name) in parse_xinput_pointers(&list) {
        if let Some((flat, speed)) = run_xinput(&["list-props", &id.to_string()]).as_deref().and_then(parse_accel_props) {
            if !devs.iter().any(|(n, _, _): &(String, bool, f64)| *n == name) {
                devs.push((name, flat, speed));
            }
        }
    }
    eval_mouse(&devs)
}

// ---------------------------------------------------------------------------
// 4-6. Stress burns
// ---------------------------------------------------------------------------

/// Run one stress burn to its end (or until `cancel`), reporting live progress.
/// Returns the final snapshot and the hottest GPU temperature seen.
fn burn(ctx: &StepCtx, kind: StressKind) -> Result<(StressSnapshot, Option<f32>), String> {
    let mut cfg = StressConfig::new(kind);
    let dur = ctx.opts.burn();
    cfg.duration = Some(dur);
    cfg.ram_pct = 25;
    cfg.sandbox = cfg.sandbox || ctx.opts.sandbox;
    let h = StressHandle::start(cfg, None)?;
    let mut gpu_peak: Option<f32> = None;
    let mut last = Instant::now() - Duration::from_secs(1);
    let total = dur.as_secs_f64().max(0.1);
    while !h.is_finished() {
        if ctx.cancelled() {
            return Ok((h.join("Stopped by user"), gpu_peak));
        }
        if last.elapsed() >= Duration::from_millis(250) {
            last = Instant::now();
            let s = h.snapshot();
            if let Some(t) = s.gpu.as_ref().and_then(|g| g.sensors.as_ref()).and_then(|x| x.temp_c) {
                gpu_peak = Some(gpu_peak.map_or(t, |p| p.max(t)));
            }
            ctx.live(live_text(&s, total), (s.elapsed_s / total) as f32);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let s = h.join("Finished");
    if let Some(t) = s.gpu.as_ref().and_then(|g| g.sensors.as_ref()).and_then(|x| x.temp_c) {
        gpu_peak = Some(gpu_peak.map_or(t, |p| p.max(t)));
    }
    Ok((s, gpu_peak))
}

fn live_text(s: &StressSnapshot, total: f64) -> String {
    let mut t = format!("{:.0} / {:.0} s", s.elapsed_s.min(total), total);
    if let Some(c) = s.cpu_temp_c {
        t.push_str(&format!(" · CPU {c:.0} °C"));
    }
    if let Some(g) = s.gpu.as_ref().and_then(|g| g.sensors.as_ref()).and_then(|x| x.temp_c) {
        t.push_str(&format!(" · GPU {g:.0} °C"));
    }
    if let Some(r) = &s.ram {
        t.push_str(&format!(" · {:.2} GiB · {} pass(es)", r.tested_gib, r.passes));
    }
    t.push_str(&format!(" · {} error(s)", s.errors_total));
    t
}

fn stopped_early(s: &StressSnapshot) -> bool {
    s.stop_reason.as_deref().is_some_and(|r| r.starts_with("Stopped by user"))
}

pub fn eval_cpu(s: &StressSnapshot) -> Finding {
    let jump = Jump::Tab(crate::STRESS_TAB);
    let hw = s.hw_errors_delta.unwrap_or(0);
    let peak = s.cpu_peak_temp_c;
    let metrics = format!(
        "{} threads · {:.0} s · {} checksum error(s) · {} MCE · peak {}{}",
        s.cores.len(),
        s.elapsed_s,
        s.errors_total,
        s.hw_errors_delta.map_or("—".into(), |v| v.to_string()),
        stress::fmt_opt(peak, " °C", 0),
        if s.sandbox { " · sandbox caps" } else { "" }
    );
    if s.errors_total > 0 || hw > 0 {
        return Finding::new(Status::Fail, metrics, "Wrong results under load: back off the CPU overclock / undervolt and retest", jump);
    }
    if s.verdict == "THERMAL STOP" {
        return Finding::new(Status::Fail, metrics, "Thermal cutoff hit: check the cooler mount, paste and fan curve", jump);
    }
    if stopped_early(s) {
        return Finding::new(Status::Skip, metrics, "Stopped before the end", jump);
    }
    if peak.is_some_and(|t| t >= WARN_TEMP_C) {
        return Finding::new(Status::Warn, metrics, format!("CPU reached {:.0} °C (≥ {WARN_TEMP_C:.0} °C): improve cooling", peak.unwrap_or(0.0)), jump);
    }
    Finding::new(Status::Pass, metrics, "", jump)
}

pub fn eval_ram(s: &StressSnapshot) -> Finding {
    let jump = Jump::Tab(crate::STRESS_TAB);
    let r = s.ram.clone().unwrap_or_default();
    let metrics = format!(
        "{:.2} GiB · {} pattern pass(es) · {:.1} GB/s · {} bit flip(s){}",
        r.tested_gib,
        r.passes,
        r.gbps,
        r.bit_errors,
        if s.sandbox { " · sandbox caps" } else { "" }
    );
    if r.bit_errors > 0 || s.errors_total > 0 || s.hw_errors_delta.unwrap_or(0) > 0 {
        return Finding::new(Status::Fail, metrics, "Bit flips found: relax memory timings / the memory overclock profile, then run a long RAM Test", jump);
    }
    if s.verdict == "THERMAL STOP" {
        return Finding::new(Status::Warn, metrics, "Stopped at the CPU thermal cutoff: check cooling", jump);
    }
    if stopped_early(s) {
        return Finding::new(Status::Skip, metrics, "Stopped before the end", jump);
    }
    Finding::new(Status::Pass, metrics, "", jump)
}

pub fn eval_gpu(s: &StressSnapshot, peak: Option<f32>) -> Finding {
    let jump = Jump::Tab(crate::STRESS_TAB);
    let Some(g) = s.gpu.as_ref() else {
        return Finding::new(Status::Skip, "Skipped in sandbox", "GPU load is off in agent / test sessions", jump);
    };
    let metrics = format!(
        "{} · {:.0} fps · peak {}",
        if g.renderer.is_empty() { "renderer unknown".to_string() } else { g.renderer.clone() },
        g.fps,
        stress::fmt_opt(peak, " °C", 0)
    );
    if g.software {
        return Finding::new(Status::Fail, metrics, "Software renderer: games run on the CPU — install / repair the GPU driver", jump);
    }
    if let Some(e) = &g.error {
        return Finding::new(Status::Warn, metrics, format!("GPU burn could not run: {e}"), jump);
    }
    if s.verdict == "THERMAL STOP" {
        return Finding::new(Status::Fail, metrics, "GPU thermal cutoff hit: clean the fans / check the card's cooling", jump);
    }
    if stopped_early(s) {
        return Finding::new(Status::Skip, metrics, "Stopped before the end", jump);
    }
    if peak.is_some_and(|t| t >= WARN_TEMP_C) {
        return Finding::new(Status::Warn, metrics, format!("GPU reached {:.0} °C (≥ {WARN_TEMP_C:.0} °C): improve case airflow", peak.unwrap_or(0.0)), jump);
    }
    Finding::new(Status::Pass, metrics, "", jump)
}

fn burn_error(e: String, jump: Jump) -> Finding {
    Finding::new(Status::Warn, "Could not start", e, jump)
}

fn step_cpu(ctx: &StepCtx) -> Finding {
    match burn(ctx, StressKind::Cpu) {
        Ok((s, _)) => eval_cpu(&s),
        Err(e) => burn_error(e, Jump::Tab(crate::STRESS_TAB)),
    }
}

fn step_ram(ctx: &StepCtx) -> Finding {
    match burn(ctx, StressKind::Ram) {
        Ok((s, _)) => eval_ram(&s),
        Err(e) => burn_error(e, Jump::Tab(crate::STRESS_TAB)),
    }
}

fn step_gpu(ctx: &StepCtx) -> Finding {
    let jump = Jump::Tab(crate::STRESS_TAB);
    if ctx.opts.sandbox || StressConfig::new(StressKind::Gpu).sandbox {
        return Finding::new(Status::Skip, "Skipped in sandbox", "GPU load is off in agent / test sessions", jump);
    }
    match burn(ctx, StressKind::Gpu) {
        Ok((s, peak)) => eval_gpu(&s, peak),
        Err(e) => burn_error(e, jump),
    }
}

// ---------------------------------------------------------------------------
// 7. Storage SMART, network jitter, anti-cheat readiness
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Step7Facts {
    pub drives: usize,
    pub failing_drives: Vec<String>,
    pub storage_issues: Vec<String>,
    pub link_up: bool,
    pub router: bool,
    pub dns: bool,
    /// Average round trip to the router and jitter (mean change between probes), ms.
    pub rtt_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub ac_passed: usize,
    pub ac_total: usize,
}

pub const JITTER_WARN_MS: f64 = 5.0;

pub fn eval_step7(f: &Step7Facts) -> Finding {
    let mut status = Status::Pass;
    let mut advice = Vec::new();
    let mut jump: Option<Jump> = None;
    let mut flag = |s: Status, a: String, j: Jump, st: &mut Status| {
        *st = st.worst(s);
        advice.push(a);
        if jump.is_none() {
            jump = Some(j);
        }
    };
    if !f.failing_drives.is_empty() {
        flag(Status::Fail, format!("SMART reports failing drive(s): {} — back up now", f.failing_drives.join(", ")), Jump::Settings(STORAGE_ARGS), &mut status);
    }
    if let Some(i) = f.storage_issues.first() {
        flag(Status::Warn, i.clone(), Jump::Settings(STORAGE_ARGS), &mut status);
    }
    if !f.link_up {
        flag(Status::Fail, "No active network link".into(), Jump::Tab(NET_TAB), &mut status);
    } else if !f.router {
        flag(Status::Warn, "Link up but no default router".into(), Jump::Tab(NET_TAB), &mut status);
    }
    if f.link_up && !f.dns {
        flag(Status::Warn, "No DNS servers configured".into(), Jump::Tab(NET_TAB), &mut status);
    }
    if let Some(j) = f.jitter_ms.filter(|j| *j >= JITTER_WARN_MS) {
        flag(Status::Warn, format!("Router jitter {j:.1} ms: prefer a wired link or a less busy Wi-Fi channel"), Jump::Tab(NET_TAB), &mut status);
    }
    if f.ac_total > 0 && f.ac_passed < f.ac_total {
        flag(
            Status::Warn,
            format!("Anti-Cheat readiness {}/{}: open the checklist for the missing items", f.ac_passed, f.ac_total),
            Jump::Tab(crate::EAC_TAB),
            &mut status,
        );
    }
    let net = if !f.link_up {
        "Network down".to_string()
    } else {
        match (f.rtt_ms, f.jitter_ms) {
            (Some(r), Some(j)) => format!("Router {r:.1} ms · jitter {j:.1} ms"),
            _ => format!("Link up{}", if f.dns { " · DNS ok" } else { "" }),
        }
    };
    let metrics = format!(
        "{} drive(s) {} · {net} · Anti-Cheat {}/{}",
        f.drives,
        if f.failing_drives.is_empty() { "healthy" } else { "FAILING" },
        f.ac_passed,
        f.ac_total
    );
    Finding::new(status, metrics, advice.join("; "), jump.unwrap_or(Jump::Settings(STORAGE_ARGS)))
}

/// Mean and jitter (mean absolute change between consecutive samples).
pub fn rtt_stats(samples: &[f64]) -> Option<(f64, f64)> {
    if samples.len() < 2 {
        return None;
    }
    let mean = samples.iter().sum::<f64>() / samples.len() as f64;
    let jitter = samples.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f64>() / (samples.len() - 1) as f64;
    Some((mean, jitter))
}

/// TCP handshake timing to the router: an accept or a refusal both mark one round trip.
fn probe_router(ip: &str, cancel: &AtomicBool) -> Vec<f64> {
    let Ok(addr) = ip.parse::<std::net::Ipv4Addr>() else {
        return Vec::new();
    };
    let one = |port: u16| -> Option<f64> {
        let sa = SocketAddr::from((addr, port));
        let t = Instant::now();
        match TcpStream::connect_timeout(&sa, Duration::from_millis(400)) {
            Ok(_) => Some(t.elapsed().as_secs_f64() * 1000.0),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => Some(t.elapsed().as_secs_f64() * 1000.0),
            Err(_) => None,
        }
    };
    let Some(port) = [53u16, 80, 443].into_iter().find(|p| one(*p).is_some()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for _ in 0..8 {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if let Some(ms) = one(port) {
            out.push(ms);
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    out
}

fn step_storage_net_ac(ctx: &StepCtx) -> Finding {
    ctx.live("Reading drive health...".into(), 0.1);
    let st = storage_mem::scan_storage(true);
    let failing: Vec<String> = st.smart.iter().filter(|s| !s.healthy).map(|s| s.device.clone()).collect();
    let drives = st.smart.len().max(st.nvme.len());
    if ctx.cancelled() {
        return Finding::new(Status::Skip, "Stopped", "", Jump::Settings(STORAGE_ARGS));
    }
    ctx.live("Checking network link and router jitter...".into(), 0.4);
    let net = audio_net::scan_network(false, 0);
    let samples = match (&net.gateway_ip, sysroot::is_mocked()) {
        (Some(ip), false) if net.link_ok => probe_router(ip, ctx.cancel),
        _ => Vec::new(),
    };
    let stats = rtt_stats(&samples);
    if ctx.cancelled() {
        return Finding::new(Status::Skip, "Stopped", "", Jump::Settings(STORAGE_ARGS));
    }
    ctx.live("Anti-Cheat readiness...".into(), 0.8);
    let ac = eac::scan();
    eval_step7(&Step7Facts {
        drives,
        failing_drives: failing,
        storage_issues: st.issues,
        link_up: net.link_ok,
        router: net.router_ok,
        dns: net.dns_ok,
        rtt_ms: stats.map(|s| s.0),
        jitter_ms: stats.map(|s| s.1),
        ac_passed: ac.passed,
        ac_total: ac.total,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn dev(name: &str, bus: u32, class: UsbClass) -> UsbDev {
        UsbDev {
            name: name.into(),
            bus,
            depth: 0,
            speed_mbps: 480.0,
            class,
            power_control: "on".into(),
            b_interval: Some(1),
            hidraw_total: 1,
            hidraw_ok: 1,
        }
    }

    fn bus(n: u32, ctrl: &str, devices: Vec<UsbDev>) -> UsbBusFacts {
        UsbBusFacts {
            bus: n,
            speed_mbps: 480.0,
            controller: ctrl.into(),
            placement: "CPU-Direct",
            devices,
        }
    }

    #[test]
    fn verdict_banner_and_scorecard_order() {
        let mk = |step: usize, status: Status| CheckResult {
            step,
            id: "x",
            title: "t",
            status,
            metrics: String::new(),
            advice: String::new(),
            open: String::new(),
            elapsed_ms: 0,
            jump: Jump::Tab(0),
        };
        let all: Vec<CheckResult> = (1..=7).map(|i| mk(i, Status::Pass)).collect();
        let (o, h) = verdict(&all, false);
        assert_eq!(o, Overall::AllClear);
        assert_eq!(h, "ALL CLEAR — PC IS ESPORT READY (7/7 Passed)");
        let mut mixed = vec![mk(1, Status::Pass), mk(2, Status::Warn), mk(3, Status::Skip), mk(4, Status::Fail), mk(5, Status::Warn)];
        let (o, h) = verdict(&mixed, false);
        assert_eq!(o, Overall::Critical);
        assert_eq!(h, "1 CRITICAL ISSUE FOUND — FIX RECOMMENDED");
        scorecard_order(&mut mixed);
        let order: Vec<usize> = mixed.iter().map(|r| r.step).collect();
        assert_eq!(order, vec![4, 2, 5, 1, 3]);
        let warn_only = vec![mk(1, Status::Warn), mk(2, Status::Warn), mk(3, Status::Pass)];
        assert_eq!(verdict(&warn_only, false).1, "2 ITEMS NEED ATTENTION — SEE WHERE TO LOOK BELOW");
        assert_eq!(verdict(&[mk(1, Status::Warn)], false).1, "1 ITEM NEEDS ATTENTION — SEE WHERE TO LOOK BELOW");
        assert_eq!(Status::Fail.pill(), "ISSUE");
        assert_eq!(step_label(3), "Step 4/7: CPU Stability Burn...");
    }

    #[test]
    fn orchestrator_runs_in_order_and_cancels_instantly() {
        fn pass(_: &StepCtx) -> Finding {
            Finding::new(Status::Pass, "ok", "ignored on pass", Jump::Tab(1))
        }
        fn warn(c: &StepCtx) -> Finding {
            c.live("half".into(), 0.5);
            Finding::new(Status::Warn, "meh", "look here", Jump::Settings(USB_ARGS))
        }
        fn stopper(c: &StepCtx) -> Finding {
            c.cancel.store(true, Ordering::Relaxed);
            Finding::new(Status::Skip, "stopped", "", Jump::Tab(5))
        }
        let opts = CheckupOptions { quick: true, sandbox: true, burn_override: None };
        let log = Mutex::new(Vec::new());
        let emit = |e: Event| {
            log.lock().unwrap().push(match e {
                Event::Step { index } => format!("S{index}"),
                Event::Live { index, .. } => format!("L{index}"),
                Event::Done(r) => format!("D{}", r.step),
            })
        };
        let steps: Vec<(&'static str, &'static str, StepFn, Jump)> = vec![
            ("a", "A", pass, Jump::Tab(0)),
            ("b", "B", warn, Jump::Tab(0)),
            ("c", "C", stopper, Jump::Tab(0)),
            ("d", "D", pass, Jump::Tab(0)),
        ];
        let cancel = AtomicBool::new(false);
        let rep = run_steps(&steps, &opts, &cancel, &emit);
        assert_eq!(*log.lock().unwrap(), ["S0", "D1", "S1", "L1", "D2", "S2", "D3", "D4"]);
        assert!(rep.cancelled);
        assert_eq!(rep.results[0].step, 2, "warning sorted first");
        assert_eq!(rep.results[0].advice, "look here");
        assert_eq!(rep.results[0].open, "nfua-settings --page usb");
        let d = rep.results.iter().find(|r| r.step == 4).unwrap();
        assert_eq!(d.status, Status::Skip);
        assert!(rep.results.iter().find(|r| r.step == 1).unwrap().advice.is_empty());
        assert_eq!(rep.overall, Overall::Attention);
        let json = serde_json::to_value(&rep).unwrap();
        assert_eq!(json["results"][0]["status"], "warn");
        assert!(text_lines(&rep).iter().any(|l| l.contains("Where to look: look here")));
    }

    #[test]
    fn display_flags_low_hz_link_errors_and_software() {
        let m = MonitorFacts {
            connector: "HDMI-0".into(),
            hz: Some(60.0),
            max_hz: Some(160.0),
            link: "FRL 48G".into(),
            dsc: "Uncompressed".into(),
            ..Default::default()
        };
        let f = eval_display(std::slice::from_ref(&m), true);
        assert_eq!(f.status, Status::Warn);
        assert!(f.advice.contains("supports 160 Hz"), "{}", f.advice);
        assert!(f.metrics.contains("60 Hz (max 160)"));
        let good = MonitorFacts { hz: Some(159.99), ..m.clone() };
        assert_eq!(eval_display(&[good], true).status, Status::Pass);
        let errs = MonitorFacts { hz: Some(160.0), link_errors: 12, ..m.clone() };
        assert_eq!(eval_display(&[errs], true).status, Status::Warn);
        assert_eq!(eval_display(&[m], false).status, Status::Fail);
        assert_eq!(eval_display(&[], true).status, Status::Skip);
        assert_eq!(
            gpu_display::mode_line_rates("   3840x2160     60.00 +  160.00*  144.00  "),
            (Some(160.0), Some(160.0))
        );
        assert_eq!(gpu_display::mode_line_rates("   1920x1080  60.00*+ 144.00"), (Some(60.0), Some(144.0)));
    }

    #[test]
    fn usb_flags_hub_slow_autosuspend_hidraw_and_shared_controller() {
        let clean = vec![bus(1, "a", vec![dev("Mouse", 1, UsbClass::Pointer)]), bus(3, "b", vec![])];
        let f = eval_usb(&clean);
        assert_eq!(f.status, Status::Pass, "{}", f.advice);
        assert!(f.metrics.contains("Bus 001 CPU-Direct · 480 Mbps · 8000 Hz capable · Always Awake"), "{}", f.metrics);

        let mut m = dev("Mouse", 1, UsbClass::Pointer);
        m.depth = 1;
        m.speed_mbps = 12.0;
        m.power_control = "auto".into();
        m.hidraw_ok = 0;
        let f = eval_usb(&[bus(1, "a", vec![m])]);
        assert_eq!(f.status, Status::Warn);
        for want in ["behind a hub", "12 Mbps", "autosuspend", "hidraw"] {
            assert!(f.advice.contains(want), "missing {want}: {}", f.advice);
        }
        // Shared with USB audio on the same controller (other bus) while bus 5 is clean.
        let shared = vec![
            bus(1, "a", vec![dev("Mouse", 1, UsbClass::Pointer)]),
            bus(2, "a", vec![dev("Headset", 2, UsbClass::Busy)]),
            bus(5, "c", vec![]),
        ];
        let f = eval_usb(&shared);
        assert_eq!(f.status, Status::Warn);
        assert!(f.advice.contains("Bus 005"), "{}", f.advice);
        // No cleaner controller: nothing to advise.
        assert_eq!(eval_usb(&shared[..2]).status, Status::Pass);
        assert_eq!(eval_usb(&[]).status, Status::Skip);
        assert_eq!(poll_hz(12.0, 1), 1000);
        assert_eq!(poll_hz(480.0, 4), 1000);
        assert!(rel_has_xy("0 103") && !rel_has_xy("100"));
    }

    #[test]
    fn usb_sysfs_scan_reads_a_fake_tree() {
        let _g = crate::tests_env_lock();
        let root = std::env::temp_dir().join(format!("nfua-rust-lab-checkup-usb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let w = |rel: &str, v: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, v).unwrap();
        };
        let pci = "sys/devices/pci0000:00/0000:00:08.1/0000:2d:00.3";
        w(&format!("{pci}/vendor"), "0x1022");
        w(&format!("{pci}/usb3/busnum"), "3");
        w(&format!("{pci}/usb3/speed"), "480");
        let d = format!("{pci}/usb3/3-2");
        w(&format!("{d}/idVendor"), "1234");
        w(&format!("{d}/product"), "Pointer Receiver");
        w(&format!("{d}/speed"), "480");
        w(&format!("{d}/power/control"), "on");
        w(&format!("{d}/3-2:1.0/bInterfaceClass"), "03");
        w(&format!("{d}/3-2:1.0/bInterfaceProtocol"), "02");
        w(&format!("{d}/3-2:1.0/ep_81/type"), "Interrupt");
        w(&format!("{d}/3-2:1.0/ep_81/direction"), "in");
        w(&format!("{d}/3-2:1.0/ep_81/bInterval"), "01");
        w(&format!("{d}/3-2:1.0/0003:1234:0001.0001/hidraw/hidraw4/dev"), "x");
        w("dev/hidraw4", "");
        std::fs::create_dir_all(root.join("sys/bus/usb/devices")).unwrap();
        for (l, t) in [("usb3", format!("{pci}/usb3")), ("3-2", d.clone()), ("3-2:1.0", format!("{d}/3-2:1.0"))] {
            std::os::unix::fs::symlink(root.join(t), root.join("sys/bus/usb/devices").join(l)).unwrap();
        }
        std::env::set_var(sysroot::ENV_SYSCHECK_ROOT, &root);
        let buses = scan_usb();
        std::env::remove_var(sysroot::ENV_SYSCHECK_ROOT);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(buses.len(), 1);
        assert_eq!(buses[0].placement, "CPU-Direct");
        assert_eq!(buses[0].controller, "0000:2d:00.3");
        let m = &buses[0].devices[0];
        assert_eq!((m.class, m.b_interval, m.hidraw_total, m.hidraw_ok), (UsbClass::Pointer, Some(1), 1, 1));
        assert_eq!(eval_usb(&buses).status, Status::Pass);
    }

    #[test]
    fn mouse_parsers_and_flatness() {
        let list = "⎡ Virtual core pointer                    \tid=2\t[master pointer  (3)]\n\
⎜   ↳ Virtual core XTEST pointer              \tid=4\t[slave  pointer  (2)]\n\
⎜   ↳ Pointer Receiver                        \tid=10\t[slave  pointer  (2)]\n\
⎜   ↳ Gaming Keyboard Consumer Control        \tid=12\t[slave  pointer  (2)]\n\
⎣ Virtual core keyboard                   \tid=3\t[master keyboard (2)]\n";
        assert_eq!(parse_xinput_pointers(list), vec![(10, "Pointer Receiver".to_string())]);
        let props = "\tlibinput Accel Speed (300):\t0.000000\n\tlibinput Accel Speed Default (301):\t0.000000\n\tlibinput Accel Profile Enabled (310):\t0, 1, 0\n\tlibinput Accel Profile Enabled Default (311):\t1, 0, 0\n";
        assert_eq!(parse_accel_props(props), Some((true, 0.0)));
        assert_eq!(parse_accel_props("Device Enabled (1):\t1"), None);
        assert_eq!(eval_mouse(&[("M".into(), true, 0.0)]).status, Status::Pass);
        let f = eval_mouse(&[("M".into(), false, 0.3)]);
        assert_eq!(f.status, Status::Warn);
        assert!(f.advice.contains("Flat") && f.advice.contains("0.00"));
        assert_eq!(eval_mouse(&[]).status, Status::Skip);
    }

    #[test]
    fn step7_and_jitter_math() {
        let ok = Step7Facts {
            drives: 2,
            link_up: true,
            router: true,
            dns: true,
            rtt_ms: Some(0.4),
            jitter_ms: Some(0.1),
            ac_passed: 8,
            ac_total: 8,
            ..Default::default()
        };
        assert_eq!(eval_step7(&ok).status, Status::Pass);
        let ac = Step7Facts { ac_passed: 5, ..ok.clone() };
        let f = eval_step7(&ac);
        assert_eq!((f.status, f.jump), (Status::Warn, Jump::Tab(crate::EAC_TAB)));
        let smart = Step7Facts { failing_drives: vec!["Disk A".into()], ac_passed: 5, ..ok.clone() };
        let f = eval_step7(&smart);
        assert_eq!((f.status, f.jump), (Status::Fail, Jump::Settings(STORAGE_ARGS)));
        let down = Step7Facts { link_up: false, ..ok.clone() };
        assert_eq!(eval_step7(&down).status, Status::Fail);
        let jit = Step7Facts { jitter_ms: Some(9.0), ..ok };
        assert_eq!(eval_step7(&jit).status, Status::Warn);
        let (m, j) = rtt_stats(&[1.0, 3.0, 1.0]).unwrap();
        assert!((m - 5.0 / 3.0).abs() < 1e-9 && (j - 2.0).abs() < 1e-9);
        assert!(rtt_stats(&[1.0]).is_none());
    }

    #[test]
    fn real_cpu_and_ram_burns_run_sandboxed_and_cancel() {
        let _g = crate::tests_env_lock();
        let opts = CheckupOptions { quick: true, sandbox: true, burn_override: Some(Duration::from_millis(700)) };
        assert_eq!(CheckupOptions { burn_override: None, ..opts }.burn(), Duration::from_secs(3));
        assert_eq!(CheckupOptions { quick: false, sandbox: false, burn_override: None }.burn(), Duration::from_secs(10));
        let cancel = AtomicBool::new(false);
        let lives = Mutex::new(0usize);
        let emit = |e: Event| {
            if matches!(e, Event::Live { .. }) {
                *lives.lock().unwrap() += 1;
            }
        };
        let ctx = StepCtx { index: 3, opts: &opts, cancel: &cancel, emit: &emit };
        let f = step_cpu(&ctx);
        assert!(matches!(f.status, Status::Pass | Status::Warn), "{f:?}");
        assert!(f.metrics.contains("0 checksum error(s)"), "{}", f.metrics);
        let f = step_ram(&StepCtx { index: 4, ..ctx });
        assert!(matches!(f.status, Status::Pass | Status::Warn), "{f:?}");
        assert!(f.metrics.contains("0 bit flip(s)"), "{}", f.metrics);
        assert!(*lives.lock().unwrap() >= 2);
        assert_eq!(step_gpu(&StepCtx { index: 5, ..ctx }).metrics, "Skipped in sandbox");
        // A cancel mid-burn returns at once.
        let long = CheckupOptions { burn_override: Some(Duration::from_secs(30)), ..opts };
        let cancel2 = AtomicBool::new(false);
        let t0 = Instant::now();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(300));
                cancel2.store(true, Ordering::Relaxed);
            });
            let f = step_cpu(&StepCtx { index: 3, opts: &long, cancel: &cancel2, emit: &emit });
            assert_eq!(f.status, Status::Skip, "{f:?}");
        });
        assert!(t0.elapsed() < Duration::from_secs(3));
    }
}
