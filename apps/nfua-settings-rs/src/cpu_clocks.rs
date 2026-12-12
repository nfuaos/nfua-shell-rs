//! Settings → System → Performance → CPU Clocks & Downclock Control.
//!
//! Reads: `io.github.nfuaos.Gpu1.GetCpuClockInfo()` (JSON) when the helper has it; otherwise (an
//! older helper, none at all, or a bad answer) straight from `/sys/devices/system/cpu/cpu*/cpufreq`
//! and `/proc/cpuinfo`, read-only, so live MHz, driver, governor, EPP, Turbo and a firmware-locked
//! CPU always show. Write: `SetCpuClockPolicy(mode, min_floor_mhz, max_cap_mhz, governor, epp,
//! turbo_on, persist)` (polkit; the caller runs it off the UI thread). Every writer dry-runs in test /
//! automation sessions.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::backends;
use crate::gpu_clocks::{unwrap_gvariant_string, GPU1_DEST, GPU1_PATH};
use crate::gpu_tuning::{self, FormFactor};
use crate::sys_backends::run_capture;

/// The floor / cap nudge buttons.
pub const CPU_STEP_MHZ: u32 = 100;

pub const LOCKED_NOTE: &str = "Locked in BIOS/firmware — OS frequency scaling is bypassed cleanly.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuMode {
    /// The driver's defaults (Reset to Stock); not one of the preset pills.
    Stock,
    PowerSaver,
    Balanced,
    High,
    Max,
    Custom,
}

impl CpuMode {
    pub const ALL: [CpuMode; 5] = [CpuMode::PowerSaver, CpuMode::Balanced, CpuMode::High, CpuMode::Max, CpuMode::Custom];

    pub fn as_str(self) -> &'static str {
        match self {
            CpuMode::Stock => "stock",
            CpuMode::PowerSaver => "power-saver",
            CpuMode::Balanced => "balanced",
            CpuMode::High => "high",
            CpuMode::Max => "max",
            CpuMode::Custom => "custom",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "stock" => Some(CpuMode::Stock),
            "power-saver" | "powersaver" => Some(CpuMode::PowerSaver),
            "balanced" | "snappy" => Some(CpuMode::Balanced),
            "high" | "performance" => Some(CpuMode::High),
            "max" | "max-performance" => Some(CpuMode::Max),
            "custom" => Some(CpuMode::Custom),
            _ => None,
        }
    }

    pub fn button_label(self) -> &'static str {
        match self {
            CpuMode::Stock => "Stock",
            CpuMode::PowerSaver => "Power Saver",
            CpuMode::Balanced => "Balanced Snappy (~45% floor)",
            CpuMode::High => "High Perf (~65% floor)",
            CpuMode::Max => "Max Perf (Zero Downclock)",
            CpuMode::Custom => "Custom",
        }
    }

    /// The floor as a share of the hardware maximum (None = the hardware minimum).
    fn floor_pct(self) -> Option<u32> {
        match self {
            CpuMode::Balanced => Some(45),
            CpuMode::High => Some(65),
            CpuMode::Max => Some(100),
            _ => None,
        }
    }
}

/// What the CPU reports (helper JSON or sysfs).
#[derive(Debug, Clone, PartialEq)]
pub struct CpuClockInfo {
    /// The OS can change the clocks (a cpufreq driver with a real range).
    pub available: bool,
    pub bios_locked_note: String,
    pub model: String,
    pub driver: String,
    pub cpu_count: u32,
    pub hw_min_mhz: u32,
    pub hw_max_mhz: u32,
    /// The current `scaling_min_freq` / `scaling_max_freq`.
    pub cur_min_mhz: u32,
    pub cur_max_mhz: u32,
    /// Live clocks across the cores.
    pub cur_mhz_min: u32,
    pub cur_mhz_avg: u32,
    pub cur_mhz_max: u32,
    pub governor: String,
    pub available_governors: Vec<String>,
    pub epp: String,
    pub available_epp: Vec<String>,
    pub turbo_supported: bool,
    pub turbo_on: bool,
    pub form_factor: FormFactor,
    pub mode: CpuMode,
    /// The saved policy (0 = stock).
    pub min_floor_mhz: u32,
    pub max_cap_mhz: u32,
    pub follow_power_plan: bool,
    pub boot_persisted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuSource {
    Helper,
    Sysfs,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CpuClocksState {
    pub info: CpuClockInfo,
    pub source: CpuSource,
}

impl CpuClocksState {
    /// The helper answered `GetCpuClockInfo`: Apply can work.
    pub fn can_write(&self) -> bool {
        self.source == CpuSource::Helper && self.info.available
    }
}

// ---------------------------------------------------------------------------
// Helper JSON
// ---------------------------------------------------------------------------

fn f(o: &Map<String, Value>, k: &str) -> Option<f64> {
    match o.get(k)? {
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite() && *v >= 0.0),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0),
        _ => None,
    }
}

fn u(o: &Map<String, Value>, k: &str) -> u32 {
    f(o, k).map(|v| v.round().min(f64::from(u32::MAX)) as u32).unwrap_or(0)
}

