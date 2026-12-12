//! Settings → System → GPU Tuning: which graphics cards are here, what kind of PC this is, and the
//! read-only live numbers of AMD and Intel cards.
//!
//! Discovery reads only sysfs (`/sys/class/drm/card*` without the `-DP-` / `-HDMI-` connector
//! folders, `/sys/class/power_supply`, `/sys/class/dmi/id/chassis_type`): it never starts a
//! program, so it cannot wake a sleeping card. NVIDIA numbers come from `gpu_clocks` (helper /
//! `nvidia-smi`), and only through [`if_nvidia_awake`]: a hybrid laptop's discrete card that the
//! kernel has put to sleep (`power/runtime_status == "suspended"`, RTD3) is never woken up just to be
//! shown.
//!
//! AMD presets go through `io.github.nfuaos.Gpu1.ApplyPowerPlan(plan)` (the helper writes
//! `power_dpm_force_performance_level`); every writer dry-runs in test / automation sessions.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::backends;
use crate::gpu_clocks::{unwrap_gvariant_string, GPU1_DEST, GPU1_PATH};
use crate::sys_backends::run_capture;

pub const VENDOR_NVIDIA: u16 = 0x10de;
pub const VENDOR_AMD: u16 = 0x1002;
pub const VENDOR_INTEL: u16 = 0x8086;

/// The badge shown instead of numbers for a sleeping card.
pub const SUSPENDED_BADGE: &str = "Suspended (RTD3 battery saving) — not woken up";

/// DMI chassis types of portable PCs (laptop, notebook, sub-notebook, convertible, …).
const PORTABLE_CHASSIS: &[u32] = &[8, 9, 10, 11, 14, 30, 31, 32];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    Other,
}

impl GpuVendor {
    pub fn from_id(id: u16) -> Self {
        match id {
            VENDOR_NVIDIA => GpuVendor::Nvidia,
            VENDOR_AMD => GpuVendor::Amd,
            VENDOR_INTEL => GpuVendor::Intel,
            _ => GpuVendor::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            GpuVendor::Nvidia => "NVIDIA",
            GpuVendor::Amd => "AMD",
            GpuVendor::Intel => "Intel",
            GpuVendor::Other => "Graphics",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuRole {
    Integrated,
    Discrete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormFactor {
    DesktopAc,
    LaptopAc,
    LaptopBattery,
}

impl FormFactor {
    pub fn label(self) -> &'static str {
        match self {
            FormFactor::DesktopAc => "Desktop (AC)",
            FormFactor::LaptopAc => "Laptop · Plugged In (AC)",
            FormFactor::LaptopBattery => "Laptop · On Battery",
        }
    }
}

/// One graphics card from `/sys/class/drm/cardN`.
#[derive(Debug, Clone, PartialEq)]
pub struct GpuCard {
    /// `card1`.
    pub card: String,
    pub pci_slot: String,
    pub vendor: GpuVendor,
    pub vendor_id: u16,
    pub device_id: u16,
    /// Kernel driver name (`nvidia`, `amdgpu`, `i915`, `xe`, …).
    pub driver: String,
    /// The firmware picked this card for the boot screen (it drives the display).
    pub boot_vga: bool,
    pub runtime_status: String,
    pub suspended_rtd3: bool,
    pub role: GpuRole,
    /// From the PCI ID list when it is installed, else empty.
    pub model: String,
}

impl GpuCard {
    /// "NVIDIA GeForce …" when the model is known, else "NVIDIA graphics (10de:2782)".
    pub fn display_name(&self) -> String {
        if !self.model.is_empty() {
            let v = self.vendor.label();
            if self.model.starts_with(v) {
                return self.model.clone();
            }
            return format!("{v} {}", self.model);
        }
        format!("{} graphics ({:04x}:{:04x})", self.vendor.label(), self.vendor_id, self.device_id)
    }

    pub fn role_label(&self) -> &'static str {
        match (self.role, self.boot_vga) {
            (GpuRole::Integrated, true) => "Integrated / Display",
            (GpuRole::Integrated, false) => "Integrated",
            (GpuRole::Discrete, true) => "Discrete / Display",
            (GpuRole::Discrete, false) => "Discrete",
        }
    }

    /// The switcher pill text.
    pub fn pill_label(&self) -> String {
        let kind = if self.role == GpuRole::Integrated { "Integrated" } else { "Discrete" };
        let zz = if self.suspended_rtd3 { " · sleeping" } else { "" };
        format!("{} {kind}{zz}", self.vendor.label())
    }
}

/// `pp_dpm_sclk` / `pp_dpm_mclk`: the levels (MHz, in file order) and the one marked `*`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DpmLevels {
    pub levels: Vec<u32>,
    pub cur: Option<u32>,
}

impl DpmLevels {
    pub fn max(&self) -> Option<u32> {
        self.levels.iter().copied().max()
    }
}

/// Live numbers of an AMD card (amdgpu sysfs + hwmon), all read-only.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AmdTelemetry {
    pub temp_c: Option<f64>,
    pub fan_pct: Option<f64>,
    pub fan_rpm: Option<u32>,
    pub power_w: Option<f64>,
    pub cap_w: Option<f64>,
    pub cap_min_w: Option<f64>,
    pub cap_max_w: Option<f64>,
    pub sclk: DpmLevels,
    pub mclk: DpmLevels,
    pub perf_level: String,
}

/// Live GT clocks of an Intel GPU (i915 `gt_*_freq_mhz` or xe `tile0/gt0/freq0/*`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntelTelemetry {
    pub cur_mhz: Option<u32>,
    pub act_mhz: Option<u32>,
    pub min_mhz: Option<u32>,
    pub max_mhz: Option<u32>,
    pub boost_mhz: Option<u32>,
    pub rpn_mhz: Option<u32>,
    pub rp0_mhz: Option<u32>,
    /// `xe` layout (`tile0/gt0/freq0`) rather than i915's.
    pub xe: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GpuEntry {
    pub card: GpuCard,
    pub amd: Option<AmdTelemetry>,
    pub intel: Option<IntelTelemetry>,
}