fn b(o: &Map<String, Value>, k: &str) -> bool {
    match o.get(k) {
        Some(Value::Bool(v)) => *v,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(Value::String(s)) => matches!(s.trim(), "1" | "true" | "yes"),
        _ => false,
    }
}

fn s(o: &Map<String, Value>, k: &str) -> String {
    o.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn strs(o: &Map<String, Value>, k: &str) -> Vec<String> {
    match o.get(k) {
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
        Some(Value::String(t)) => t.split_whitespace().map(str::to_string).collect(),
        _ => Vec::new(),
    }
}

fn parse_form_factor(o: &Map<String, Value>) -> FormFactor {
    let t = s(o, "form_factor").to_ascii_lowercase();
    if b(o, "on_battery") || t.contains("battery") {
        FormFactor::LaptopBattery
    } else if t.contains("laptop") {
        FormFactor::LaptopAc
    } else {
        FormFactor::DesktopAc
    }
}

/// `GetCpuClockInfo()`'s JSON. None = not an object.
pub fn parse_cpu_clock_info(json_text: &str) -> Option<CpuClockInfo> {
    let v: Value = serde_json::from_str(json_text.trim()).ok()?;
    let o = v.as_object()?;
    let hw_max = u(o, "hw_max_mhz");
    let hw_min = u(o, "hw_min_mhz").min(hw_max);
    let available = b(o, "available") && hw_max > hw_min;
    let mut note = s(o, "bios_locked_note");
    if !available && note.is_empty() {
        note = LOCKED_NOTE.into();
    }
    Some(CpuClockInfo {
        available,
        bios_locked_note: note,
        model: s(o, "model"),
        driver: s(o, "driver"),
        cpu_count: u(o, "cpu_count"),
        hw_min_mhz: hw_min,
        hw_max_mhz: hw_max,
        cur_min_mhz: u(o, "cur_min_mhz"),
        cur_max_mhz: u(o, "cur_max_mhz"),
        cur_mhz_min: u(o, "cur_mhz_min"),
        cur_mhz_avg: u(o, "cur_mhz_avg"),
        cur_mhz_max: u(o, "cur_mhz_max"),
        governor: s(o, "governor"),
        available_governors: strs(o, "available_governors"),
        epp: s(o, "epp"),
        available_epp: strs(o, "available_epp"),
        turbo_supported: b(o, "turbo_supported"),
        turbo_on: b(o, "turbo_on"),
        form_factor: parse_form_factor(o),
        mode: CpuMode::parse(&s(o, "mode")).unwrap_or(CpuMode::Stock),
        min_floor_mhz: u(o, "min_floor_mhz"),
        max_cap_mhz: u(o, "max_cap_mhz"),
        follow_power_plan: b(o, "follow_power_plan"),
        boot_persisted: b(o, "boot_persisted"),
    })
}

// ---------------------------------------------------------------------------
// Direct sysfs fallback (read-only)
// ---------------------------------------------------------------------------

fn text(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

fn khz_to_mhz(p: &Path) -> Option<u32> {
    text(p)?.parse::<u64>().ok().map(|k| ((k + 500) / 1000) as u32)
}

fn cpu_dirs(root: &Path) -> Vec<PathBuf> {
    let mut v: Vec<(u32, PathBuf)> = fs::read_dir(root.join("sys/devices/system/cpu"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let idx = n.strip_prefix("cpu")?.parse::<u32>().ok()?;
            Some((idx, e.path()))
        })
        .collect();
    v.sort_by_key(|(i, _)| *i);
    v.into_iter().map(|(_, p)| p).collect()
}

/// `model name` and every `cpu MHz` of `/proc/cpuinfo`.
pub fn parse_proc_cpuinfo(s: &str) -> (String, Vec<u32>) {
    let mut model = String::new();
    let mut mhz = Vec::new();
    for line in s.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        match k.trim() {
            "model name" if model.is_empty() => model = v.trim().to_string(),
            "cpu MHz" => {
                if let Ok(f) = v.trim().parse::<f64>() {
                    if f.is_finite() && f > 0.0 {
                        mhz.push(f.round() as u32);
                    }
                }
            }
            _ => {}
        }
    }
    (model, mhz)
}

fn spread(v: &[u32]) -> (u32, u32, u32) {
    if v.is_empty() {
        return (0, 0, 0);
    }
    let sum: u64 = v.iter().map(|x| u64::from(*x)).sum();
    let avg = ((sum + v.len() as u64 / 2) / v.len() as u64) as u32;
    (*v.iter().min().unwrap_or(&0), avg, *v.iter().max().unwrap_or(&0))
}

/// Read the CPU straight from `root` (sysfs + `/proc/cpuinfo`); nothing is written.
pub fn read_sysfs_at(root: &Path) -> CpuClockInfo {
    let (model, proc_mhz) = parse_proc_cpuinfo(&text(&root.join("proc/cpuinfo")).unwrap_or_default());
    let cpus = cpu_dirs(root);
    let online = |d: &Path| text(&d.join("online")).is_none_or(|t| t == "1");
    let freq_dirs: Vec<PathBuf> = cpus
        .iter()
        .filter(|d| online(d))
        .map(|d| d.join("cpufreq"))
        .filter(|d| d.join("scaling_driver").is_file() || d.join("cpuinfo_max_freq").is_file())
        .collect();
    let cpu_count = if cpus.is_empty() { proc_mhz.len() as u32 } else { cpus.iter().filter(|d| online(d)).count() as u32 };
    let first = freq_dirs.first();
    let get = |name: &str| first.and_then(|d| text(&d.join(name))).unwrap_or_default();
    let mhz_of = |name: &str| first.and_then(|d| khz_to_mhz(&d.join(name))).unwrap_or(0);
    let hw_min = mhz_of("cpuinfo_min_freq");
    let hw_max = mhz_of("cpuinfo_max_freq");
    let live: Vec<u32> = {
        let v: Vec<u32> = freq_dirs.iter().filter_map(|d| khz_to_mhz(&d.join("scaling_cur_freq"))).filter(|m| *m > 0).collect();
        if v.is_empty() {
            proc_mhz.clone()
        } else {
            v
        }
    };
    let (lo, avg, hi) = spread(&live);

    let cpu_root = root.join("sys/devices/system/cpu");
    let (turbo_supported, turbo_on) = if let Some(t) = text(&cpu_root.join("intel_pstate/no_turbo")) {
        (true, t == "0")
    } else if let Some(t) = text(&cpu_root.join("cpufreq/boost")) {
        (true, t == "1")
    } else if let Some(t) = first.and_then(|d| text(&d.join("boost"))) {
        (true, t == "1")
    } else {
        (false, false)
    };
    let available = first.is_some() && hw_max > hw_min;
    let driver = get("scaling_driver");
    let note = if available {
        String::new()
    } else if first.is_none() {
        LOCKED_NOTE.to_string()
    } else {
        format!("{LOCKED_NOTE} ({} reports one fixed clock.)", if driver.is_empty() { "The driver".into() } else { driver.clone() })
    };
    let words = |name: &str| get(name).split_whitespace().map(str::to_string).collect::<Vec<_>>();
    CpuClockInfo {
        available,
        bios_locked_note: note,
        model,
        driver,
        cpu_count,
        hw_min_mhz: hw_min.min(hw_max),
        hw_max_mhz: hw_max,
        cur_min_mhz: mhz_of("scaling_min_freq"),
        cur_max_mhz: mhz_of("scaling_max_freq"),
        cur_mhz_min: lo,
        cur_mhz_avg: avg,
        cur_mhz_max: hi,
        governor: get("scaling_governor"),
        available_governors: words("scaling_available_governors"),
        epp: get("energy_performance_preference"),
        available_epp: words("energy_performance_available_preferences"),
        turbo_supported,
        turbo_on,
        form_factor: gpu_tuning::form_factor_at(root),
        mode: CpuMode::Stock,
        min_floor_mhz: 0,
        max_cap_mhz: 0,
        follow_power_plan: false,
        boot_persisted: false,
    }
}

/// The helper's answer when it has one (a model / live MHz it left out is filled from sysfs).
pub fn combine(helper: Option<CpuClockInfo>, sysfs: impl FnOnce() -> CpuClockInfo) -> CpuClocksState {
    let fallback = sysfs();
    match helper {
        Some(mut h) => {
            if h.model.is_empty() {
                h.model = fallback.model.clone();
            }
            if h.cur_mhz_avg == 0 {
                (h.cur_mhz_min, h.cur_mhz_avg, h.cur_mhz_max) = (fallback.cur_mhz_min, fallback.cur_mhz_avg, fallback.cur_mhz_max);
            }
            if h.cpu_count == 0 {
                h.cpu_count = fallback.cpu_count;
            }
            CpuClocksState { info: h, source: CpuSource::Helper }
        }
        None => CpuClocksState { info: fallback, source: CpuSource::Sysfs },
    }
}

fn gdbus_args(method: &str, timeout_s: u32) -> Vec<String> {
    vec![
        "call".into(),
        "--system".into(),
        "--timeout".into(),
        timeout_s.to_string(),
        "--dest".into(),
        GPU1_DEST.into(),
        "--object-path".into(),
        GPU1_PATH.into(),
        "--method".into(),
        format!("{GPU1_DEST}.{method}"),
    ]
}

fn helper_info() -> Option<CpuClockInfo> {
    let args = gdbus_args("GetCpuClockInfo", 5);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (rc, out, _) = run_capture("gdbus", &refs)?;
    if rc != 0 {
        return None;
    }
    parse_cpu_clock_info(&unwrap_gvariant_string(&out)?)
}

/// Read everything (runs gdbus: call off the UI thread).
pub fn load() -> CpuClocksState {
    combine(helper_info(), || read_sysfs_at(&gpu_tuning::sys_root()))
}

// ---------------------------------------------------------------------------
// Draft
// ---------------------------------------------------------------------------

/// `(mode, min_floor_mhz, max_cap_mhz, governor, epp, turbo_on, persist)` as `SetCpuClockPolicy` takes it.
pub type CpuRequest = (CpuMode, u32, u32, String, String, bool, bool);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuDraft {
    pub mode: CpuMode,
    pub floor: u32,
    pub cap: u32,
    pub governor: String,
    pub epp: String,
    pub turbo: bool,
    pub persist: bool,
}

fn round100(v: u32) -> u32 {
    (v + 50) / 100 * 100
}

/// The first of `prefs` the CPU offers, else `current`.
fn pick(avail: &[String], prefs: &[&str], current: &str) -> String {
    prefs
        .iter()
        .find(|p| avail.iter().any(|a| a == *p))
        .map(|p| p.to_string())
        .unwrap_or_else(|| current.to_string())
}

impl CpuDraft {
    /// The draft matching what is applied now.
    pub fn from_info(c: &CpuClockInfo) -> Self {
        let floor = if c.min_floor_mhz > 0 { c.min_floor_mhz } else if c.cur_min_mhz > 0 { c.cur_min_mhz } else { c.hw_min_mhz };
        let cap = if c.max_cap_mhz > 0 { c.max_cap_mhz } else if c.cur_max_mhz > 0 { c.cur_max_mhz } else { c.hw_max_mhz };
        Self {
            mode: c.mode,
            floor: floor.clamp(c.hw_min_mhz, c.hw_max_mhz.max(c.hw_min_mhz)),
            cap: cap.clamp(c.hw_min_mhz, c.hw_max_mhz.max(c.hw_min_mhz)),
            governor: c.governor.clone(),
            epp: c.epp.clone(),
            turbo: if c.turbo_supported { c.turbo_on } else { false },
            persist: c.boot_persisted,
        }
    }

    /// What `mode` resolves to on this CPU: `(floor, cap, governor, epp, turbo)`.
    pub fn resolve(&self, c: &CpuClockInfo) -> (u32, u32, String, String, bool) {
        let (lo, hi) = (c.hw_min_mhz, c.hw_max_mhz.max(c.hw_min_mhz));
        let floor_of = |pct: Option<u32>| match pct {
            Some(100) => hi,
            Some(p) => round100(hi.saturating_mul(p) / 100).clamp(lo, hi),
            None => lo,
        };
        let g = &c.available_governors;
        let e = &c.available_epp;
        match self.mode {
            CpuMode::Custom => {
                let cap = self.cap.clamp(lo, hi);
                (self.floor.clamp(lo, cap), cap, self.governor.clone(), self.epp.clone(), self.turbo && c.turbo_supported)
            }
            CpuMode::Stock => (
                lo,
                hi,
                pick(g, &["schedutil", "powersave", "ondemand"], &c.governor),
                pick(e, &["balance_performance", "default"], &c.epp),
                c.turbo_supported,
            ),
            CpuMode::PowerSaver => (
                lo,
                hi,
                pick(g, &["powersave", "schedutil", "conservative"], &c.governor),
                pick(e, &["power", "balance_power"], &c.epp),
                false,
            ),
            CpuMode::Balanced => (
                floor_of(self.mode.floor_pct()),
                hi,
                pick(g, &["schedutil", "powersave", "ondemand"], &c.governor),
                pick(e, &["balance_performance", "default"], &c.epp),
                c.turbo_supported,
            ),
            CpuMode::High => (
                floor_of(self.mode.floor_pct()),
                hi,
                pick(g, &["schedutil", "powersave", "ondemand"], &c.governor),
                pick(e, &["performance", "balance_performance"], &c.epp),
                c.turbo_supported,
            ),
            CpuMode::Max => (hi, hi, pick(g, &["performance"], &c.governor), pick(e, &["performance"], &c.epp), c.turbo_supported),
        }
    }

    /// The call this draft makes.
    pub fn request(&self, c: &CpuClockInfo) -> CpuRequest {
        let (floor, cap, gov, epp, turbo) = self.resolve(c);
        (self.mode, floor, cap, gov, epp, turbo, self.persist)
    }

    pub fn differs(&self, c: &CpuClockInfo) -> bool {
        self.request(c) != Self::from_info(c).request(c)
    }

    /// Start Custom from what the current preset shows.
    fn switch_to_custom(&mut self, c: &CpuClockInfo) {
        if self.mode != CpuMode::Custom {
            let (floor, cap, gov, epp, turbo) = self.resolve(c);
            *self = CpuDraft { mode: CpuMode::Custom, floor, cap, governor: gov, epp, turbo, persist: self.persist };
        }
    }

    pub fn set_floor(&mut self, c: &CpuClockInfo, v: u32) {
        self.switch_to_custom(c);
        self.floor = v.clamp(c.hw_min_mhz, c.hw_max_mhz.max(c.hw_min_mhz));
        self.cap = self.cap.max(self.floor);
    }

    pub fn set_cap(&mut self, c: &CpuClockInfo, v: u32) {
        self.switch_to_custom(c);
        self.cap = v.clamp(c.hw_min_mhz, c.hw_max_mhz.max(c.hw_min_mhz));
        self.floor = self.floor.min(self.cap);
    }

    pub fn nudge_floor(&mut self, c: &CpuClockInfo, up: bool) {
        let cur = self.resolve(c).0;
        self.set_floor(c, if up { cur.saturating_add(CPU_STEP_MHZ) } else { cur.saturating_sub(CPU_STEP_MHZ) });
    }

    pub fn nudge_cap(&mut self, c: &CpuClockInfo, up: bool) {
        let cur = self.resolve(c).1;
        self.set_cap(c, if up { cur.saturating_add(CPU_STEP_MHZ) } else { cur.saturating_sub(CPU_STEP_MHZ) });
    }

    pub fn set_governor(&mut self, c: &CpuClockInfo, g: &str) {
        self.switch_to_custom(c);
        self.governor = g.to_string();
    }

    pub fn set_epp(&mut self, c: &CpuClockInfo, e: &str) {
        self.switch_to_custom(c);
        self.epp = e.to_string();
    }

    pub fn toggle_turbo(&mut self, c: &CpuClockInfo) {
        let on = self.resolve(c).4;
        self.switch_to_custom(c);
        self.turbo = !on;
    }

    /// Stock: the hardware range, the driver's default governor / EPP, Turbo on, no boot step.
    pub fn stock(c: &CpuClockInfo) -> Self {
        let mut d = CpuDraft { mode: CpuMode::Stock, persist: false, ..Self::from_info(c) };
        let (floor, cap, gov, epp, turbo) = d.resolve(c);
        (d.floor, d.cap, d.governor, d.epp, d.turbo) = (floor, cap, gov, epp, turbo);
        d
    }
}

// ---------------------------------------------------------------------------
// Text and the writer
// ---------------------------------------------------------------------------

pub fn telemetry_rows(st: &CpuClocksState) -> Vec<(&'static str, String)> {
    let c = &st.info;
    let model = if c.model.is_empty() { "Processor".to_string() } else { c.model.clone() };
    if !c.available {
        let clock = if c.cur_mhz_avg > 0 {
            if c.cur_mhz_max.saturating_sub(c.cur_mhz_min) <= 25 {
                format!("{} MHz", round_fixed(c.cur_mhz_avg))
            } else {
                format!("{} MHz (min {} · max {})", c.cur_mhz_avg, c.cur_mhz_min, c.cur_mhz_max)
            }
        } else {
            "—".into()
        };
        let mut rows = vec![
            ("CPU Model", model),
            ("Live Fixed Clock", if c.cpu_count > 0 { format!("{clock} · {} cores", c.cpu_count) } else { clock }),
            ("Status", c.bios_locked_note.clone()),
        ];
        if !c.driver.is_empty() {
            rows.push(("Driver", c.driver.clone()));
        }
        rows.push(("Profile", c.form_factor.label().into()));
        return rows;
    }
    let mut rows = vec![
        ("CPU Model", model),
        (
            "Driver · Cores",
            format!("{} · {} cores", if c.driver.is_empty() { "cpufreq" } else { &c.driver }, c.cpu_count),
        ),
        ("Live MHz", format!("{} / {} / {} MHz (min / avg / max)", c.cur_mhz_min, c.cur_mhz_avg, c.cur_mhz_max)),
        (
            "Range",
            format!("hardware {} – {} MHz · now {} – {} MHz", c.hw_min_mhz, c.hw_max_mhz, c.cur_min_mhz, c.cur_max_mhz),
        ),
    ];
    let gov = if c.governor.is_empty() { "—" } else { &c.governor };
    let epp = if c.epp.is_empty() { "not exposed" } else { &c.epp };
    let turbo = match (c.turbo_supported, c.turbo_on) {
        (false, _) => "not exposed",
        (true, true) => "On",
        (true, false) => "Off",
    };
    rows.push(("Governor · EPP · Turbo", format!("{gov} · {epp} · Turbo {turbo}")));
    let mut prof = vec![c.form_factor.label().to_string(), mode_short(c.mode).to_string()];
    prof.push(if c.boot_persisted { "Boot enabled (AC only)".into() } else { "Not applied at boot".into() });
    rows.push(("Profile", prof.join(" · ")));
    if st.source == CpuSource::Sysfs {
        rows.push(("Source", "sysfs, read-only (the helper does not report CPU clocks yet)".into()));
    }
    rows
}

fn mode_short(m: CpuMode) -> &'static str {
    match m {
        CpuMode::Stock => "Stock",
        CpuMode::PowerSaver => "Power Saver",
        CpuMode::Balanced => "Balanced Snappy",
        CpuMode::High => "High Perf",
        CpuMode::Max => "Max Perf",
        CpuMode::Custom => "Custom",
    }
}