/// Everything the GPU Tuning page draws apart from the NVIDIA part (that stays in `gpu_clocks`).
#[derive(Debug, Clone, PartialEq)]
pub struct GpuTuningState {
    pub gpus: Vec<GpuEntry>,
    /// The awake display card, else the first awake one, else 0.
    pub default_sel: usize,
    pub form_factor: FormFactor,
}

impl GpuTuningState {
    /// The selected entry: `sel` when valid, else the default.
    pub fn selected(&self, sel: Option<usize>) -> Option<(usize, &GpuEntry)> {
        let i = sel.filter(|i| *i < self.gpus.len()).unwrap_or(self.default_sel);
        self.gpus.get(i).map(|e| (i, e))
    }

    /// An NVIDIA card is awake: asking `nvidia-smi` is fine.
    pub fn nvidia_awake(&self) -> bool {
        self.gpus.iter().any(|g| g.card.vendor == GpuVendor::Nvidia && !g.card.suspended_rtd3)
    }

    pub fn has_vendor(&self, v: GpuVendor) -> bool {
        self.gpus.iter().any(|g| g.card.vendor == v)
    }
}

// ---------------------------------------------------------------------------
// sysfs helpers
// ---------------------------------------------------------------------------

/// `NFUA_SYSROOT`, else `NFUA_SETTINGS_ROOT`, else `/`.
pub fn sys_root() -> PathBuf {
    for var in ["NFUA_SYSROOT", "NFUA_SETTINGS_ROOT"] {
        if let Ok(r) = std::env::var(var) {
            if !r.is_empty() {
                return PathBuf::from(r);
            }
        }
    }
    PathBuf::from("/")
}

fn text(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|t| t.trim().to_string())
}

fn num<T: std::str::FromStr>(p: &Path) -> Option<T> {
    text(p)?.parse().ok()
}

fn hex16(p: &Path) -> Option<u16> {
    let t = text(p)?;
    u16::from_str_radix(t.trim_start_matches("0x").trim_start_matches("0X"), 16).ok()
}

fn list(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    v.sort();
    v
}

fn base_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// `card0`, `card12`: a card, not a connector (`card1-DP-1`) or a render node.
fn is_card_dir(name: &str) -> bool {
    name.strip_prefix("card").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn card_number(name: &str) -> u32 {
    name.strip_prefix("card").and_then(|n| n.parse().ok()).unwrap_or(u32::MAX)
}

/// A model name from a `pci.ids` text: the `[bracketed]` marketing name when there is one.
pub fn pci_ids_lookup(ids: &str, vendor: u16, device: u16) -> Option<String> {
    let ven = format!("{vendor:04x}");
    let dev = format!("{device:04x}");
    let mut in_vendor = false;
    for line in ids.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if !line.starts_with('\t') {
            if in_vendor {
                return None;
            }
            in_vendor = line.get(..4).is_some_and(|v| v.eq_ignore_ascii_case(&ven));
            continue;
        }
        if !in_vendor || line.starts_with("\t\t") {
            continue;
        }
        let l = line.trim_start_matches('\t');
        if l.get(..4).is_some_and(|d| d.eq_ignore_ascii_case(&dev)) {
            let name = l[4..].trim();
            let pretty = match (name.find('['), name.rfind(']')) {
                (Some(a), Some(b)) if b > a + 1 => name[a + 1..b].trim(),
                _ => name,
            };
            return (!pretty.is_empty()).then(|| pretty.to_string());
        }
    }
    None
}

fn model_name(root: &Path, vendor: u16, device: u16) -> String {
    for rel in ["usr/share/misc/pci.ids", "usr/share/hwdata/pci.ids"] {
        if let Ok(ids) = fs::read_to_string(root.join(rel)) {
            if let Some(n) = pci_ids_lookup(&ids, vendor, device) {
                return n;
            }
        }
    }
    String::new()
}

fn role_of(vendor: GpuVendor, device_id: u16, dev: &Path) -> GpuRole {
    match vendor {
        // Arc discrete cards (Alchemist 0x56xx, Battlemage 0xe2xx); the rest are on the CPU.
        GpuVendor::Intel if (0x5690..=0x56ff).contains(&device_id) || (0xe200..=0xe2ff).contains(&device_id) => GpuRole::Discrete,
        GpuVendor::Intel => GpuRole::Integrated,
        // An APU's carve-out is small; discrete Radeon cards have 4 GiB or more.
        GpuVendor::Amd => match num::<u64>(&dev.join("mem_info_vram_total")) {
            Some(b) if b > 0 && b <= 2 << 30 => GpuRole::Integrated,
            _ => GpuRole::Discrete,
        },
        _ => GpuRole::Discrete,
    }
}

/// Every graphics card under `root/sys/class/drm` (no programs run).
pub fn discover_cards_at(root: &Path) -> Vec<GpuCard> {
    let mut cards: Vec<GpuCard> = list(&root.join("sys/class/drm"))
        .into_iter()
        .filter(|d| is_card_dir(&base_name(d)))
        .filter_map(|d| {
            let dev = d.join("device");
            let vendor_id = hex16(&dev.join("vendor"))?;
            let device_id = hex16(&dev.join("device")).unwrap_or(0);
            let vendor = GpuVendor::from_id(vendor_id);
            let uevent = text(&dev.join("uevent")).unwrap_or_default();
            let pci_slot = uevent
                .lines()
                .find_map(|l| l.strip_prefix("PCI_SLOT_NAME="))
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let driver = fs::read_link(dev.join("driver")).map(|t| base_name(&t)).unwrap_or_default();
            let driver = if driver.is_empty() {
                uevent.lines().find_map(|l| l.strip_prefix("DRIVER=")).unwrap_or("").trim().to_string()
            } else {
                driver
            };
            let runtime_status = text(&dev.join("power/runtime_status")).unwrap_or_default();
            Some(GpuCard {
                card: base_name(&d),
                pci_slot,
                vendor,
                vendor_id,
                device_id,
                driver,
                boot_vga: num::<u8>(&dev.join("boot_vga")) == Some(1),
                suspended_rtd3: runtime_status == "suspended",
                runtime_status,
                role: role_of(vendor, device_id, &dev),
                model: model_name(root, vendor_id, device_id),
            })
        })
        .collect();
    cards.sort_by_key(|c| card_number(&c.card));
    // Two DRM nodes of one PCI device (rare): keep the first.
    let mut seen = std::collections::HashSet::new();
    cards.retain(|c| c.pci_slot.is_empty() || seen.insert(c.pci_slot.clone()));
    cards
}