/// 3997.8 MHz → 4000 MHz: a firmware-pinned clock shown as it is set.
fn round_fixed(v: u32) -> u32 {
    let r = round100(v);
    if r.abs_diff(v) <= 10 {
        r
    } else {
        v
    }
}

pub fn describe_request(r: &CpuRequest) -> String {
    let (mode, floor, cap, gov, epp, turbo, persist) = r;
    let mut s = format!("{}: {floor} – {cap} MHz", mode_short(*mode));
    if !gov.is_empty() {
        s.push_str(&format!(", {gov}"));
    }
    if !epp.is_empty() {
        s.push_str(&format!(", EPP {epp}"));
    }
    s.push_str(if *turbo { ", Turbo on" } else { ", Turbo off" });
    if *persist {
        s.push_str(", at boot (AC only)");
    }
    s
}

/// `SetCpuClockPolicy` through the helper (polkit may ask: blocks, run in a thread).
pub fn set_cpu_clock_policy(r: &CpuRequest) -> Result<String, String> {
    let (mode, floor, cap, gov, epp, turbo, persist) = r;
    if backends::is_sandboxed() {
        return Ok(format!(
            "Dry-run: would call {GPU1_DEST}.SetCpuClockPolicy('{}', {floor}, {cap}, '{gov}', '{epp}', {turbo}, {persist})",
            mode.as_str()
        ));
    }
    let mut args = gdbus_args("SetCpuClockPolicy", 180);
    args.push(format!("'{}'", mode.as_str()));
    args.push(floor.to_string());
    args.push(cap.to_string());
    args.push(format!("'{}'", gov.replace('\'', "")));
    args.push(format!("'{}'", epp.replace('\'', "")));
    args.push(turbo.to_string());
    args.push(persist.to_string());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let Some((rc, out, err)) = run_capture("gdbus", &refs) else {
        return Err("gdbus is not installed".into());
    };
    if rc != 0 {
        let src = if err.trim().is_empty() { &out } else { &err };
        let line = src.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        let line = line.rsplit("GDBus.Error:").next().unwrap_or(line).trim();
        let hint = if line.contains("UnknownMethod") || line.contains("No such method") {
            " (the installed helper is older: update it to change CPU clocks)"
        } else if line.contains("ServiceUnknown") || line.contains("not provided by any .service") {
            " (the helper is not installed)"
        } else if line.contains("NotAuthorized") || line.contains("dismissed") {
            " (authentication was cancelled)"
        } else {
            ""
        };
        return Err(format!("CPU clocks: {}{hint}", if line.is_empty() { "failed" } else { line }));
    }
    match unwrap_gvariant_string(&out).as_deref().and_then(crate::gpu_clocks::parse_set_answer) {
        Some(Ok(m)) if m == "GPU clocks applied." => Ok(format!("CPU clocks applied — {}.", describe_request(r))),
        Some(res) => res,
        None => Ok(format!("CPU clocks applied — {}.", describe_request(r))),
    }
}