/// The card shown first: the awake display card, else the first awake one, else the first.
pub fn default_selection(cards: &[GpuCard]) -> usize {
    cards
        .iter()
        .position(|c| c.boot_vga && !c.suspended_rtd3)
        .or_else(|| cards.iter().position(|c| !c.suspended_rtd3))
        .unwrap_or(0)
}

/// Desktop or laptop (a system battery — never a wireless mouse's, `scope=Device` — or a portable
/// chassis), and whether it runs on its battery right now.
pub fn form_factor_at(root: &Path) -> FormFactor {
    let supplies = list(&root.join("sys/class/power_supply"));
    let system = |d: &Path| !text(&d.join("scope")).is_some_and(|s| s.eq_ignore_ascii_case("device"));
    let batteries: Vec<&PathBuf> = supplies
        .iter()
        .filter(|d| text(&d.join("type")).as_deref() == Some("Battery") && system(d))
        .collect();
    let portable = num::<u32>(&root.join("sys/class/dmi/id/chassis_type")).is_some_and(|c| PORTABLE_CHASSIS.contains(&c));
    if batteries.is_empty() && !portable {
        return FormFactor::DesktopAc;
    }
    let mains_online = supplies.iter().any(|d| {
        matches!(text(&d.join("type")).as_deref(), Some("Mains" | "USB" | "USB_C" | "USB_PD"))
            && system(d)
            && num::<u8>(&d.join("online")) == Some(1)
    });
    let discharging = batteries
        .iter()
        .any(|d| text(&d.join("status")).is_some_and(|s| s.eq_ignore_ascii_case("discharging")));
    if !mains_online && discharging {
        FormFactor::LaptopBattery
    } else {
        FormFactor::LaptopAc
    }
}

/// One `pp_dpm_*` file: `0: 500Mhz`, `1: 2100Mhz *`, `S: 19Mhz` (deep sleep, skipped).
pub fn parse_pp_dpm(s: &str) -> DpmLevels {
    let mut out = DpmLevels::default();
    for line in s.lines() {
        let Some((idx, rest)) = line.split_once(':') else {
            continue;
        };
        if !idx.trim().bytes().all(|b| b.is_ascii_digit()) || idx.trim().is_empty() {
            continue;
        }
        let star = rest.contains('*');
        let digits: String = rest.trim().chars().take_while(char::is_ascii_digit).collect();
        let Ok(mhz) = digits.parse::<u32>() else {
            continue;
        };
        if mhz == 0 {
            continue;
        }
        out.levels.push(mhz);
        if star {
            out.cur = Some(mhz);
        }
    }
    out
}

fn micro_w(p: &Path) -> Option<f64> {
    num::<f64>(p).filter(|v| v.is_finite() && *v >= 0.0).map(|v| v / 1_000_000.0)
}

/// An amdgpu card's numbers from `dev` (= `/sys/class/drm/cardN/device`).
pub fn read_amd_at(dev: &Path) -> AmdTelemetry {
    let hw = list(&dev.join("hwmon")).into_iter().find(|h| h.join("temp1_input").is_file() || h.join("power1_average").is_file());
    let mut t = AmdTelemetry {
        sclk: parse_pp_dpm(&text(&dev.join("pp_dpm_sclk")).unwrap_or_default()),
        mclk: parse_pp_dpm(&text(&dev.join("pp_dpm_mclk")).unwrap_or_default()),
        perf_level: text(&dev.join("power_dpm_force_performance_level")).unwrap_or_default(),
        ..AmdTelemetry::default()
    };
    if let Some(h) = hw {
        t.temp_c = num::<f64>(&h.join("temp1_input")).map(|m| m / 1000.0);
        t.fan_rpm = num::<u32>(&h.join("fan1_input"));
        let pwm_max = num::<f64>(&h.join("pwm1_max")).filter(|m| *m > 0.0).unwrap_or(255.0);
        t.fan_pct = num::<f64>(&h.join("pwm1")).map(|p| (p / pwm_max * 100.0).clamp(0.0, 100.0));
        t.power_w = micro_w(&h.join("power1_average")).or_else(|| micro_w(&h.join("power1_input")));
        t.cap_w = micro_w(&h.join("power1_cap")).filter(|w| *w > 0.0);
        t.cap_min_w = micro_w(&h.join("power1_cap_min"));
        t.cap_max_w = micro_w(&h.join("power1_cap_max")).filter(|w| *w > 0.0);
    }
    t
}

/// An Intel card's GT clocks: i915 files in `card` (= `/sys/class/drm/cardN`), else xe's.
pub fn read_intel_at(card: &Path) -> IntelTelemetry {
    let i915 = |f: &str| num::<u32>(&card.join(format!("gt_{f}_freq_mhz")));
    if card.join("gt_cur_freq_mhz").is_file() || card.join("gt_max_freq_mhz").is_file() {
        return IntelTelemetry {
            cur_mhz: i915("cur"),
            act_mhz: i915("act"),
            min_mhz: i915("min"),
            max_mhz: i915("max"),
            boost_mhz: i915("boost"),
            rpn_mhz: i915("RPn"),
            rp0_mhz: i915("RP0"),
            xe: false,
        };
    }
    for base in [card.join("device/tile0/gt0/freq0"), card.join("tile0/gt0/freq0")] {
        if base.is_dir() {
            let xe = |f: &str| num::<u32>(&base.join(format!("{f}_freq")));
            return IntelTelemetry {
                cur_mhz: xe("cur"),
                act_mhz: xe("act"),
                min_mhz: xe("min"),
                max_mhz: xe("max"),
                boost_mhz: None,
                rpn_mhz: xe("rpn"),
                rp0_mhz: xe("rp0"),
                xe: true,
            };
        }
    }
    IntelTelemetry::default()
}

/// The whole page's data from sysfs (no programs, no card is woken).
pub fn discover_at(root: &Path) -> GpuTuningState {
    let cards = discover_cards_at(root);
    let default_sel = default_selection(&cards);
    let drm = root.join("sys/class/drm");
    let gpus = cards
        .into_iter()
        .map(|card| {
            let dir = drm.join(&card.card);
            // A sleeping card's files are not read either (reading some of them wakes it).
            let awake = !card.suspended_rtd3;
            let amd = (awake && card.vendor == GpuVendor::Amd).then(|| read_amd_at(&dir.join("device")));
            let intel = (awake && card.vendor == GpuVendor::Intel).then(|| read_intel_at(&dir));
            GpuEntry { card, amd, intel }
        })
        .collect();
    GpuTuningState { gpus, default_sel, form_factor: form_factor_at(root) }
}

pub fn discover() -> GpuTuningState {
    discover_at(&sys_root())
}

/// Run `probe` (anything that talks to the NVIDIA driver: `nvidia-smi`, the GPU helper) only when an
/// NVIDIA card is awake. A suspended (RTD3) card is never woken up.
pub fn if_nvidia_awake<T>(st: &GpuTuningState, probe: impl FnOnce() -> T) -> Option<T> {
    st.nvidia_awake().then(probe)
}

/// There are NVIDIA cards and every one of them sleeps (RTD3): callers skip `nvidia-smi`.
pub fn all_nvidia_suspended_at(root: &Path) -> bool {
    let cards = discover_cards_at(root);
    let mut nv = cards.iter().filter(|c| c.vendor == GpuVendor::Nvidia).peekable();
    nv.peek().is_some() && nv.all(|c| c.suspended_rtd3)
}

pub fn all_nvidia_suspended() -> bool {
    all_nvidia_suspended_at(&sys_root())
}

// ---------------------------------------------------------------------------
// Card text
// ---------------------------------------------------------------------------

fn mhz(v: Option<u32>) -> String {
    v.map(|m| format!("{m} MHz")).unwrap_or_else(|| "—".into())
}

fn watts(v: Option<f64>) -> String {
    v.map(|w| format!("{w:.0} W")).unwrap_or_else(|| "—".into())
}

/// The "Device" row every card gets.
pub fn device_row(c: &GpuCard) -> (&'static str, String) {
    let mut parts = vec![c.card.clone()];
    if !c.pci_slot.is_empty() {
        parts.push(format!("PCI {}", c.pci_slot));
    }
    if !c.driver.is_empty() {
        parts.push(format!("driver {}", c.driver));
    }
    parts.push(c.role_label().to_string());
    ("Device", parts.join(" · "))
}

/// Power state text: "Active", or the suspended badge.
pub fn power_state_text(c: &GpuCard) -> String {
    if c.suspended_rtd3 {
        SUSPENDED_BADGE.to_string()
    } else if c.runtime_status.is_empty() {
        "Active".into()
    } else {
        let mut s = c.runtime_status.clone();
        if let Some(f) = s.get_mut(..1) {
            f.make_ascii_uppercase();
        }
        s
    }
}

pub fn amd_rows(c: &GpuCard, t: &AmdTelemetry) -> Vec<(&'static str, String)> {
    let mut rows = vec![("GPU", c.display_name()), device_row(c)];
    let temp = t.temp_c.map(|v| format!("{v:.0} °C")).unwrap_or_else(|| "— °C".into());
    let fan = match (t.fan_pct, t.fan_rpm) {
        (Some(p), Some(r)) => format!("Fan {p:.0}% ({r} RPM)"),
        (Some(p), None) => format!("Fan {p:.0}%"),
        (None, Some(r)) => format!("Fan {r} RPM"),
        (None, None) => "Fan n/a".into(),
    };
    rows.push(("Thermals & Power", format!("{temp} · {fan} · {}", watts(t.power_w))));
    let cap = match (t.cap_w, t.cap_min_w, t.cap_max_w) {
        (Some(c), Some(lo), Some(hi)) => format!("{c:.0} W (range {lo:.0} – {hi:.0} W)"),
        (Some(c), _, _) => format!("{c:.0} W"),
        _ => "Not exposed by this card".into(),
    };
    rows.push(("Power Cap", cap));
    rows.push(("Core Clock", format!("{} live (max {})", mhz(t.sclk.cur), mhz(t.sclk.max()))));
    let steps = if t.mclk.levels.is_empty() {
        String::new()
    } else {
        format!(" · steps {}", t.mclk.levels.iter().map(u32::to_string).collect::<Vec<_>>().join(" / "))
    };
    rows.push(("VRAM Clock", format!("{} live (max {}{steps})", mhz(t.mclk.cur), mhz(t.mclk.max()))));
    rows.push((
        "DPM Performance Level",
        if t.perf_level.is_empty() { "—".into() } else { t.perf_level.clone() },
    ));
    rows
}