/// Filled-in states for render tests: an unlocked `amd-pstate-epp` CPU and a firmware-locked one.
#[cfg(test)]
pub(crate) fn sample_unlocked() -> CpuClocksState {
    combine(parse_cpu_clock_info(tests::UNLOCKED_JSON), CpuClockInfo::locked_sample)
}

#[cfg(test)]
pub(crate) fn sample_locked() -> CpuClocksState {
    CpuClocksState { info: CpuClockInfo::locked_sample(), source: CpuSource::Sysfs }
}

#[cfg(test)]
impl CpuClockInfo {
    fn locked_sample() -> Self {
        CpuClockInfo {
            available: false,
            bios_locked_note: LOCKED_NOTE.into(),
            model: "Test CPU 16-Core Processor".into(),
            driver: String::new(),
            cpu_count: 16,
            hw_min_mhz: 0,
            hw_max_mhz: 0,
            cur_min_mhz: 0,
            cur_max_mhz: 0,
            cur_mhz_min: 3996,
            cur_mhz_avg: 3998,
            cur_mhz_max: 4001,
            governor: String::new(),
            available_governors: Vec::new(),
            epp: String::new(),
            available_epp: Vec::new(),
            turbo_supported: false,
            turbo_on: false,
            form_factor: FormFactor::DesktopAc,
            mode: CpuMode::Stock,
            min_floor_mhz: 0,
            max_cap_mhz: 0,
            follow_power_plan: false,
            boot_persisted: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) const UNLOCKED_JSON: &str = r#"{
        "available": true, "bios_locked_note": "", "driver": "amd-pstate-epp", "cpu_count": 16,
        "hw_min_mhz": 400, "hw_max_mhz": 5000, "cur_min_mhz": 400, "cur_max_mhz": 5000,
        "cur_mhz_min": 550, "cur_mhz_avg": 1800, "cur_mhz_max": 4900,
        "governor": "powersave", "available_governors": ["performance", "powersave"],
        "epp": "balance_performance", "available_epp": ["default", "performance", "balance_performance", "balance_power", "power"],
        "turbo_supported": true, "turbo_on": true, "form_factor": "Desktop (AC)", "on_battery": false,
        "mode": "balanced", "min_floor_mhz": 2300, "max_cap_mhz": 5000, "follow_power_plan": true, "boot_persisted": true
    }"#;