pub fn intel_rows(c: &GpuCard, t: &IntelTelemetry) -> Vec<(&'static str, String)> {
    let mut rows = vec![("GPU", c.display_name()), device_row(c)];
    let live = match (t.cur_mhz, t.act_mhz) {
        (Some(cur), Some(act)) if act != cur => format!("{cur} MHz requested · {act} MHz actual"),
        (cur, act) => format!("{} live", mhz(act.or(cur))),
    };
    rows.push(("GT Clock", live));
    rows.push(("Allowed Range", format!("{} – {}", mhz(t.min_mhz), mhz(t.max_mhz))));
    let mut hw = format!("RPn {} · RP0 {}", mhz(t.rpn_mhz), mhz(t.rp0_mhz));
    if let Some(b) = t.boost_mhz {
        hw.push_str(&format!(" · boost {b} MHz"));
    }
    rows.push(("Hardware Range", hw));
    rows.push(("Driver Layout", if t.xe { "xe (tile0/gt0/freq0)".into() } else { "i915 (gt_*_freq_mhz)".into() }));
    rows
}

// ---------------------------------------------------------------------------
// AMD DPM presets (through the GPU helper's ApplyPowerPlan)
// ---------------------------------------------------------------------------

/// `(helper plan, button text, the level the helper writes)`.
pub const AMD_PLANS: [(&str, &str, &str); 4] = [
    ("power-saver", "Power Saver (low)", "low"),
    ("balanced", "Balanced Snappy (auto)", "auto"),
    ("performance", "High Performance (3D Fullscreen)", "auto"),
    ("max-performance", "Max Performance (high — No Downclock)", "high"),
];

/// The preset matching the card's current level, if any.
pub fn amd_active_plan(level: &str) -> Option<&'static str> {
    match level.trim() {
        "low" => Some("power-saver"),
        "auto" => Some("balanced"),
        "profile_standard" | "profile_peak" => Some("performance"),
        "high" => Some("max-performance"),
        _ => None,
    }
}

/// The helper's answer to `ApplyPowerPlan`.
pub fn parse_plan_answer(json_text: &str) -> Option<Result<String, String>> {
    let v: Value = serde_json::from_str(json_text.trim()).ok()?;
    let o = v.as_object()?;
    if o.get("skipped").and_then(Value::as_bool) == Some(true) {
        let why = match o.get("reason").and_then(Value::as_str).unwrap_or("") {
            "custom_override_active" => "a custom GPU clock policy is active (Reset to Stock first)",
            "no_supported_gpu" => "the GPU helper found no card it can tune",
            other if !other.is_empty() => other,
            _ => "the GPU helper skipped it",
        };
        return Some(Err(format!("Not applied: {why}.")));
    }
    if let Some(e) = o.get("error").and_then(Value::as_str) {
        return Some(Err(e.to_string()));
    }
    let level = o.get("level").and_then(Value::as_str);
    let vendor = o.get("vendor").and_then(Value::as_str).unwrap_or("");
    Some(Ok(match level {
        Some(l) => format!("GPU performance level set to {l}."),
        None if vendor == "nvidia" => "The power plan was applied to the NVIDIA card.".into(),
        None => "GPU power plan applied.".into(),
    }))
}

/// `ApplyPowerPlan(plan)` (blocks on a polkit prompt: run in a thread).
pub fn apply_power_plan(plan: &str) -> Result<String, String> {
    if !AMD_PLANS.iter().any(|(p, _, _)| *p == plan) {
        return Err(format!("Unknown GPU power plan {plan:?}."));
    }
    if backends::is_sandboxed() {
        return Ok(format!("Dry-run: would call {GPU1_DEST}.ApplyPowerPlan('{plan}')"));
    }
    let method = format!("{GPU1_DEST}.ApplyPowerPlan");
    let quoted = format!("'{plan}'");
    let args = [
        "call", "--system", "--timeout", "180", "--dest", GPU1_DEST, "--object-path", GPU1_PATH, "--method", &method, &quoted,
    ];
    let Some((rc, out, err)) = run_capture("gdbus", &args) else {
        return Err("gdbus is not installed".into());
    };
    if rc != 0 {
        let src = if err.trim().is_empty() { &out } else { &err };
        let line = src.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        let line = line.rsplit("GDBus.Error:").next().unwrap_or(line).trim();
        let hint = if line.contains("UnknownMethod") || line.contains("No such method") {
            " (the installed GPU helper is older: update it)"
        } else if line.contains("ServiceUnknown") || line.contains("not provided by any .service") {
            " (the GPU helper is not installed)"
        } else {
            ""
        };
        return Err(format!("GPU power plan: {}{hint}", if line.is_empty() { "failed" } else { line }));
    }
    match unwrap_gvariant_string(&out).as_deref().and_then(parse_plan_answer) {
        Some(r) => r,
        None => Ok("GPU power plan applied.".into()),
    }
}

/// A hybrid laptop (Intel display + sleeping NVIDIA) and a desktop AMD card, for render tests.
#[cfg(test)]
pub(crate) fn sample_hybrid() -> GpuTuningState {
    let intel = GpuCard {
        card: "card0".into(),
        pci_slot: "0000:00:02.0".into(),
        vendor: GpuVendor::Intel,
        vendor_id: VENDOR_INTEL,
        device_id: 0xa7a0,
        driver: "i915".into(),
        boot_vga: true,
        runtime_status: "active".into(),
        suspended_rtd3: false,
        role: GpuRole::Integrated,
        model: String::new(),
    };
    let nv = GpuCard {
        card: "card1".into(),
        pci_slot: "0000:01:00.0".into(),
        vendor: GpuVendor::Nvidia,
        vendor_id: VENDOR_NVIDIA,
        device_id: 0x28e0,
        driver: "nvidia".into(),
        boot_vga: false,
        runtime_status: "suspended".into(),
        suspended_rtd3: true,
        role: GpuRole::Discrete,
        model: String::new(),
    };
    let amd = GpuCard {
        card: "card2".into(),
        pci_slot: "0000:03:00.0".into(),
        vendor: GpuVendor::Amd,
        vendor_id: VENDOR_AMD,
        device_id: 0x744c,
        driver: "amdgpu".into(),
        boot_vga: false,
        runtime_status: "active".into(),
        suspended_rtd3: false,
        role: GpuRole::Discrete,
        model: String::new(),
    };
    GpuTuningState {
        gpus: vec![
            GpuEntry {
                card: intel,
                amd: None,
                intel: Some(IntelTelemetry {
                    cur_mhz: Some(350),
                    act_mhz: Some(350),
                    min_mhz: Some(100),
                    max_mhz: Some(1400),
                    boost_mhz: Some(1400),
                    rpn_mhz: Some(100),
                    rp0_mhz: Some(1400),
                    xe: false,
                }),
            },
            GpuEntry { card: nv, amd: None, intel: None },
            GpuEntry {
                card: amd,
                amd: Some(AmdTelemetry {
                    temp_c: Some(44.0),
                    fan_pct: Some(20.0),
                    fan_rpm: Some(800),
                    power_w: Some(18.0),
                    cap_w: Some(263.0),
                    cap_min_w: Some(200.0),
                    cap_max_w: Some(303.0),
                    sclk: DpmLevels { levels: vec![500, 2300], cur: Some(500) },
                    mclk: DpmLevels { levels: vec![96, 456, 1249], cur: Some(456) },
                    perf_level: "auto".into(),
                }),
                intel: None,
            },
        ],
        default_sel: 0,
        form_factor: FormFactor::LaptopBattery,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Root(PathBuf);

    impl Root {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("nfua-gput-{tag}-{}-{:?}", std::process::id(), std::thread::current().id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Root(p)
        }
        fn put(&self, rel: &str, body: &str) {
            let f = self.0.join(rel);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, body).unwrap();
        }
        fn driver(&self, card: &str, drv: &str) {
            let link = self.0.join(format!("sys/class/drm/{card}/device/driver"));
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            let target = self.0.join(format!("sys/bus/pci/drivers/{drv}"));
            fs::create_dir_all(&target).unwrap();
            let _ = std::os::unix::fs::symlink(target, link);
        }
        #[allow(clippy::too_many_arguments)]
        fn card(&self, card: &str, vendor: &str, device: &str, slot: &str, drv: &str, boot_vga: bool, status: &str) {
            let d = format!("sys/class/drm/{card}/device");
            self.put(&format!("{d}/vendor"), &format!("{vendor}\n"));
            self.put(&format!("{d}/device"), &format!("{device}\n"));
            self.put(&format!("{d}/uevent"), &format!("DRIVER={drv}\nPCI_SLOT_NAME={slot}\n"));
            self.put(&format!("{d}/boot_vga"), if boot_vga { "1\n" } else { "0\n" });
            self.put(&format!("{d}/power/runtime_status"), &format!("{status}\n"));
            self.driver(card, drv);
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn hybrid_root(nv_status: &str) -> Root {
        let r = Root::new(&format!("hy-{nv_status}"));
        r.card("card0", "0x8086", "0xa7a0", "0000:00:02.0", "i915", true, "active");
        r.card("card1", "0x10de", "0x28e0", "0000:01:00.0", "nvidia", false, nv_status);
        // Connector folders are not cards.
        r.put("sys/class/drm/card0-eDP-1/status", "connected\n");
        r.put("sys/class/drm/card1-HDMI-A-1/device/vendor", "0x10de\n");
        r.put("sys/class/drm/card0/gt_cur_freq_mhz", "350\n");
        r.put("sys/class/drm/card0/gt_act_freq_mhz", "300\n");
        r.put("sys/class/drm/card0/gt_min_freq_mhz", "100\n");
        r.put("sys/class/drm/card0/gt_max_freq_mhz", "1400\n");
        r.put("sys/class/drm/card0/gt_boost_freq_mhz", "1400\n");
        r.put("sys/class/drm/card0/gt_RPn_freq_mhz", "100\n");
        r.put("sys/class/drm/card0/gt_RP0_freq_mhz", "1400\n");
        r.put("sys/class/power_supply/BAT0/type", "Battery\n");
        r.put("sys/class/power_supply/BAT0/scope", "System\n");
        r.put("sys/class/power_supply/BAT0/status", "Discharging\n");
        r.put("sys/class/power_supply/AC/type", "Mains\n");
        r.put("sys/class/power_supply/AC/online", "0\n");
        r
    }

    #[test]
    fn hybrid_laptop_discovery_and_rtd3_guard() {
        let r = hybrid_root("suspended");
        let st = discover_at(&r.0);
        assert_eq!(st.gpus.len(), 2, "connectors skipped: {:?}", st.gpus.iter().map(|g| &g.card.card).collect::<Vec<_>>());
        let (i, nv) = (&st.gpus[0].card, &st.gpus[1].card);
        assert_eq!((i.vendor, i.role, i.boot_vga, i.driver.as_str()), (GpuVendor::Intel, GpuRole::Integrated, true, "i915"));
        assert_eq!(i.pci_slot, "0000:00:02.0");
        assert_eq!(i.role_label(), "Integrated / Display");
        assert_eq!((nv.vendor, nv.role, nv.suspended_rtd3), (GpuVendor::Nvidia, GpuRole::Discrete, true));
        assert_eq!(nv.driver, "nvidia");
        assert_eq!(nv.display_name(), "NVIDIA graphics (10de:28e0)", "no pci.ids: a generic name");
        assert_eq!(power_state_text(nv), SUSPENDED_BADGE);
        assert_eq!(st.default_sel, 0, "the awake display GPU is picked");
        assert_eq!(st.form_factor, FormFactor::LaptopBattery);
        assert!(st.gpus[1].amd.is_none() && st.gpus[1].intel.is_none());
        let it = st.gpus[0].intel.as_ref().unwrap();
        assert_eq!((it.cur_mhz, it.act_mhz, it.min_mhz, it.max_mhz, it.boost_mhz), (Some(350), Some(300), Some(100), Some(1400), Some(1400)));
        assert_eq!((it.rpn_mhz, it.rp0_mhz, it.xe), (Some(100), Some(1400), false));

        // RTD3: the NVIDIA probe (nvidia-smi / helper) is never run for a sleeping card.
        assert!(!st.nvidia_awake());
        assert!(all_nvidia_suspended_at(&r.0));
        let called = Cell::new(false);
        assert!(if_nvidia_awake(&st, || called.set(true)).is_none());
        assert!(!called.get(), "nvidia-smi must not run while the card sleeps");

        // Awake: the probe runs.
        let r = hybrid_root("active");
        let st = discover_at(&r.0);
        assert!(st.nvidia_awake() && !all_nvidia_suspended_at(&r.0));
        assert_eq!(if_nvidia_awake(&st, || 7), Some(7));
        assert_eq!(st.default_sel, 0, "still the display GPU first");
    }

    #[test]
    fn desktop_nvidia_only_and_no_gpu() {
        let r = Root::new("desk");
        r.card("card1", "0x10de", "0x2782", "0000:2b:00.0", "nvidia", true, "active");
        r.put("sys/class/drm/card1-DP-1/status", "connected\n");
        r.put("usr/share/misc/pci.ids", "# list\n10de  NVIDIA Corporation\n\t2782  AD104 [GeForce RTX 4070 Ti]\n\t\t1043 8888  sub\n1002  Advanced Micro Devices, Inc. [AMD/ATI]\n");
        let st = discover_at(&r.0);
        assert_eq!(st.gpus.len(), 1);
        let c = &st.gpus[0].card;
        assert_eq!(c.display_name(), "NVIDIA GeForce RTX 4070 Ti");
        assert_eq!(c.role_label(), "Discrete / Display");
        assert_eq!(st.form_factor, FormFactor::DesktopAc);
        assert!(st.nvidia_awake() && !all_nvidia_suspended_at(&r.0));

        let empty = Root::new("none");
        let st = discover_at(&empty.0);
        assert!(st.gpus.is_empty() && st.selected(None).is_none());
        assert!(!all_nvidia_suspended_at(&empty.0), "no NVIDIA card: nothing is suspended");
    }

    #[test]
    fn amd_sysfs_parsing() {
        let r = Root::new("amd");
        r.card("card0", "0x1002", "0x744c", "0000:03:00.0", "amdgpu", true, "active");
        let d = "sys/class/drm/card0/device";
        r.put(&format!("{d}/pp_dpm_sclk"), "0: 500Mhz\n1: 1900Mhz *\n2: 2526Mhz\n");
        r.put(&format!("{d}/pp_dpm_mclk"), "0: 96Mhz\n1: 456Mhz *\n2: 772Mhz\n3: 1249Mhz\n");
        r.put(&format!("{d}/power_dpm_force_performance_level"), "auto\n");
        r.put(&format!("{d}/mem_info_vram_total"), "25753026560\n");
        let h = format!("{d}/hwmon/hwmon3");
        r.put(&format!("{h}/temp1_input"), "45000\n");
        r.put(&format!("{h}/fan1_input"), "812\n");
        r.put(&format!("{h}/pwm1"), "51\n");
        r.put(&format!("{h}/pwm1_max"), "255\n");
        r.put(&format!("{h}/power1_average"), "21000000\n");
        r.put(&format!("{h}/power1_cap"), "263000000\n");
        r.put(&format!("{h}/power1_cap_min"), "200000000\n");
        r.put(&format!("{h}/power1_cap_max"), "303000000\n");
        let st = discover_at(&r.0);
        let e = &st.gpus[0];
        assert_eq!((e.card.vendor, e.card.role), (GpuVendor::Amd, GpuRole::Discrete));
        let t = e.amd.as_ref().unwrap();
        assert_eq!(t.sclk, DpmLevels { levels: vec![500, 1900, 2526], cur: Some(1900) });
        assert_eq!((t.sclk.max(), t.mclk.cur, t.mclk.max()), (Some(2526), Some(456), Some(1249)));
        assert_eq!((t.temp_c, t.fan_rpm), (Some(45.0), Some(812)));
        assert_eq!(t.fan_pct.map(|f| f.round()), Some(20.0));
        assert_eq!((t.power_w, t.cap_w, t.cap_min_w, t.cap_max_w), (Some(21.0), Some(263.0), Some(200.0), Some(303.0)));
        assert_eq!(t.perf_level, "auto");
        let rows = amd_rows(&e.card, t);
        let get = |k: &str| rows.iter().find(|(kk, _)| *kk == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(get("Thermals & Power"), "45 °C · Fan 20% (812 RPM) · 21 W");
        assert_eq!(get("Power Cap"), "263 W (range 200 – 303 W)");
        assert_eq!(get("Core Clock"), "1900 MHz live (max 2526 MHz)");
        assert_eq!(get("VRAM Clock"), "456 MHz live (max 1249 MHz · steps 96 / 456 / 772 / 1249)");
        assert_eq!(amd_active_plan(&t.perf_level), Some("balanced"));

        // An APU (small carve-out) without a power cap.
        r.put(&format!("{d}/mem_info_vram_total"), "536870912\n");
        fs::remove_file(r.0.join(format!("{h}/power1_cap"))).unwrap();
        let st = discover_at(&r.0);
        assert_eq!(st.gpus[0].card.role, GpuRole::Integrated);
        let rows = amd_rows(&st.gpus[0].card, st.gpus[0].amd.as_ref().unwrap());
        assert!(rows.iter().any(|(k, v)| *k == "Power Cap" && v == "Not exposed by this card"));

        assert_eq!(parse_pp_dpm("S: 19Mhz *\n0: 0Mhz\n1: 800MHz\n2: x\n"), DpmLevels { levels: vec![800], cur: None });
        assert_eq!(parse_pp_dpm(""), DpmLevels::default());
        for (lvl, want) in [("low", "power-saver"), ("profile_peak", "performance"), ("high", "max-performance")] {
            assert_eq!(amd_active_plan(lvl), Some(want));
        }
        assert_eq!(amd_active_plan("manual"), None);
        assert!(AMD_PLANS.iter().any(|(p, l, _)| *p == "performance" && *l == "High Performance (3D Fullscreen)"));
        assert_eq!(
            crate::l10n::tr_gpu_amd_plan_label("uk", "performance", "High Performance (3D Fullscreen)"),
            "Висока продуктивність (3D Fullscreen)"
        );
    }

    #[test]
    fn intel_xe_layout() {
        let r = Root::new("xe");
        r.card("card0", "0x8086", "0xe20b", "0000:03:00.0", "xe", true, "active");
        let f = "sys/class/drm/card0/device/tile0/gt0/freq0";
        for (k, v) in [("cur", "1200"), ("act", "1150"), ("min", "400"), ("max", "2850"), ("rpn", "400"), ("rp0", "2850")] {
            r.put(&format!("{f}/{k}_freq"), &format!("{v}\n"));
        }
        let st = discover_at(&r.0);
        let e = &st.gpus[0];
        assert_eq!(e.card.role, GpuRole::Discrete, "Battlemage is a discrete card");
        let t = e.intel.as_ref().unwrap();
        assert!(t.xe);
        assert_eq!((t.cur_mhz, t.act_mhz, t.min_mhz, t.max_mhz, t.rp0_mhz, t.boost_mhz), (Some(1200), Some(1150), Some(400), Some(2850), Some(2850), None));
        let rows = intel_rows(&e.card, t);
        assert!(rows.iter().any(|(k, v)| *k == "GT Clock" && v == "1200 MHz requested · 1150 MHz actual"));
        assert!(rows.iter().any(|(k, v)| *k == "Allowed Range" && v == "400 MHz – 2850 MHz"));
    }

    #[test]
    fn form_factor_ignores_wireless_mouse_batteries() {
        let r = Root::new("mouse");
        r.put("sys/class/power_supply/hidpp_battery_0/type", "Battery\n");
        r.put("sys/class/power_supply/hidpp_battery_0/scope", "Device\n");
        r.put("sys/class/power_supply/hidpp_battery_0/status", "Discharging\n");
        r.put("sys/class/dmi/id/chassis_type", "3\n");
        assert_eq!(form_factor_at(&r.0), FormFactor::DesktopAc, "a mouse battery is not a laptop");

        let r = Root::new("lap-ac");
        r.put("sys/class/power_supply/BAT1/type", "Battery\n");
        r.put("sys/class/power_supply/BAT1/status", "Charging\n");
        r.put("sys/class/power_supply/ADP1/type", "Mains\n");
        r.put("sys/class/power_supply/ADP1/online", "1\n");
        assert_eq!(form_factor_at(&r.0), FormFactor::LaptopAc);
        // Plugged in but full and "Discharging"-reporting firmware: AC wins.
        r.put("sys/class/power_supply/BAT1/status", "Discharging\n");
        assert_eq!(form_factor_at(&r.0), FormFactor::LaptopAc);
        r.put("sys/class/power_supply/ADP1/online", "0\n");
        assert_eq!(form_factor_at(&r.0), FormFactor::LaptopBattery);

        // No battery reported, but a notebook chassis.
        let r = Root::new("chassis");
        r.put("sys/class/dmi/id/chassis_type", "10\n");
        assert_eq!(form_factor_at(&r.0), FormFactor::LaptopAc);
    }

    #[test]
    fn plan_answers_and_dry_run() {
        assert_eq!(parse_plan_answer(r#"{"plan":"balanced","vendor":"amd","level":"auto","cards":["card1"]}"#), Some(Ok("GPU performance level set to auto.".into())));
        assert!(parse_plan_answer(r#"{"skipped":true,"reason":"custom_override_active"}"#).unwrap().unwrap_err().contains("Reset to Stock"));
        assert!(parse_plan_answer(r#"{"skipped":true,"reason":"no_supported_gpu"}"#).unwrap().is_err());
        assert!(parse_plan_answer("nope").is_none());
        assert!(apply_power_plan("turbo-ultra").is_err());
        if backends::is_sandboxed() {
            assert!(apply_power_plan("balanced").unwrap().starts_with("Dry-run:"));
        }
        assert_eq!(pci_ids_lookup("10de  NVIDIA\n\t2782  AD104 [GeForce RTX 4070 Ti]\n", 0x10de, 0x2782).as_deref(), Some("GeForce RTX 4070 Ti"));
        assert_eq!(pci_ids_lookup("8086  Intel\n\ta7a0  Raptor Lake-P [Iris Xe Graphics]\n", 0x8086, 0xa7a0).as_deref(), Some("Iris Xe Graphics"));
        assert_eq!(pci_ids_lookup("8086  Intel\n\t1234  Plain name\n10de  N\n", 0x8086, 0x1234).as_deref(), Some("Plain name"));
        assert_eq!(pci_ids_lookup("8086  Intel\n10de  N\n\t1234  Other\n", 0x8086, 0x1234), None, "wrong vendor block");
    }

    #[test]
    fn selection_falls_back_to_default() {
        let st = sample_hybrid();
        assert_eq!(st.selected(None).unwrap().0, 0);
        assert_eq!(st.selected(Some(2)).unwrap().0, 2);
        assert_eq!(st.selected(Some(9)).unwrap().0, 0, "out of range: the default");
        assert_eq!(st.gpus[1].card.pill_label(), "NVIDIA Discrete · sleeping");
        assert!(!st.nvidia_awake());
    }
}