    struct Root(PathBuf);

    impl Root {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("nfua-cpuclk-{tag}-{}-{:?}", std::process::id(), std::thread::current().id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Root(p)
        }
        fn put(&self, rel: &str, body: &str) {
            let f = self.0.join(rel);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, body).unwrap();
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn helper_json_parses() {
        let c = parse_cpu_clock_info(UNLOCKED_JSON).unwrap();
        assert!(c.available && c.bios_locked_note.is_empty());
        assert_eq!((c.driver.as_str(), c.cpu_count, c.hw_min_mhz, c.hw_max_mhz), ("amd-pstate-epp", 16, 400, 5000));
        assert_eq!((c.cur_mhz_min, c.cur_mhz_avg, c.cur_mhz_max), (550, 1800, 4900));
        assert_eq!(c.available_governors, vec!["performance", "powersave"]);
        assert_eq!(c.available_epp.len(), 5);
        assert!(c.turbo_supported && c.turbo_on && c.follow_power_plan && c.boot_persisted);
        assert_eq!((c.mode, c.min_floor_mhz, c.max_cap_mhz), (CpuMode::Balanced, 2300, 5000));
        assert_eq!(c.form_factor, FormFactor::DesktopAc);

        let locked = parse_cpu_clock_info(r#"{"available": false, "cpu_count": 16, "cur_mhz_avg": 3998, "on_battery": true}"#).unwrap();
        assert!(!locked.available);
        assert_eq!(locked.bios_locked_note, LOCKED_NOTE, "a default note");
        assert_eq!(locked.form_factor, FormFactor::LaptopBattery);
        let fake = parse_cpu_clock_info(r#"{"available": true, "hw_min_mhz": 4000, "hw_max_mhz": 4000}"#).unwrap();
        assert!(!fake.available, "no range: nothing to tune");
        assert!(parse_cpu_clock_info("nope").is_none());
        assert!(parse_cpu_clock_info("[]").is_none());
    }

    #[test]
    fn sysfs_unlocked_amd_pstate_epp() {
        let r = Root::new("epp");
        r.put("proc/cpuinfo", "processor\t: 0\nmodel name\t: Test Ryzen CPU\ncpu MHz\t\t: 550.000\n\nprocessor\t: 1\nmodel name\t: Test Ryzen CPU\ncpu MHz\t\t: 4900.120\n");
        for (i, cur) in [(0, "550000"), (1, "4900000")] {
            let d = format!("sys/devices/system/cpu/cpu{i}/cpufreq");
            r.put(&format!("{d}/scaling_driver"), "amd-pstate-epp\n");
            r.put(&format!("{d}/cpuinfo_min_freq"), "400000\n");
            r.put(&format!("{d}/cpuinfo_max_freq"), "5000000\n");
            r.put(&format!("{d}/scaling_min_freq"), "400000\n");
            r.put(&format!("{d}/scaling_max_freq"), "5000000\n");
            r.put(&format!("{d}/scaling_cur_freq"), &format!("{cur}\n"));
            r.put(&format!("{d}/scaling_governor"), "powersave\n");
            r.put(&format!("{d}/scaling_available_governors"), "performance powersave\n");
            r.put(&format!("{d}/energy_performance_preference"), "balance_performance\n");
            r.put(&format!("{d}/energy_performance_available_preferences"), "default performance balance_performance balance_power power \n");
        }
        r.put("sys/devices/system/cpu/cpu1/online", "1\n");
        r.put("sys/devices/system/cpu/cpufreq/boost", "1\n");
        let c = read_sysfs_at(&r.0);
        assert!(c.available && c.bios_locked_note.is_empty());
        assert_eq!((c.model.as_str(), c.driver.as_str(), c.cpu_count), ("Test Ryzen CPU", "amd-pstate-epp", 2));
        assert_eq!((c.hw_min_mhz, c.hw_max_mhz, c.cur_min_mhz, c.cur_max_mhz), (400, 5000, 400, 5000));
        assert_eq!((c.cur_mhz_min, c.cur_mhz_avg, c.cur_mhz_max), (550, 2725, 4900));
        assert_eq!((c.governor.as_str(), c.epp.as_str()), ("powersave", "balance_performance"));
        assert_eq!(c.available_epp, vec!["default", "performance", "balance_performance", "balance_power", "power"]);
        assert!(c.turbo_supported && c.turbo_on);
        assert_eq!(c.form_factor, FormFactor::DesktopAc);

        // Intel: no_turbo = 1 means Turbo off.
        r.put("sys/devices/system/cpu/intel_pstate/no_turbo", "1\n");
        let c = read_sysfs_at(&r.0);
        assert!(c.turbo_supported && !c.turbo_on);

        let st = combine(None, || c.clone());
        assert_eq!(st.source, CpuSource::Sysfs);
        assert!(!st.can_write(), "sysfs is read-only");
        let rows = telemetry_rows(&st);
        assert!(rows.iter().any(|(k, v)| *k == "Live MHz" && v == "550 / 2725 / 4900 MHz (min / avg / max)"));
        assert!(rows.iter().any(|(k, v)| *k == "Governor · EPP · Turbo" && v == "powersave · balance_performance · Turbo Off"));
        assert!(rows.iter().any(|(k, _)| *k == "Source"));
    }

    #[test]
    fn sysfs_bios_locked_cpu() {
        let r = Root::new("locked");
        let mut info = String::new();
        for (i, mhz) in ["3997.796", "3998.100", "4001.000"].iter().enumerate() {
            info.push_str(&format!("processor\t: {i}\nmodel name\t: Test CPU 16-Core Processor\ncpu MHz\t\t: {mhz}\n\n"));
        }
        r.put("proc/cpuinfo", &info);
        for i in 0..3 {
            r.put(&format!("sys/devices/system/cpu/cpu{i}/topology/core_id"), &format!("{i}\n"));
        }
        let c = read_sysfs_at(&r.0);
        assert!(!c.available);
        assert_eq!(c.bios_locked_note, LOCKED_NOTE);
        assert_eq!((c.cpu_count, c.cur_mhz_min, c.cur_mhz_max), (3, 3998, 4001));
        assert!(!c.turbo_supported);
        let st = combine(None, || c.clone());
        let rows = telemetry_rows(&st);
        let get = |k: &str| rows.iter().find(|(kk, _)| *kk == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(get("CPU Model"), "Test CPU 16-Core Processor");
        assert_eq!(get("Live Fixed Clock"), "4000 MHz · 3 cores");
        assert_eq!(get("Status"), LOCKED_NOTE);
        assert_eq!(get("Profile"), "Desktop (AC)");

        // A driver with one fixed step is locked too.
        r.put("sys/devices/system/cpu/cpu0/cpufreq/scaling_driver", "acpi-cpufreq\n");
        r.put("sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_min_freq", "4000000\n");
        r.put("sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq", "4000000\n");
        let c = read_sysfs_at(&r.0);
        assert!(!c.available && c.bios_locked_note.contains("acpi-cpufreq"));

        // The helper's answer wins but borrows a model it left out.
        let st = combine(parse_cpu_clock_info(UNLOCKED_JSON), || c.clone());
        assert_eq!(st.source, CpuSource::Helper);
        assert!(st.can_write());
        assert_eq!(st.info.model, "Test CPU 16-Core Processor");
    }

    #[test]
    fn presets_and_draft() {
        let c = parse_cpu_clock_info(UNLOCKED_JSON).unwrap();
        let cur = CpuDraft::from_info(&c);
        assert_eq!(cur.request(&c), (CpuMode::Balanced, 2300, 5000, "powersave".into(), "balance_performance".into(), true, true));
        assert!(!cur.differs(&c));
        let mut d = cur.clone();
        d.mode = CpuMode::High;
        assert_eq!(d.resolve(&c), (3300, 5000, "powersave".into(), "performance".into(), true), "65% of 5000 rounded to 100 MHz");
        d.mode = CpuMode::Max;
        assert_eq!(d.resolve(&c), (5000, 5000, "performance".into(), "performance".into(), true), "zero downclock");
        d.mode = CpuMode::PowerSaver;
        assert_eq!(d.resolve(&c), (400, 5000, "powersave".into(), "power".into(), false));
        assert!(d.differs(&c));

        // Moving a slider starts Custom from the preset's values.
        let mut d = cur.clone();
        d.mode = CpuMode::High;
        d.nudge_floor(&c, true);
        assert_eq!((d.mode, d.floor, d.cap), (CpuMode::Custom, 3400, 5000));
        d.set_cap(&c, 3000);
        assert_eq!((d.floor, d.cap), (3000, 3000), "the floor never exceeds the cap");
        d.set_floor(&c, 99_999);
        assert_eq!((d.floor, d.cap), (5000, 5000), "clamped to the hardware");
        d.nudge_cap(&c, false);
        assert_eq!((d.floor, d.cap), (4900, 4900));
        d.set_cap(&c, 10);
        assert_eq!(d.cap, 400);
        d.set_governor(&c, "performance");
        d.set_epp(&c, "power");
        assert_eq!((d.governor.as_str(), d.epp.as_str()), ("performance", "power"));
        let before = d.resolve(&c).4;
        d.toggle_turbo(&c);
        assert_eq!(d.resolve(&c).4, !before);

        let stock = CpuDraft::stock(&c);
        assert_eq!(stock.request(&c), (CpuMode::Stock, 400, 5000, "powersave".into(), "balance_performance".into(), true, false));
        assert!(describe_request(&stock.request(&c)).starts_with("Stock: 400 – 5000 MHz"));
        assert!(!CpuMode::ALL.contains(&CpuMode::Stock), "no Stock pill");
        assert_eq!(CpuMode::parse("stock"), Some(CpuMode::Stock));
    }

    #[test]
    fn writer_dry_runs_in_sandbox() {
        let c = parse_cpu_clock_info(UNLOCKED_JSON).unwrap();
        if backends::is_sandboxed() {
            let msg = set_cpu_clock_policy(&CpuDraft::from_info(&c).request(&c)).unwrap();
            assert!(msg.starts_with("Dry-run:") && msg.contains("SetCpuClockPolicy('balanced', 2300, 5000"), "{msg}");
        }
        assert_eq!(parse_proc_cpuinfo("model name : X\ncpu MHz : abc\ncpu MHz : 100.4\n"), ("X".into(), vec![100]));
        assert_eq!(round_fixed(3998), 4000);
        assert_eq!(round_fixed(3950), 3950);
    }
}
