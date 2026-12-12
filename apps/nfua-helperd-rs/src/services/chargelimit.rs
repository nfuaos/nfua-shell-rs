//! `io.github.nfuaos.ChargeLimit1`: how far the battery is charged, and the other laptop controls of
//! the Settings Laptop page (fan profile, CPU power limit, the Intel display self-refresh fix and the
//! vendor driver switches).
//!
//! The charge limit goes to the kernel's own files, is read back, and is kept for the boot unit that
//! sets it again at every start (the kernel forgets it). Every laptop change reuses the same polkit
//! action, so no new D-Bus or polkit file is needed.

use super::{args, method, Access, Info, Method, Prepared, Reply, Service};
use crate::error::{HelperError, Kind as ErrorKind, Result};
use crate::runner::{Runner, Tool};
use crate::{safety, store, Config};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zbus::message::Body;

const ACTION: &str = "io.github.nfuaos.chargelimit.set-limit";
const ACTION_CPU_UNLOCK: &str = "io.github.nfuaos.chargelimit.cpu-power-unlock";
const ACTION_FAN_PROFILE: &str = "io.github.nfuaos.chargelimit.fan-profile";
const ACTION_INTEL_PSR: &str = "io.github.nfuaos.chargelimit.intel-psr";
/// Reads that run a program as root: the one power action every active local session holds
/// without a prompt (`allow_active=yes`), so remote and inactive callers get nothing.
const ACTIVE_READ: &str = "io.github.nfuaos.gpu.apply-power-plan";
const SERVICE_VERSION: &str = "1.4";

const METHODS: &[Method] = &[
    method("GetInfo", &[], &[("info", "s")]),
    method("SetChargeLimit", &[("percent", "u")], &[("result", "s")]),
    method("GetLaptopInfo", &[], &[("info", "s")]),
    method("SetCpuPowerUnlock", &[("enabled", "b")], &[("result", "s")]),
    method("SetFanProfile", &[("mode", "s")], &[("result", "s")]),
    method("SetIntelPsrFix", &[("disabled", "b")], &[("result", "s")]),
    method("SetLaptopExtra", &[("key", "s"), ("enabled", "b")], &[("result", "s")]),
];

pub static INFO: Info = Info {
    key: "chargelimit",
    iface: "io.github.nfuaos.ChargeLimit1",
    path: "/io/github/nfuaos/ChargeLimit1",
    state_dir: "nfua-settings",
    methods: METHODS,
    signals: &[],
    properties: &[],
};

const END: &str = "charge_control_end_threshold";
const START: &str = "charge_control_start_threshold";
/// Vendor driver files, used only without a standard one.
const LG_DIR: &str = "/sys/devices/platform/lg-laptop";
const DRIVER_FILE: &str = "/sys/devices/platform/lg-laptop/battery_care_limit";
const IDEAPAD_DIR: &str = "/sys/bus/platform/drivers/ideapad_acpi";
const ACER_DIR: &str = "/sys/bus/platform/drivers/acer-wmi";
const HUAWEI_FILE: &str = "/sys/devices/platform/huawei-wmi/charge_control_thresholds";
const NB_WMI_DIR: &str = "/sys/devices/platform/asus-nb-wmi";

const UNIT_NAME: &str = "nfua-settings-charge-limit.service";
const LOCAL_UNIT: &str = "/etc/systemd/system/nfua-settings-charge-limit.service";
const PACKAGED_UNIT: &str = "/usr/lib/systemd/system/nfua-settings-charge-limit.service";
const WANTS: &str = "/etc/systemd/system/multi-user.target.wants/nfua-settings-charge-limit.service";

const RAPL_MMIO: &str = "/sys/class/powercap/intel-rapl-mmio:0";
const RAPL_MSR: &str = "/sys/class/powercap/intel-rapl:0";
const PL1: &str = "constraint_0_power_limit_uw";
const PL1_MAX: &str = "constraint_0_max_power_uw";
const CPU_STATE: &str = "/etc/nfua-settings/cpu-power-unlock";
const CPU_ORIG_STATE: &str = "/etc/nfua-settings/cpu-power-original.json";
const CPU_UNIT_NAME: &str = "nfua-settings-cpu-power.service";
const CPU_UNIT: &str = "/etc/systemd/system/nfua-settings-cpu-power.service";
const THERMALD: &str = "thermald.service";
const THERMALD_FILES: &[&str] = &[
    "/usr/lib/systemd/system/thermald.service",
    "/lib/systemd/system/thermald.service",
    "/etc/systemd/system/thermald.service",
    "/usr/sbin/thermald",
];
const WATTS_MAX: u32 = 125;

const FAN_STATE: &str = "/etc/nfua-settings/fan-profile";
const FAN_PWM_ORIG_STATE: &str = "/etc/nfua-settings/fan-pwm-original.json";
/// Allowlisted laptop EC hwmon drivers whose `pwm*_enable` controls chassis/CPU fan auto (2) vs full speed (0).
/// Unknown hwmon chips (GPUs, liquid pumps, desktop Super-I/O) are never written blindly.
const SAFE_EC_HWMON_DRIVERS: &[&str] = &[
    "thinkpad",
    "dell_smm",
    "asus-ec-sensors",
    "asus_ec_sensors",
    "asus-nb-wmi",
    "asus",
    "hp-wmi",
    "hp",
    "acer",
    "msi-ec",
    "msi_ec",
    "clevo_xsm_wmi",
    "system76",
    "system76_acpi",
    "cros_ec",
    "framework_laptop",
    "lg-laptop",
    "samsung",
    "toshiba_acpi",
    "fujitsu-laptop",
    "ideapad",
    "legion_laptop",
];
const PSR_CONF: &str = "/etc/modprobe.d/99-nfua-intel-no-psr.conf";
const PSR_TEXT: &str = "# Managed by NFUA OS Settings: disable Intel Panel Self-Refresh to prevent display freezes.\noptions i915 enable_psr=0\n";
const PSR_PARAM: &str = "/sys/module/i915/parameters/enable_psr";

/// DMI chassis types of portable computers: portable, laptop, notebook, hand held, sub notebook,
/// tablet, convertible, detachable.
const PORTABLE_CHASSIS: &[u32] = &[8, 9, 10, 11, 14, 30, 31, 32];

/// The vendor switches a caller may name.
const EXTRA_KEYS: &[&str] = &["fn_lock", "usb_charge", "reader_mode"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `charge_control_end_threshold` of the battery.
    Standard,
    /// `lg-laptop/battery_care_limit`: 80 or 100.
    Driver,
    /// `ideapad_acpi/*/conservation_mode`: 1 keeps the battery near 60 %.
    Conservation,
    /// `acer-wmi/*/health_mode`: 1 stops at 80 %.
    Health,
    /// `huawei-wmi/charge_control_thresholds`: `start end`.
    Thresholds,
}

impl Kind {
    /// As the clients know it.
    fn name(self) -> &'static str {
        if self == Kind::Standard { "standard" } else { "vendor" }
    }

    fn backend(self) -> &'static str {
        match self {
            Kind::Standard => "standard",
            Kind::Driver => "lg-laptop",
            Kind::Conservation => "ideapad-acpi",
            Kind::Health => "acer-wmi",
            Kind::Thresholds => "huawei-wmi",
        }
    }

    /// The only values a switch-like driver takes; `None` = any value in 20 to 100.
    fn values(self) -> Option<&'static [u32]> {
        match self {
            Kind::Standard | Kind::Thresholds => None,
            Kind::Driver | Kind::Health => Some(&[80, 100]),
            Kind::Conservation => Some(&[60, 100]),
        }
    }

    fn choices(self) -> &'static [u32] {
        match self {
            Kind::Standard => &[100, 90, 80, 70, 60, 50],
            Kind::Thresholds => &[100, 90, 80, 70, 60],
            k => k.values().unwrap_or(&[]),
        }
    }

    /// What goes into the file for `percent`.
    fn encode(self, percent: u32) -> String {
        match self {
            Kind::Standard | Kind::Driver => format!("{percent}\n"),
            Kind::Conservation => format!("{}\n", u8::from(percent < 100)),
            Kind::Health => format!("{}\n", u8::from(percent < 100)),
            Kind::Thresholds if percent >= 100 => "0 100\n".into(),
            Kind::Thresholds => format!("{} {percent}\n", percent.saturating_sub(5)),
        }
    }

    /// The limit a file's text stands for.
    fn decode(self, text: &str) -> Option<u32> {
        let t = text.trim();
        match self {
            Kind::Standard | Kind::Driver => t.parse().ok(),
            Kind::Conservation => match t {
                "1" => Some(60),
                "0" => Some(100),
                _ => None,
            },
            Kind::Health => match t {
                "1" => Some(80),
                "0" => Some(100),
                _ => None,
            },
            Kind::Thresholds => t.split_whitespace().last()?.parse().ok().map(|n: u32| if n == 0 { 100 } else { n }),
        }
    }
}

fn text(p: &Path) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|t| t.trim().to_string())
}

fn number(p: &Path) -> Option<u32> {
    text(p)?.parse().ok()
}

fn big(p: &Path) -> Option<u64> {
    text(p)?.parse().ok()
}

fn put(p: &Path, n: u32) -> std::io::Result<()> {
    store::write_attr(p, &format!("{n}\n"))
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// The first entry of `dir` whose name starts with `prefix` and that has `file`.
fn in_device(dir: &Path, prefix: &str, file: &str) -> Option<PathBuf> {
    safety::list(dir)
        .into_iter()
        .filter(|d| d.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(prefix)))
        .map(|d| d.join(file))
        .find(|f| f.is_file())
}

fn not_supported(what: &str) -> HelperError {
    HelperError::new(ErrorKind::NotSupported, format!("{what}: nothing was changed"))
}

/// `low-power` -> `Low power`.
fn nice(id: &str) -> String {
    let t = id.replace(['-', '_'], " ");
    let mut c = t.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FanKind {
    VendorMode,
    ThermalPolicy,
    VpcMode,
    Platform,
    Pwm,
}

/// One detected fan backend.
#[derive(Debug, Clone)]
struct Fan {
    kind: FanKind,
    files: Vec<PathBuf>,
    /// `(id, label, kernel value)`.
    choices: Vec<(String, String, String)>,
}

impl Fan {
    fn backend(&self) -> &'static str {
        match self.kind {
            FanKind::VendorMode => "lg-laptop",
            FanKind::ThermalPolicy => "asus-wmi",
            FanKind::VpcMode => "ideapad-acpi",
            FanKind::Platform => "acpi-platform",
            FanKind::Pwm => "hwmon-pwm",
        }
    }

    fn label(&self) -> &'static str {
        match self.kind {
            FanKind::VendorMode => "Vendor fan controller (lg-laptop)",
            FanKind::ThermalPolicy => "Thermal policy (asus-nb-wmi)",
            FanKind::VpcMode => "Fan mode (ideapad_acpi)",
            FanKind::Platform => "ACPI platform profile",
            FanKind::Pwm => "Fan boost (hwmon PWM)",
        }
    }

    fn current(&self) -> String {
        let raw = self.files.first().and_then(|f| text(f)).unwrap_or_default();
        self.choices.iter().find(|c| c.2 == raw).map_or(raw, |c| c.0.clone())
    }
}

fn table(t: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
    t.iter().map(|(i, l, v)| (i.to_string(), l.to_string(), v.to_string())).collect()
}

#[derive(Debug, Clone)]
struct Cpu {
    supported: bool,
    mmio: Option<PathBuf>,
    msr: Option<PathBuf>,
    max_uw: Option<u64>,
    max_watts: Option<u32>,
    pl1_uw: Option<u64>,
    thermald_active: bool,
    thermald_installed: bool,
    unlocked: bool,
}

pub struct ChargeLimit {
    cfg: Config,
    runner: Arc<dyn Runner>,
}

impl ChargeLimit {
    pub fn new(cfg: Config, runner: Arc<dyn Runner>) -> Self {
        Self { cfg, runner }
    }

    fn batteries(&self) -> Vec<PathBuf> {
        let is = |d: &Path, f: &str, v: &str| text(&d.join(f)).is_some_and(|t| t.eq_ignore_ascii_case(v));
        safety::list(&self.cfg.path("/sys/class/power_supply"))
            .into_iter()
            .filter(|d| is(d, "type", "Battery") && !is(d, "scope", "Device"))
            .collect()
    }

    /// Pick the charge-limit backend in hardware priority order.
    ///
    /// Vendor `lg-laptop/battery_care_limit` must be checked BEFORE generic
    /// `charge_control_end_threshold` because the `lg-laptop` kernel driver exposes both and
    /// its battery hook returns `-EINVAL` for any value other than `80` or `100`.
    fn find(&self) -> Option<(Kind, Vec<PathBuf>)> {
        let f = self.cfg.path(DRIVER_FILE);
        if f.is_file() {
            return Some((Kind::Driver, vec![f]));
        }
        let files: Vec<PathBuf> =
            self.batteries().into_iter().map(|d| d.join(END)).filter(|f| f.is_file()).collect();
        if !files.is_empty() {
            return Some((Kind::Standard, files));
        }
        if let Some(f) = in_device(&self.cfg.path(IDEAPAD_DIR), "VPC", "conservation_mode") {
            return Some((Kind::Conservation, vec![f]));
        }
        if let Some(f) = in_device(&self.cfg.path(ACER_DIR), "", "health_mode") {
            return Some((Kind::Health, vec![f]));
        }
        let f = self.cfg.path(HUAWEI_FILE);
        f.is_file().then(|| (Kind::Thresholds, vec![f]))
    }

    /// Full system paths, as the clients show them.
    fn names(&self, files: &[PathBuf]) -> Vec<String> {
        files.iter().map(|f| format!("/{}", f.strip_prefix(&self.cfg.root).unwrap_or(f).display()).replacen("//", "/", 1)).collect()
    }

    fn check(&self, percent: u32) -> Result<(Kind, Vec<PathBuf>)> {
        let Some((kind, files)) = self.find() else {
            return Err(HelperError::invalid("this computer has no battery charge limit"));
        };
        match kind.values() {
            None if (20..=100).contains(&percent) => Ok((kind, files)),
            None => Err(HelperError::invalid(format!("{percent} % is outside 20 to 100 %"))),
            Some(v) if v.contains(&percent) => Ok((kind, files)),
            Some(v) => {
                let list: Vec<String> = v.iter().map(u32::to_string).collect();
                Err(HelperError::invalid(format!("this laptop's driver takes only {}, not {percent}", list.join(" or "))))
            }
        }
    }

    fn current(kind: Kind, files: &[PathBuf]) -> Option<u32> {
        let v: Vec<Option<u32>> = files.iter().map(|f| std::fs::read_to_string(f).ok().and_then(|t| kind.decode(&t))).collect();
        v.first().copied().flatten().filter(|n| v.iter().all(|x| *x == Some(*n)))
    }

    /// Every file, or none: what was written comes back when a later one fails.
    fn write_all(&self, kind: Kind, files: &[PathBuf], percent: u32) -> Result<Vec<String>> {
        let (mut notes, mut done) = (Vec::new(), Vec::<(PathBuf, String)>::new());
        let result = files.iter().try_for_each(|f| -> std::result::Result<(), String> {
            let start = f.with_file_name(START);
            // Some drivers refuse an end below the start.
            if let Some(old) = number(&start).filter(|s| kind == Kind::Standard && *s >= percent) {
                let low = percent.saturating_sub(5);
                put(&start, low).map_err(|e| format!("the start of charging could not be lowered: {e}"))?;
                done.push((start.clone(), format!("{old}\n")));
                notes.push(format!("start of charging lowered from {old} to {low} %"));
            }
            let old = std::fs::read_to_string(f).ok();
            let wrote = store::write_attr(f, &kind.encode(percent));
            done.extend(old.map(|o| (f.clone(), o)));
            wrote.map_err(|e| format!("the driver refused {percent} %: {e}"))?;
            match std::fs::read_to_string(f).ok().and_then(|t| kind.decode(&t)) {
                Some(n) if n == percent => {}
                n => return Err(format!("the driver reports {n:?} after {percent} was written")),
            }
            // When returning to 100 %, also reset start threshold so the battery does not stay
            // stuck refusing to charge between the old lowered start (e.g. 55 %) and 99 %.
            if kind == Kind::Standard && percent == 100 {
                if let Some(old_start) = number(&start).filter(|&s| s > 0) {
                    let candidates: &[u32] = if old_start < 95 { &[0, 95, 96] } else { &[0] };
                    for &target in candidates {
                        if put(&start, target).is_ok() {
                            done.push((start.clone(), format!("{old_start}\n")));
                            notes.push(format!("start of charging reset from {old_start} to {target} %"));
                            break;
                        }
                    }
                }
            }
            Ok(())
        });
        match result {
            Ok(()) => Ok(notes),
            Err(e) => {
                for (f, old) in done.iter().rev() {
                    let _ = store::write_attr(f, old);
                }
                Err(HelperError::failed(e))
            }
        }
    }

    fn record(&self) -> PathBuf {
        self.cfg.state_dir(INFO.state_dir).join("charge-limit.json")
    }

    fn stored(&self) -> Option<u64> {
        serde_json::from_slice::<Value>(&std::fs::read(self.record()).ok()?).ok()?["limit"].as_u64()
    }

    fn unit(&self) -> &'static str {
        let there = |p: &str| self.cfg.path(p).is_file();
        if there(PACKAGED_UNIT) && !there(LOCAL_UNIT) { PACKAGED_UNIT } else { LOCAL_UNIT }
    }

    /// The package ships its boot unit switched off; the first kept limit switches it on. An
    /// administrator's choice after that (or a mask) is never undone.
    fn enable_unit(&self) -> std::result::Result<Option<String>, String> {
        if self.unit() != PACKAGED_UNIT || exists(&self.cfg.path(WANTS)) || exists(&self.cfg.path(LOCAL_UNIT)) {
            return Ok(None);
        }
        for words in [&["enable", UNIT_NAME][..], &["daemon-reload"]] {
            let o = self.runner.run(Tool::Systemctl, words)?;
            if !o.ok {
                return Err(o.why());
            }
        }
        Ok(Some(format!("boot unit {UNIT_NAME} enabled")))
    }

    fn charge_json(&self) -> Value {
        let found = self.find();
        let (kind, files) = found.map_or((None, vec![]), |(k, f)| (Some(k), f));
        json!({
            "version": SERVICE_VERSION, "kind": kind.map(Kind::name), "backend": kind.map(Kind::backend),
            "files": self.names(&files), "current": kind.and_then(|k| Self::current(k, &files)),
            "choices": kind.map_or(&[][..], Kind::choices), "stored": self.stored(), "unit": self.unit(),
        })
    }

    fn set(&self, percent: u32) -> Result<Value> {
        let (kind, files) = self.check(percent)?;
        let (first, previous) = (self.stored().is_none(), Self::current(kind, &files));
        let mut notes = self.write_all(kind, &files, percent)?;
        let (d, t) = store::local_time(store::unix_now());
        let v = json!({"limit": percent, "kind": kind.name(), "backend": kind.backend(), "time": format!("{d}T{t}")});
        let kept = store::ensure_dir(&self.cfg.state_dir(INFO.state_dir), 0o755)
            .and_then(|()| store::write_atomic(&self.record(), v.to_string().as_bytes(), 0o644));
        let (mut persisted, mut detail) = match kept {
            Ok(()) => (true, format!("kept for every start ({})", self.unit())),
            Err(e) => (false, format!("set now, but not kept for the next start: {e}")),
        };
        if persisted && first {
            match self.enable_unit() {
                Ok(n) => notes.extend(n),
                Err(e) => (persisted, detail) = (false, format!("the boot unit could not be enabled: {e}")),
            }
        }
        for n in notes {
            detail = format!("{detail}; {n}");
        }
        Ok(json!({
            "applied": percent, "previous": previous, "kind": kind.name(), "backend": kind.backend(),
            "files": self.names(&files), "persisted": persisted, "detail": detail,
        }))
    }

    // ----- laptop detection -------------------------------------------------------------------

    fn is_laptop(&self) -> bool {
        !self.batteries().is_empty()
            || number(&self.cfg.path("/sys/class/dmi/id/chassis_type")).is_some_and(|c| PORTABLE_CHASSIS.contains(&c))
    }

    fn dmi(&self, name: &str) -> String {
        text(&self.cfg.path(&format!("/sys/class/dmi/id/{name}"))).unwrap_or_default()
    }

    fn thermald_active(&self) -> bool {
        self.runner
            .run(Tool::Systemctl, &["is-active", THERMALD])
            .is_ok_and(|o| o.stdout.trim() == "active")
    }

    fn cpu(&self) -> Cpu {
        let limit = |dir: &str| Some(self.cfg.path(dir).join(PL1)).filter(|f| f.is_file());
        let (mmio, msr) = (limit(RAPL_MMIO), limit(RAPL_MSR));
        // Always respect the hardware-reported rated limit (`constraint_0_max_power_uw`):
        // never invent a default or clamp a low-TDP/fanless laptop upward.
        let max_uw = [RAPL_MSR, RAPL_MMIO]
            .iter()
            .filter_map(|d| big(&self.cfg.path(d).join(PL1_MAX)))
            .find(|n| *n >= 1_000_000)
            .map(|n| n.min(u64::from(WATTS_MAX) * 1_000_000));
        let max_watts = max_uw.map(|n| (n / 1_000_000) as u32);
        let pl1_uw = mmio.as_deref().or(msr.as_deref()).and_then(big);
        let supported = self.is_laptop() && (mmio.is_some() || msr.is_some()) && max_uw.is_some();
        let thermald_installed = THERMALD_FILES.iter().any(|f| exists(&self.cfg.path(f)));
        let thermald_active = supported && self.thermald_active();
        let state = text(&self.cfg.path(CPU_STATE)).unwrap_or_default();
        let saved = state.lines().any(|l| l.trim() == "enabled=1");
        let at_max = max_uw.is_some_and(|cap| mmio.as_deref().and_then(big).is_some_and(|n| n >= cap));
        let unlocked = supported && (saved || (!thermald_active && at_max));
        Cpu { supported, mmio, msr, max_uw, max_watts, pl1_uw, thermald_active, thermald_installed, unlocked }
    }

    fn fan(&self) -> Option<Fan> {
        let lg = self.cfg.path(LG_DIR).join("fan_mode");
        if lg.is_file() {
            let choices = table(&[
                ("normal", "Normal", "0"),
                ("silent", "Silent", "1"),
                ("performance", "Performance (High Fan)", "2"),
                ("no-noise", "No-Noise", "3"),
            ]);
            return Some(Fan { kind: FanKind::VendorMode, files: vec![lg], choices });
        }
        let policy = self.cfg.path(NB_WMI_DIR).join("throttle_thermal_policy");
        if policy.is_file() {
            let choices =
                table(&[("balanced", "Balanced", "0"), ("performance", "Performance / Overboost", "1"), ("silent", "Silent", "2")]);
            return Some(Fan { kind: FanKind::ThermalPolicy, files: vec![policy], choices });
        }
        // Prefer standard ACPI platform_profile (`low-power` / `quiet`, `balanced`, `performance`)
        // over legacy `ideapad_acpi/*/fan_mode` when both are exposed.
        let profile = self.cfg.path("/sys/firmware/acpi/platform_profile");
        let listed = text(&self.cfg.path("/sys/firmware/acpi/platform_profile_choices")).unwrap_or_default();
        if profile.is_file() && !listed.is_empty() {
            let choices = listed.split_whitespace().map(|c| (c.to_string(), nice(c), c.to_string())).collect();
            return Some(Fan { kind: FanKind::Platform, files: vec![profile], choices });
        }
        // Per Linux `Documentation/ABI/testing/sysfs-platform-ideapad-laptop`:
        // 0 = Super Silent, 1 = Standard, 2 = Dust Cleaning (NEVER use for Silent!), 4 = Efficient Thermal Dissipation.
        if let Some(f) = in_device(&self.cfg.path(IDEAPAD_DIR), "VPC", "fan_mode") {
            let choices = table(&[
                ("auto", "Standard", "1"),
                ("silent", "Super Silent", "0"),
                ("performance", "Efficient Cooling", "4"),
            ]);
            return Some(Fan { kind: FanKind::VpcMode, files: vec![f], choices });
        }
        let pwm: Vec<PathBuf> = safety::list(&self.cfg.path("/sys/class/hwmon"))
            .into_iter()
            .filter(|d| {
                text(&d.join("name"))
                    .is_some_and(|drv| SAFE_EC_HWMON_DRIVERS.iter().any(|allowed| drv.eq_ignore_ascii_case(allowed)))
            })
            .flat_map(|d| safety::list(&d))
            .filter(|f| {
                f.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("pwm") && n.ends_with("_enable"))
                    && f.is_file()
            })
            .collect();
        (!pwm.is_empty()).then(|| Fan {
            kind: FanKind::Pwm,
            files: pwm,
            choices: table(&[("auto", "Auto", "2"), ("max", "Full Speed", "0")]),
        })
    }

    fn psr_supported(&self) -> bool {
        exists(&self.cfg.path("/sys/module/i915"))
            || safety::list(&self.cfg.path("/sys/class/drm")).iter().any(|c| {
                c.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("card"))
                    && std::fs::read_link(c.join("device/driver"))
                        .ok()
                        .and_then(|t| t.file_name().map(|n| n == "i915"))
                        .unwrap_or(false)
            })
    }

    fn psr_json(&self) -> Value {
        let disabled = text(&self.cfg.path(PSR_CONF)).is_some_and(|t| {
            t.lines().any(|l| !l.trim_start().starts_with('#') && l.split_whitespace().any(|w| w == "enable_psr=0"))
        });
        let param = text(&self.cfg.path(PSR_PARAM));
        let active_now = param.as_deref() == Some("0");
        json!({
            "supported": self.psr_supported(), "disabled": disabled, "active_now": active_now,
            "needs_reboot": param.is_some() && disabled != active_now,
        })
    }

    /// `(key, label, description, file)` for every vendor switch this laptop has.
    fn extras(&self) -> Vec<(&'static str, &'static str, &'static str, PathBuf)> {
        let about = |key: &str| -> (&'static str, &'static str) {
            match key {
                "fn_lock" => ("Fn Lock", "Use the top-row keys as F1-F12 without holding Fn."),
                "usb_charge" => ("USB charging while off", "Keep powering the USB ports while the laptop is off or asleep."),
                _ => ("Hardware reader mode", "Lower the screen's blue light in the display hardware."),
            }
        };
        let vpc = self.cfg.path(IDEAPAD_DIR);
        let wmi = self.cfg.path(NB_WMI_DIR);
        let lg = self.cfg.path(LG_DIR);
        EXTRA_KEYS
            .iter()
            .filter_map(|key| {
                let mut candidates = vec![lg.join(key)];
                match *key {
                    "fn_lock" => {
                        candidates.extend(in_device(&vpc, "VPC", "fn_lock"));
                        candidates.push(wmi.join("fn_lock"));
                    }
                    "usb_charge" => {
                        candidates.extend(in_device(&vpc, "VPC", "usb_charging"));
                        candidates.push(wmi.join("usb_charging"));
                    }
                    _ => {}
                }
                let f = candidates.into_iter().find(|f| f.is_file())?;
                let (label, description) = about(key);
                Some((*key, label, description, f))
            })
            .collect()
    }

    fn laptop_json(&self) -> Value {
        let cpu = self.cpu();
        let fan = self.fan();
        let charge = self.find();
        let fan_json = match &fan {
            Some(f) => json!({
                "supported": true, "backend": f.backend(), "label": f.label(), "current": f.current(),
                "choices": f.choices.iter().map(|c| json!({"id": c.0, "label": c.1})).collect::<Vec<_>>(),
            }),
            None => json!({"supported": false, "backend": "", "label": "", "current": "", "choices": []}),
        };
        let charge_json = match &charge {
            Some((k, files)) => json!({
                "supported": true, "kind": k.backend(), "percent": Self::current(*k, files),
                "values": k.values(), "choices": k.choices(),
                "min": k.values().and_then(|v| v.iter().min().copied()).unwrap_or(20),
                "max": 100,
            }),
            None => json!({"supported": false, "kind": "", "percent": null, "values": null, "choices": [], "min": 0, "max": 0}),
        };
        let watts = |uw: Option<u64>| uw.map(|n| ((n + 500_000) / 1_000_000) as u32);
        json!({
            "version": SERVICE_VERSION,
            "is_laptop": self.is_laptop(),
            "vendor": self.dmi("sys_vendor"),
            "product": self.dmi("product_name"),
            "cpu_power": {
                "supported": cpu.supported, "unlocked": cpu.unlocked,
                "pl1_watts": if cpu.supported { watts(cpu.pl1_uw) } else { None },
                "max_watts": if cpu.supported { cpu.max_watts } else { None },
                "mmio_present": cpu.mmio.is_some(), "thermald_active": cpu.thermald_active,
                "thermald_installed": cpu.thermald_installed,
            },
            "fan": fan_json,
            "charge_limit": charge_json,
            "intel_psr": self.psr_json(),
            "extras": self.extras().iter().map(|(k, l, d, f)| json!({
                "key": k, "label": l, "description": d, "enabled": text(f).as_deref() == Some("1"),
            })).collect::<Vec<_>>(),
        })
    }

    // ----- laptop changes ---------------------------------------------------------------------

    fn check_cpu(&self, enabled: bool) -> Result<Cpu> {
        let cpu = self.cpu();
        if cpu.supported {
            return Ok(cpu);
        }
        if !enabled && (exists(&self.cfg.path(CPU_STATE)) || exists(&self.cfg.path(CPU_UNIT))) {
            return Ok(cpu);
        }
        if self.is_laptop() && (cpu.mmio.is_some() || cpu.msr.is_some()) && cpu.max_uw.is_none() {
            Err(not_supported("this laptop's rated CPU power limit (constraint_0_max_power_uw) could not be read"))
        } else {
            Err(not_supported("this computer has no laptop CPU power limit"))
        }
    }

    fn cpu_unit_text(watts: u32, uw: u64) -> String {
        // `$$` is a plain `$` once systemd has read the line.
        format!(
            "[Unit]\n\
             Description=NFUA OS Settings: keep the laptop CPU power limit at its rated {watts} W\n\
             After=thermald.service\n\
             ConditionPathExists={CPU_STATE}\n\
             ConditionACPower=true\n\n\
             [Service]\n\
             Type=oneshot\n\
             ExecStart=/bin/sh -c 'systemctl stop thermald 2>/dev/null || true; \
             m={RAPL_MMIO}/{PL1}; [ -w \"$$m\" ] && echo {uw} > \"$$m\"; \
             r={RAPL_MSR}/{PL1}; if [ -w \"$$r\" ] && [ \"$$(cat \"$$r\")\" -lt {uw} ]; then echo {uw} > \"$$r\"; fi; true'\n\n\
             [Install]\n\
             WantedBy=multi-user.target\n"
        )
    }

    fn systemctl(&self, words: &[&str]) -> std::result::Result<(), String> {
        let o = self.runner.run(Tool::Systemctl, words)?;
        if o.ok { Ok(()) } else { Err(o.why()) }
    }

    fn set_cpu(&self, enabled: bool) -> Result<Value> {
        let cpu = self.check_cpu(enabled)?;
        let mut notes = Vec::new();
        if enabled {
            let target = cpu.max_uw.ok_or_else(|| {
                not_supported("this laptop's rated CPU power limit (constraint_0_max_power_uw) could not be read")
            })?;
            // Snapshot original RAPL MMIO/MSR PL1 and thermald state once before unlocking so disabling restores exact values.
            let orig_mmio = cpu.mmio.as_deref().and_then(big);
            let orig_msr = cpu.msr.as_deref().and_then(big);
            let orig_path = self.cfg.path(CPU_ORIG_STATE);
            if !exists(&orig_path) {
                let snap = json!({
                    "mmio_uw": orig_mmio,
                    "msr_uw": orig_msr,
                    "thermald_active": cpu.thermald_active,
                });
                store::ensure_dir(&self.cfg.path("/etc/nfua-settings"), 0o755)
                    .and_then(|()| store::write_atomic(&orig_path, snap.to_string().as_bytes(), 0o644))
                    .map_err(|e| HelperError::failed(format!("original CPU power state could not be saved: {e}")))?;
            }
            let stopped_thermald = match self.systemctl(&["stop", THERMALD]) {
                Ok(()) => true,
                Err(e) => {
                    notes.push(format!("thermald was not stopped ({e})"));
                    false
                }
            };
            let rollback_unlock = |wrote_mmio: bool| {
                if wrote_mmio {
                    if let (Some(f), Some(uw)) = (&cpu.mmio, orig_mmio) {
                        let _ = store::write_attr(f, &format!("{uw}\n"));
                    }
                }
                if stopped_thermald && cpu.thermald_active {
                    let _ = self.systemctl(&["start", THERMALD]);
                }
            };
            let mut wrote_mmio = false;
            if let Some(f) = &cpu.mmio {
                if let Err(e) = store::write_attr(f, &format!("{target}\n")) {
                    rollback_unlock(false);
                    return Err(HelperError::failed(format!("the MMIO power limit refused {target} uW: {e}")));
                }
                wrote_mmio = true;
            }
            if let Some(f) = &cpu.msr {
                // Never lower a limit that is already higher.
                if orig_msr.is_some_and(|n| n < target) {
                    if let Err(e) = store::write_attr(f, &format!("{target}\n")) {
                        rollback_unlock(wrote_mmio);
                        return Err(HelperError::failed(format!("the MSR power limit refused {target} uW: {e}")));
                    }
                }
            }
            let watts = (target / 1_000_000) as u32;
            let kept = store::ensure_dir(&self.cfg.path("/etc/nfua-settings"), 0o755)
                .and_then(|()| store::write_atomic(&self.cfg.path(CPU_STATE), format!("enabled=1\nwatts={watts}\n").as_bytes(), 0o644))
                .and_then(|()| store::ensure_dir(&self.cfg.path("/etc/systemd/system"), 0o755))
                .and_then(|()| store::write_atomic(&self.cfg.path(CPU_UNIT), Self::cpu_unit_text(watts, target).as_bytes(), 0o644));
            match kept {
                Ok(()) => {
                    if let Err(e) = self.systemctl(&["daemon-reload"]).and_then(|()| self.systemctl(&["enable", CPU_UNIT_NAME])) {
                        notes.push(format!("the boot unit could not be enabled: {e}"));
                    }
                }
                Err(e) => notes.push(format!("set now, but not kept for the next start: {e}")),
            }
        } else {
            let unit = self.cfg.path(CPU_UNIT);
            if exists(&unit) {
                if let Err(e) = self.systemctl(&["disable", CPU_UNIT_NAME]) {
                    notes.push(format!("the boot unit could not be disabled: {e}"));
                }
            }
            for f in [self.cfg.path(CPU_STATE), unit] {
                if exists(&f) {
                    std::fs::remove_file(&f).map_err(|e| HelperError::failed(format!("{} could not be removed: {e}", f.display())))?;
                }
            }
            if let Err(e) = self.systemctl(&["daemon-reload"]) {
                notes.push(format!("systemd was not reloaded: {e}"));
            }
            // Restore the exact original RAPL MMIO/MSR PL1 values captured prior to unlock.
            // Retain the snapshot file if any restoration step fails so a retry still has the original values.
            let orig_path = self.cfg.path(CPU_ORIG_STATE);
            let mut should_start_thermald = true;
            let mut restore_ok = true;
            let has_orig = exists(&orig_path);
            if let Ok(raw) = std::fs::read_to_string(&orig_path) {
                match serde_json::from_str::<Value>(&raw) {
                    Ok(v) => {
                        if let (Some(f), Some(uw)) = (&cpu.mmio, v["mmio_uw"].as_u64()) {
                            if let Err(e) = store::write_attr(f, &format!("{uw}\n")) {
                                restore_ok = false;
                                notes.push(format!("MMIO power limit was not restored to {uw} uW ({e})"));
                            }
                        }
                        if let (Some(f), Some(uw)) = (&cpu.msr, v["msr_uw"].as_u64()) {
                            if let Err(e) = store::write_attr(f, &format!("{uw}\n")) {
                                restore_ok = false;
                                notes.push(format!("MSR power limit was not restored to {uw} uW ({e})"));
                            }
                        }
                        if let Some(was_active) = v["thermald_active"].as_bool() {
                            should_start_thermald = was_active;
                        }
                    }
                    Err(e) => {
                        restore_ok = false;
                        notes.push(format!("saved CPU power state could not be parsed ({e})"));
                    }
                }
            } else if has_orig {
                restore_ok = false;
                notes.push("saved CPU power state could not be read".into());
            }
            if should_start_thermald {
                if let Err(e) = self.systemctl(&["start", THERMALD]) {
                    restore_ok = false;
                    notes.push(format!("thermald was not started ({e})"));
                }
            }
            if has_orig && restore_ok {
                let _ = std::fs::remove_file(&orig_path);
            }
        }
        let now = self.cpu();
        let mut message = if enabled {
            format!("CPU power limit raised to the rated {} W; thermald paused.", now.max_watts.unwrap_or(0))
        } else {
            "Manufacturer CPU power limit restored; thermald started again.".to_string()
        };
        for n in notes {
            message = format!("{message} Note: {n}.");
        }
        Ok(json!({
            "ok": true, "unlocked": now.unlocked, "pl1_watts": now.pl1_uw.map(|n| ((n + 500_000) / 1_000_000) as u32),
            "max_watts": now.max_watts, "message": message,
        }))
    }

    fn check_fan(&self, mode: &str) -> Result<(Fan, String)> {
        let Some(fan) = self.fan() else {
            return Err(not_supported("this computer has no fan profile control"));
        };
        let Some(value) = fan.choices.iter().find(|c| c.0 == mode).map(|c| c.2.clone()) else {
            let ids: Vec<&str> = fan.choices.iter().map(|c| c.0.as_str()).collect();
            return Err(HelperError::invalid(format!("unknown fan profile {mode:?} (this laptop takes {})", ids.join(", "))));
        };
        Ok((fan, value))
    }

    fn set_fan(&self, mode: &str) -> Result<Value> {
        let (fan, value) = self.check_fan(mode)?;
        let pwm_orig_path = self.cfg.path(FAN_PWM_ORIG_STATE);
        let saved_pwm: Option<serde_json::Map<String, Value>> = if fan.kind == FanKind::Pwm {
            std::fs::read_to_string(&pwm_orig_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| v.as_object().cloned())
        } else {
            None
        };
        // Snapshot prior PWM values before first override so returning to "auto" restores exact kernel defaults.
        if fan.kind == FanKind::Pwm && mode != "auto" && !exists(&pwm_orig_path) {
            let mut snap = serde_json::Map::new();
            for (sys_name, f) in self.names(&fan.files).into_iter().zip(&fan.files) {
                if let Some(cur) = text(f) {
                    snap.insert(sys_name, json!(cur));
                }
            }
            if !snap.is_empty() {
                let _ = store::ensure_dir(&self.cfg.path("/etc/nfua-settings"), 0o755)
                    .and_then(|()| store::write_atomic(&pwm_orig_path, Value::Object(snap).to_string().as_bytes(), 0o644));
            }
        }
        let mut done = Vec::<(PathBuf, String)>::new();
        for (sys_name, f) in self.names(&fan.files).into_iter().zip(&fan.files) {
            let old = std::fs::read_to_string(f).ok();
            let target_val = if fan.kind == FanKind::Pwm && mode == "auto" {
                saved_pwm
                    .as_ref()
                    .and_then(|m| m.get(&sys_name))
                    .and_then(Value::as_str)
                    .unwrap_or(&value)
                    .to_string()
            } else {
                value.clone()
            };
            if let Err(e) = store::write_attr(f, &format!("{target_val}\n")) {
                for (g, o) in done.iter().rev() {
                    let _ = store::write_attr(g, o);
                }
                return Err(HelperError::failed(format!("the fan driver refused {mode}: {e}")));
            }
            done.extend(old.map(|o| (f.clone(), o)));
            if fan.kind == FanKind::Pwm {
                let readback = text(f);
                if readback.as_deref() != Some(target_val.as_str()) {
                    for (g, o) in done.iter().rev() {
                        let _ = store::write_attr(g, o);
                    }
                    return Err(HelperError::failed(format!(
                        "the fan driver reported {readback:?} after writing {target_val}"
                    )));
                }
            }
        }
        if fan.kind == FanKind::Pwm && mode == "auto" && exists(&pwm_orig_path) {
            let _ = std::fs::remove_file(&pwm_orig_path);
        }
        let kept = store::ensure_dir(&self.cfg.path("/etc/nfua-settings"), 0o755).and_then(|()| {
            store::write_atomic(&self.cfg.path(FAN_STATE), format!("backend={}\nmode={mode}\n", fan.backend()).as_bytes(), 0o644)
        });
        let mut message = format!("Fan profile set to {mode}.");
        if let Err(e) = kept {
            message = format!("{message} Note: not saved ({e}).");
        }
        Ok(json!({"ok": true, "backend": fan.backend(), "mode": mode, "message": message}))
    }

    fn check_psr(&self) -> Result<()> {
        if self.psr_supported() { Ok(()) } else { Err(not_supported("this computer has no Intel i915 display")) }
    }

    fn set_psr(&self, disabled: bool) -> Result<Value> {
        self.check_psr()?;
        let conf = self.cfg.path(PSR_CONF);
        if disabled {
            store::ensure_dir(&self.cfg.path("/etc/modprobe.d"), 0o755)
                .and_then(|()| store::write_atomic(&conf, PSR_TEXT.as_bytes(), 0o644))
                .map_err(|e| HelperError::failed(format!("{PSR_CONF} could not be written: {e}")))?;
        } else if exists(&conf) {
            std::fs::remove_file(&conf).map_err(|e| HelperError::failed(format!("{PSR_CONF} could not be removed: {e}")))?;
        }
        let mut notes = Vec::new();
        if self.cfg.path(Tool::UpdateInitramfs.path()).is_file() {
            match self.runner.run(Tool::UpdateInitramfs, &["-u"]) {
                Ok(o) if o.ok => {}
                Ok(o) => notes.push(format!("update-initramfs failed: {}", o.why())),
                Err(e) => notes.push(format!("update-initramfs could not run: {e}")),
            }
        } else {
            notes.push("update-initramfs is not installed; the module option still applies at the next start".to_string());
        }
        let psr = self.psr_json();
        let mut message = if disabled {
            "Intel Panel Self-Refresh will be off.".to_string()
        } else {
            "Intel Panel Self-Refresh is back to the driver's default.".to_string()
        };
        if psr["needs_reboot"] == json!(true) {
            message.push_str(" Restart required to apply.");
        }
        for n in notes {
            message = format!("{message} Note: {n}.");
        }
        Ok(json!({"ok": true, "disabled": psr["disabled"], "needs_reboot": psr["needs_reboot"], "message": message}))
    }

    fn check_extra(&self, key: &str) -> Result<PathBuf> {
        if !EXTRA_KEYS.contains(&key) {
            return Err(HelperError::invalid(format!("unknown laptop switch {key:?}")));
        }
        self.extras()
            .into_iter()
            .find(|e| e.0 == key)
            .map(|e| e.3)
            .ok_or_else(|| not_supported(&format!("this laptop has no {key} switch")))
    }

    fn set_extra(&self, key: &str, enabled: bool) -> Result<Value> {
        let f = self.check_extra(key)?;
        store::write_attr(&f, if enabled { "1\n" } else { "0\n" })
            .map_err(|e| HelperError::failed(format!("the driver refused {key}: {e}")))?;
        let state = if enabled { "on" } else { "off" };
        Ok(json!({"ok": true, "key": key, "enabled": enabled, "message": format!("{key} turned {state}.")}))
    }
}

impl Service for ChargeLimit {
    fn info(&self) -> &'static Info {
        &INFO
    }

    fn prepare(self: Arc<Self>, method: &str, body: &Body) -> Result<Prepared> {
        let text = |v: Result<Value>| v.map(|v| Reply::Text(v.to_string()));
        Ok(match method {
            "GetInfo" => Prepared::new(Access::Probe(None), json!({}), move |_| Ok(Reply::Text(self.charge_json().to_string()))),
            // Runs `systemctl is-active thermald` as root: only for an active local session.
            "GetLaptopInfo" => {
                Prepared::new(Access::Probe(Some(ACTIVE_READ)), json!({}), move |_| Ok(Reply::Text(self.laptop_json().to_string())))
            }
            // Only the arguments are checked before polkit; what this computer has is looked at
            // once the caller is authorized (`set*` checks it again), so a refused caller learns
            // nothing about the hardware.
            "SetChargeLimit" => {
                let (percent,): (u32,) = args(body)?;
                if !(1..=100).contains(&percent) {
                    return Err(HelperError::invalid(format!("{percent} % is not a charge limit")));
                }
                Prepared::new(Access::Change(ACTION), json!({"percent": percent}), move |_| text(self.set(percent)))
            }
            "SetCpuPowerUnlock" => {
                let (enabled,): (bool,) = args(body)?;
                Prepared::new(Access::Change(ACTION_CPU_UNLOCK), json!({"cpu_power_unlock": enabled}), move |_| text(self.set_cpu(enabled)))
            }
            "SetFanProfile" => {
                let (mode,): (String,) = args(body)?;
                if mode.is_empty() || mode.len() > 32 || !mode.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
                    return Err(HelperError::invalid(format!("unknown fan profile {:?}", super::brief(&mode))));
                }
                Prepared::new(Access::Change(ACTION_FAN_PROFILE), json!({"fan_profile": mode}), move |_| text(self.set_fan(&mode)))
            }
            "SetIntelPsrFix" => {
                let (disabled,): (bool,) = args(body)?;
                Prepared::new(Access::Change(ACTION_INTEL_PSR), json!({"intel_psr_disabled": disabled}), move |_| text(self.set_psr(disabled)))
            }
            "SetLaptopExtra" => {
                let (key, enabled): (String, bool) = args(body)?;
                if !EXTRA_KEYS.contains(&key.as_str()) {
                    return Err(HelperError::invalid(format!("unknown laptop switch {:?}", super::brief(&key))));
                }
                Prepared::new(Access::Change(ACTION), json!({"extra": key, "enabled": enabled}), move |_| {
                    text(self.set_extra(&key, enabled))
                })
            }
            _ => return Err(super::not_supported(method)),
        })
    }
}

/// Apply the kept charge limit at boot (`nfua-helperd --chargelimit-boot`), waiting up to `wait`
/// for the sysfs attribute when the battery/laptop driver loads asynchronously during early boot.
pub fn boot_apply(cfg: Config, runner: Arc<dyn Runner>, say: &dyn Fn(&str)) -> i32 {
    boot_apply_with(cfg, runner, std::time::Duration::from_secs(30), std::thread::sleep, say)
}

fn boot_apply_with(
    cfg: Config,
    runner: Arc<dyn Runner>,
    wait: std::time::Duration,
    sleep: fn(std::time::Duration),
    say: &dyn Fn(&str),
) -> i32 {
    let cl = ChargeLimit::new(cfg, runner);
    let Some(raw) = cl.stored() else {
        say(&format!("{} not written or holds no limit: nothing to do", cl.record().display()));
        return 0;
    };
    let Ok(want) = u32::try_from(raw) else {
        say(&format!("stored charge limit {raw} out of range"));
        return 1;
    };
    let step = std::time::Duration::from_secs(1);
    let deadline = std::time::Instant::now() + wait;
    while cl.find().is_none() && std::time::Instant::now() < deadline {
        sleep(step);
    }
    let (kind, files) = match cl.check(want) {
        Ok(pair) => pair,
        Err(e) => {
            say(&e.message);
            return 1;
        }
    };
    match cl.write_all(kind, &files, want) {
        Ok(_) => {
            let names = cl.names(&files);
            say(&format!("charge limit {want} % applied to {}", names.join(", ")));
            0
        }
        Err(e) => {
            say(&e.message);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{ok, refusals, temp_root, Bench, MockRunner, TempRoot};

    const BAT: &str = "/sys/class/power_supply/BAT0";

    fn battery(tag: &str) -> (TempRoot, Arc<MockRunner>) {
        let r = temp_root(tag);
        r.write(&format!("{BAT}/type"), "Battery\n");
        r.write(&format!("{BAT}/{END}"), "100\n");
        r.write(&format!("{BAT}/{START}"), "90\n");
        // A mouse's battery is not the computer's.
        r.write("/sys/class/power_supply/hid/type", "Battery\n");
        r.write("/sys/class/power_supply/hid/scope", "Device\n");
        r.write(&format!("/sys/class/power_supply/hid/{END}"), "100\n");
        (r, MockRunner::new(|_, _| ok("")))
    }

    fn bench(r: &TempRoot, run: &Arc<MockRunner>) -> Bench {
        Bench::new(&r.config(), Arc::new(ChargeLimit::new(r.config(), run.clone())))
    }

    #[test]
    fn the_limit_is_written_kept_and_the_boot_unit_enabled_once() {
        let (r, run) = battery("cl-set");
        r.write(PACKAGED_UNIT, "[Unit]\n");
        let b = bench(&r, &run);
        let v = b.json("SetChargeLimit", &(80u32,));
        assert_eq!((&v["applied"], &v["previous"], &v["persisted"]), (&json!(80), &json!(100), &json!(true)));
        assert_eq!(v["files"], json!([format!("{BAT}/{END}")]));
        assert_eq!(r.read(&format!("{BAT}/{END}")), "80\n");
        assert_eq!(r.read(&format!("{BAT}/{START}")), "75\n");
        assert_eq!(r.read(&format!("/sys/class/power_supply/hid/{END}")), "100\n");
        assert_eq!(run.lines(), [format!("Systemctl enable {UNIT_NAME}"), "Systemctl daemon-reload".into()]);
        let i = b.json("GetInfo", &());
        assert_eq!((&i["kind"], &i["current"], &i["stored"]), (&json!("standard"), &json!(80), &json!(80)));
        b.json("SetChargeLimit", &(90u32,));
        assert_eq!(run.lines().len(), 2, "an administrator's later choice stays");
        // Lower to 60 % (start drops to 55 %), then return to 100 %: start threshold must reset!
        b.json("SetChargeLimit", &(60u32,));
        assert_eq!((r.read(&format!("{BAT}/{END}")), r.read(&format!("{BAT}/{START}"))), ("60\n".into(), "55\n".into()));
        b.json("SetChargeLimit", &(100u32,));
        assert_eq!(r.read(&format!("{BAT}/{END}")), "100\n");
        assert_eq!(r.read(&format!("{BAT}/{START}")), "0\n", "start threshold resets so 56..99% can charge");
    }

    #[test]
    fn a_driver_that_does_not_take_the_value_gets_the_old_ones_back() {
        let (r, run) = battery("cl-undo");
        // The second battery's file cannot be written: it is read-only.
        let second = format!("/sys/class/power_supply/BAT1/{END}");
        r.write("/sys/class/power_supply/BAT1/type", "Battery\n");
        r.link(&second, "/dev/null");
        // A device file is no regular file: not a limit file at all.
        assert_eq!(bench(&r, &run).json("GetInfo", &())["files"], json!([format!("{BAT}/{END}")]));
        std::fs::remove_file(r.path(&second)).unwrap();
        r.write(&second, "100\n");
        let s = ChargeLimit::new(r.config(), run);
        let files = vec![r.path(&format!("{BAT}/{END}")), r.path("/sys/class/power_supply/BAT2/gone")];
        assert!(s.write_all(Kind::Standard, &files, 60).is_err());
        assert_eq!(r.read(&format!("{BAT}/{END}")), "100\n");
        assert_eq!(r.read(&format!("{BAT}/{START}")), "90\n");
    }

    #[test]
    fn wrong_values_never_reach_the_prompt() {
        let (r, run) = battery("cl-bad");
        let b = bench(&r, &run);
        for n in [0u32, 101, u32::MAX] {
            assert_eq!(b.error("SetChargeLimit", &(n,)), "Invalid", "{n}");
        }
        assert!(b.auth.asked.lock().unwrap().is_empty());
        // What the battery driver takes is looked at only after polkit.
        assert_eq!(b.error("SetChargeLimit", &(19u32,)), "Invalid");
        assert_eq!(b.auth.asked.lock().unwrap().len(), 1);
        let r = temp_root("cl-none");
        assert_eq!(bench(&r, &run).error("SetChargeLimit", &(80u32,)), "Invalid");
        assert_eq!(bench(&r, &run).json("GetInfo", &())["kind"], Value::Null);
        r.write(DRIVER_FILE, "100\n");
        let b = bench(&r, &run);
        assert_eq!(b.error("SetChargeLimit", &(90u32,)), "Invalid");
        assert_eq!(b.json("SetChargeLimit", &(80u32,))["kind"], "vendor");
        assert_eq!(r.read(DRIVER_FILE), "80\n");
        assert!(run.lines().is_empty(), "no packaged unit: nothing to enable");
    }

    #[test]
    fn refused_callers_change_nothing() {
        for (answer, gate, kind) in refusals() {
            let (r, run) = battery("cl-deny");
            let b = Bench::with(&r.config(), Arc::new(ChargeLimit::new(r.config(), run.clone())), answer, gate);
            assert_eq!(b.error("SetChargeLimit", &(80u32,)), kind);
            assert_eq!(r.read(&format!("{BAT}/{END}")), "100\n");
            assert!(!r.path("/var/lib/nfua-settings/charge-limit.json").exists());
        }
    }

    #[test]
    fn lg_laptop_prefers_battery_care_limit_over_generic_end_threshold() {
        // LG Gram exposes both generic charge_control_end_threshold and lg-laptop/battery_care_limit.
        let (r, run) = battery("cl-lg-both");
        r.write(DRIVER_FILE, "100\n");
        let b = bench(&r, &run);
        let info = b.json("GetInfo", &());
        assert_eq!((&info["kind"], &info["backend"], &info["choices"]), (&json!("vendor"), &json!("lg-laptop"), &json!([80, 100])));
        assert_eq!(info["files"], json!([DRIVER_FILE]));
        assert_eq!(b.error("SetChargeLimit", &(90u32,)), "Invalid");
        let applied = b.json("SetChargeLimit", &(80u32,));
        assert_eq!((&applied["backend"], &applied["applied"]), (&json!("lg-laptop"), &json!(80)));
        assert_eq!(r.read(DRIVER_FILE), "80\n");
        assert_eq!(r.read(&format!("{BAT}/{END}")), "100\n", "generic hook untouched");
        // Boot helper applies the stored 80% through the LG backend cleanly.
        r.write(DRIVER_FILE, "100\n");
        let msgs = std::sync::Mutex::new(Vec::<String>::new());
        assert_eq!(
            boot_apply_with(r.config(), run, std::time::Duration::ZERO, |_| {}, &|m| msgs.lock().unwrap().push(m.to_string())),
            0
        );
        assert_eq!(r.read(DRIVER_FILE), "80\n");
        assert!(msgs.lock().unwrap().iter().any(|m| m.contains("80 %")));
    }

    #[test]
    fn chargelimit_boot_handles_missing_record_missing_hw_and_all_backends() {
        let r = temp_root("cl-boot-empty");
        let run = MockRunner::new(|_, _| ok(""));
        assert_eq!(boot_apply_with(r.config(), run.clone(), std::time::Duration::ZERO, |_| {}, &|_| {}), 0);
        r.write("/var/lib/nfua-settings/charge-limit.json", r#"{"limit": 80}"#);
        assert_eq!(boot_apply_with(r.config(), run.clone(), std::time::Duration::ZERO, |_| {}, &|_| {}), 1);
        r.write("/sys/bus/platform/drivers/acer-wmi/acer-wmi/health_mode", "0\n");
        assert_eq!(boot_apply_with(r.config(), run, std::time::Duration::ZERO, |_| {}, &|_| {}), 0);
        assert_eq!(r.read("/sys/bus/platform/drivers/acer-wmi/acer-wmi/health_mode"), "1\n");
    }

    // ----- laptop page --------------------------------------------------------------------

    const LG: &str = "/sys/devices/platform/lg-laptop";
    const MMIO_PL1: &str = "/sys/class/powercap/intel-rapl-mmio:0/constraint_0_power_limit_uw";
    const MSR_PL1: &str = "/sys/class/powercap/intel-rapl:0/constraint_0_power_limit_uw";
    const MSR_MAX: &str = "/sys/class/powercap/intel-rapl:0/constraint_0_max_power_uw";

    fn thermald(active: bool) -> Arc<MockRunner> {
        MockRunner::new(move |t, a| match (t, a) {
            (Tool::Systemctl, ["is-active", _]) => ok(if active { "active\n" } else { "inactive\n" }),
            _ => ok(""),
        })
    }

    /// A laptop with the lg-laptop driver, Intel RAPL (MMIO clamped to 15 W) and an i915 display.
    fn vendor_laptop(tag: &str) -> TempRoot {
        let r = temp_root(tag);
        r.write(&format!("{BAT}/type"), "Battery\n");
        r.write("/sys/class/dmi/id/sys_vendor", "Vendor Inc.\n");
        r.write("/sys/class/dmi/id/product_name", "Laptop 16\n");
        r.write("/sys/class/dmi/id/chassis_type", "10\n");
        r.write(&format!("{LG}/fan_mode"), "0\n");
        r.write(DRIVER_FILE, "100\n");
        for k in ["fn_lock", "usb_charge", "reader_mode"] {
            r.write(&format!("{LG}/{k}"), "0\n");
        }
        r.write(MMIO_PL1, "15000000\n");
        r.write("/sys/class/powercap/intel-rapl-mmio:0/constraint_0_max_power_uw", "0\n");
        r.write(MSR_PL1, "64000000\n");
        r.write(MSR_MAX, "28000000\n");
        r.write("/usr/lib/systemd/system/thermald.service", "[Unit]\n");
        r.write("/sys/module/i915/parameters/enable_psr", "1\n");
        r
    }

    #[test]
    fn a_vendor_laptop_reports_every_control() {
        let r = vendor_laptop("lt-info");
        let run = thermald(true);
        let i = bench(&r, &run).json("GetLaptopInfo", &());
        assert_eq!((&i["is_laptop"], &i["vendor"], &i["product"]), (&json!(true), &json!("Vendor Inc."), &json!("Laptop 16")));
        let c = &i["cpu_power"];
        assert_eq!(
            (&c["supported"], &c["unlocked"], &c["pl1_watts"], &c["max_watts"], &c["mmio_present"]),
            (&json!(true), &json!(false), &json!(15), &json!(28), &json!(true))
        );
        assert_eq!((&c["thermald_active"], &c["thermald_installed"]), (&json!(true), &json!(true)));
        let f = &i["fan"];
        assert_eq!((&f["backend"], &f["current"]), (&json!("lg-laptop"), &json!("normal")));
        let ids: Vec<&str> = f["choices"].as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["normal", "silent", "performance", "no-noise"]);
        let b = &i["charge_limit"];
        assert_eq!((&b["kind"], &b["percent"], &b["values"]), (&json!("lg-laptop"), &json!(100), &json!([80, 100])));
        let p = &i["intel_psr"];
        assert_eq!((&p["supported"], &p["disabled"], &p["active_now"], &p["needs_reboot"]), (&json!(true), &json!(false), &json!(false), &json!(false)));
        let keys: Vec<&str> = i["extras"].as_array().unwrap().iter().map(|e| e["key"].as_str().unwrap()).collect();
        assert_eq!(keys, ["fn_lock", "usb_charge", "reader_mode"]);
        // The standard GetInfo keeps its old answer for this driver.
        let g = bench(&r, &run).json("GetInfo", &());
        assert_eq!((&g["kind"], &g["current"], &g["choices"]), (&json!("vendor"), &json!(100), &json!([80, 100])));
    }

    #[test]
    fn the_cpu_unlock_raises_mmio_never_lowers_msr_and_comes_back() {
        let r = vendor_laptop("lt-cpu");
        let run = thermald(true);
        let b = bench(&r, &run);
        let v = b.json("SetCpuPowerUnlock", &(true,));
        assert_eq!((&v["ok"], &v["unlocked"], &v["max_watts"], &v["pl1_watts"]), (&json!(true), &json!(true), &json!(28), &json!(28)));
        assert_eq!(r.read(MMIO_PL1), "28000000\n");
        assert_eq!(r.read(MSR_PL1), "64000000\n", "a higher MSR limit is never lowered");
        assert_eq!(r.read(CPU_STATE), "enabled=1\nwatts=28\n");
        let unit = r.read(CPU_UNIT);
        assert!(unit.contains("echo 28000000") && unit.contains("systemctl stop thermald"), "{unit}");
        assert!(unit.contains("ConditionACPower=true"), "boot unit must not stop thermald on battery: {unit}");
        assert!(unit.contains("$$(cat"), "systemd must not expand the shell's own variables");
        let lines: Vec<String> = run.lines().into_iter().filter(|l| !l.contains("is-active")).collect();
        assert!(lines.contains(&"Systemctl stop thermald.service".to_string()), "{lines:?}");
        assert!(lines.ends_with(&["Systemctl daemon-reload".into(), format!("Systemctl enable {CPU_UNIT_NAME}")]), "{lines:?}");

        run.calls.lock().unwrap().clear();
        let v = b.json("SetCpuPowerUnlock", &(false,));
        assert_eq!(v["ok"], json!(true));
        assert!(!r.path(CPU_STATE).exists() && !r.path(CPU_UNIT).exists() && !r.path(CPU_ORIG_STATE).exists());
        assert_eq!(r.read(MMIO_PL1), "15000000\n", "original MMIO PL1 restored on disable");
        assert_eq!(r.read(MSR_PL1), "64000000\n", "original MSR PL1 restored on disable");
        assert_eq!(
            run.lines().into_iter().filter(|l| !l.contains("is-active")).collect::<Vec<_>>(),
            [format!("Systemctl disable {CPU_UNIT_NAME}"), "Systemctl daemon-reload".into(), "Systemctl start thermald.service".into()]
        );
        // Polkit action ID is distinct from battery charge-limit.
        assert_eq!(
            b.auth.asked.lock().unwrap().last().map(|a| a.0.as_str()),
            Some(ACTION_CPU_UNLOCK)
        );
    }

    #[test]
    fn a_lower_msr_limit_is_raised_too() {
        let r = vendor_laptop("lt-msr");
        r.write(MSR_PL1, "12000000\n");
        let run = thermald(false);
        bench(&r, &run).json("SetCpuPowerUnlock", &(true,));
        assert_eq!(r.read(MSR_PL1), "28000000\n");
        // Upper safety cap at 125 W still holds.
        r.write(MSR_MAX, "400000000\n");
        assert_eq!(bench(&r, &run).json("GetLaptopInfo", &())["cpu_power"]["max_watts"], json!(125));
        // A fanless 6 W laptop must NEVER be clamped upward to 15 W.
        r.write(MMIO_PL1, "4000000\n");
        r.write(MSR_PL1, "4000000\n");
        r.write(MSR_MAX, "6000000\n");
        assert_eq!(bench(&r, &run).json("GetLaptopInfo", &())["cpu_power"]["max_watts"], json!(6));
        bench(&r, &run).json("SetCpuPowerUnlock", &(true,));
        assert_eq!(r.read(MMIO_PL1), "6000000\n");
        assert_eq!(r.read(MSR_PL1), "6000000\n");
        // Unreadable or zero rated max_power_uw must return NotSupported (never default to 28 W).
        std::fs::remove_file(r.path(CPU_STATE)).unwrap();
        std::fs::remove_file(r.path(CPU_UNIT)).unwrap();
        r.write(MSR_MAX, "0\n");
        assert_eq!(bench(&r, &run).json("GetLaptopInfo", &())["cpu_power"]["supported"], json!(false));
        assert_eq!(bench(&r, &run).json("GetLaptopInfo", &())["cpu_power"]["max_watts"], Value::Null);
        assert_eq!(bench(&r, &run).error("SetCpuPowerUnlock", &(true,)), "NotSupported");
        std::fs::remove_file(r.path(MSR_MAX)).unwrap();
        assert_eq!(bench(&r, &run).error("SetCpuPowerUnlock", &(true,)), "NotSupported");
    }

    #[test]
    fn fan_profiles_follow_the_detected_driver() {
        let r = vendor_laptop("lt-fan");
        let run = thermald(false);
        let b = bench(&r, &run);
        let v = b.json("SetFanProfile", &("performance",));
        assert_eq!((&v["backend"], &v["mode"]), (&json!("lg-laptop"), &json!("performance")));
        assert_eq!(r.read(&format!("{LG}/fan_mode")), "2\n");
        assert_eq!(r.read(FAN_STATE), "backend=lg-laptop\nmode=performance\n");
        assert_eq!(b.json("GetLaptopInfo", &())["fan"]["current"], json!("performance"));
        assert_eq!(b.error("SetFanProfile", &("turbo",)), "Invalid");
        assert_eq!(b.error("SetFanProfile", &("../../etc",)), "Invalid");
    }

    #[test]
    fn psr_fix_writes_and_removes_the_module_option() {
        let r = vendor_laptop("lt-psr");
        r.write("/usr/sbin/update-initramfs", "");
        let run = thermald(false);
        let b = bench(&r, &run);
        let v = b.json("SetIntelPsrFix", &(true,));
        assert_eq!((&v["disabled"], &v["needs_reboot"]), (&json!(true), &json!(true)));
        assert!(v["message"].as_str().unwrap().contains("Restart required"));
        assert_eq!(r.read(PSR_CONF), PSR_TEXT);
        assert!(run.lines().contains(&"UpdateInitramfs -u".to_string()));
        r.write(PSR_PARAM, "0\n");
        let p = b.json("GetLaptopInfo", &())["intel_psr"].clone();
        assert_eq!((&p["active_now"], &p["needs_reboot"]), (&json!(true), &json!(false)));
        let v = b.json("SetIntelPsrFix", &(false,));
        assert_eq!((&v["disabled"], &v["needs_reboot"]), (&json!(false), &json!(true)));
        assert!(!r.path(PSR_CONF).exists());
        // No update-initramfs: still done, with a note.
        std::fs::remove_file(r.path("/usr/sbin/update-initramfs")).unwrap();
        assert!(b.json("SetIntelPsrFix", &(true,))["message"].as_str().unwrap().contains("not installed"));
        // An i915 card without the module folder counts too.
        let r = temp_root("lt-psr-card");
        r.link("/sys/class/drm/card1/device/driver", "../../../bus/pci/drivers/i915");
        assert_eq!(bench(&r, &run).json("GetLaptopInfo", &())["intel_psr"]["supported"], json!(true));
    }

    #[test]
    fn vendor_switches_are_a_closed_list() {
        let r = vendor_laptop("lt-extra");
        let run = thermald(false);
        let b = bench(&r, &run);
        let v = b.json("SetLaptopExtra", &("usb_charge", true));
        assert_eq!((&v["key"], &v["enabled"]), (&json!("usb_charge"), &json!(true)));
        assert_eq!(r.read(&format!("{LG}/usb_charge")), "1\n");
        b.json("SetLaptopExtra", &("reader_mode", true));
        b.json("SetLaptopExtra", &("fn_lock", false));
        assert_eq!(r.read(&format!("{LG}/fn_lock")), "0\n");
        assert_eq!(b.error("SetLaptopExtra", &("battery_care_limit", true)), "Invalid");
        assert_eq!(b.error("SetLaptopExtra", &("../fan_mode", true)), "Invalid");
        std::fs::remove_file(r.path(&format!("{LG}/reader_mode"))).unwrap();
        assert_eq!(b.error("SetLaptopExtra", &("reader_mode", true)), "NotSupported");
        let extras = b.json("GetLaptopInfo", &())["extras"].clone();
        assert_eq!(extras.as_array().unwrap().len(), 2);
        assert_eq!(extras[0]["enabled"], json!(false));
        assert_eq!(extras[1]["enabled"], json!(true));
    }

    #[test]
    fn a_platform_profile_laptop_with_standard_thresholds() {
        let (r, run) = battery("lt-acpi");
        r.write("/sys/firmware/acpi/platform_profile", "balanced\n");
        r.write("/sys/firmware/acpi/platform_profile_choices", "low-power balanced performance\n");
        let b = bench(&r, &run);
        let i = b.json("GetLaptopInfo", &());
        assert_eq!((&i["fan"]["backend"], &i["fan"]["current"]), (&json!("acpi-platform"), &json!("balanced")));
        assert_eq!(i["fan"]["choices"][0], json!({"id": "low-power", "label": "Low power"}));
        assert_eq!((&i["charge_limit"]["kind"], &i["charge_limit"]["percent"]), (&json!("standard"), &json!(100)));
        assert_eq!(i["charge_limit"]["values"], Value::Null);
        assert_eq!(i["cpu_power"]["supported"], json!(false), "no RAPL");
        assert_eq!(i["intel_psr"]["supported"], json!(false));
        assert_eq!(b.json("SetFanProfile", &("low-power",))["backend"], "acpi-platform");
        assert_eq!(r.read("/sys/firmware/acpi/platform_profile"), "low-power\n");
        assert_eq!(b.error("SetFanProfile", &("cool",)), "Invalid");
        assert_eq!(b.error("SetCpuPowerUnlock", &(true,)), "NotSupported");
        assert_eq!(b.error("SetIntelPsrFix", &(true,)), "NotSupported");
    }

    #[test]
    fn other_fan_drivers_are_found_in_order() {
        let run = thermald(false);
        let r = temp_root("lt-policy");
        r.write("/sys/devices/platform/asus-nb-wmi/throttle_thermal_policy", "0\n");
        r.write("/sys/firmware/acpi/platform_profile", "balanced\n");
        r.write("/sys/firmware/acpi/platform_profile_choices", "balanced\n");
        bench(&r, &run).json("SetFanProfile", &("silent",));
        assert_eq!(r.read("/sys/devices/platform/asus-nb-wmi/throttle_thermal_policy"), "2\n");
        let r = temp_root("lt-pwm");
        r.write("/sys/class/hwmon/hwmon3/name", "dell_smm\n");
        r.write("/sys/class/hwmon/hwmon3/pwm1_enable", "2\n");
        r.write("/sys/class/hwmon/hwmon3/pwm2_enable", "3\n");
        r.write("/sys/class/hwmon/hwmon3/pwm1", "128\n");
        // Unknown / non-EC hwmon devices (GPU, Super-I/O) must NEVER be written.
        r.write("/sys/class/hwmon/hwmon4/name", "amdgpu\n");
        r.write("/sys/class/hwmon/hwmon4/pwm1_enable", "2\n");
        let b = bench(&r, &run);
        assert_eq!(b.json("GetLaptopInfo", &())["fan"]["current"], json!("auto"));
        b.json("SetFanProfile", &("max",));
        assert_eq!(
            b.auth.asked.lock().unwrap().last().map(|a| a.0.as_str()),
            Some(ACTION_FAN_PROFILE)
        );
        assert_eq!((r.read("/sys/class/hwmon/hwmon3/pwm1_enable"), r.read("/sys/class/hwmon/hwmon3/pwm2_enable")), ("0\n".into(), "0\n".into()));
        assert_eq!(r.read("/sys/class/hwmon/hwmon4/pwm1_enable"), "2\n", "non-EC hwmon untouched");
        assert_eq!(r.read("/sys/class/hwmon/hwmon3/pwm1"), "128\n");
        // Returning to auto restores each PWM channel's original value (including 3).
        b.json("SetFanProfile", &("auto",));
        assert_eq!((r.read("/sys/class/hwmon/hwmon3/pwm1_enable"), r.read("/sys/class/hwmon/hwmon3/pwm2_enable")), ("2\n".into(), "3\n".into()));
        assert!(!r.path(FAN_PWM_ORIG_STATE).exists());

        // Without any allowlisted EC hwmon driver, hwmon PWM fan control is not offered.
        let r_gpu_only = temp_root("lt-pwm-gpu-only");
        r_gpu_only.write("/sys/class/hwmon/hwmon0/name", "nct6775\n");
        r_gpu_only.write("/sys/class/hwmon/hwmon0/pwm1_enable", "2\n");
        assert_eq!(bench(&r_gpu_only, &run).error("SetFanProfile", &("max",)), "NotSupported");
        assert_eq!(r_gpu_only.read("/sys/class/hwmon/hwmon0/pwm1_enable"), "2\n");
    }

    #[test]
    fn vpc_conservation_and_fan_mode() {
        let r = temp_root("lt-vpc");
        let vpc = "/sys/bus/platform/drivers/ideapad_acpi/VPC2004:00";
        r.write(&format!("{vpc}/conservation_mode"), "0\n");
        r.write(&format!("{vpc}/fan_mode"), "0\n");
        r.write(&format!("{vpc}/fn_lock"), "1\n");
        r.write(&format!("{vpc}/usb_charging"), "0\n");
        r.write("/sys/class/dmi/id/chassis_type", "31\n");
        let run = thermald(false);
        let b = bench(&r, &run);
        let i = b.json("GetLaptopInfo", &());
        assert_eq!(i["is_laptop"], json!(true), "a convertible chassis");
        assert_eq!((&i["charge_limit"]["kind"], &i["charge_limit"]["percent"]), (&json!("ideapad-acpi"), &json!(100)));
        assert_eq!(i["charge_limit"]["values"], json!([60, 100]));
        assert_eq!(i["fan"]["backend"], json!("ideapad-acpi"));
        assert_eq!(i["extras"][0], json!({"key": "fn_lock", "label": "Fn Lock", "description": i["extras"][0]["description"], "enabled": true}));
        assert_eq!(b.error("SetChargeLimit", &(80u32,)), "Invalid");
        assert_eq!(b.json("SetChargeLimit", &(60u32,))["backend"], "ideapad-acpi");
        assert_eq!(r.read(&format!("{vpc}/conservation_mode")), "1\n");
        assert_eq!(b.json("GetInfo", &())["current"], json!(60));
        b.json("SetChargeLimit", &(100u32,));
        assert_eq!(r.read(&format!("{vpc}/conservation_mode")), "0\n");
        b.json("SetLaptopExtra", &("usb_charge", true));
        assert_eq!(r.read(&format!("{vpc}/usb_charging")), "1\n");
        // IdeaPad fan_mode ABI: 0 = Super Silent, 1 = Standard, 4 = Efficient Cooling (NEVER 2 = Dust Cleaning!).
        b.json("SetFanProfile", &("silent",));
        assert_eq!(r.read(&format!("{vpc}/fan_mode")), "0\n");
        b.json("SetFanProfile", &("auto",));
        assert_eq!(r.read(&format!("{vpc}/fan_mode")), "1\n");
        b.json("SetFanProfile", &("performance",));
        assert_eq!(r.read(&format!("{vpc}/fan_mode")), "4\n");
        // When ACPI platform_profile is also exposed, prefer it over legacy ideapad fan_mode.
        r.write("/sys/firmware/acpi/platform_profile", "balanced\n");
        r.write("/sys/firmware/acpi/platform_profile_choices", "low-power balanced performance\n");
        assert_eq!(b.json("GetLaptopInfo", &())["fan"]["backend"], json!("acpi-platform"));
        b.json("SetFanProfile", &("low-power",));
        assert_eq!(r.read("/sys/firmware/acpi/platform_profile"), "low-power\n");
        assert_eq!(r.read(&format!("{vpc}/fan_mode")), "4\n", "legacy fan_mode untouched when platform_profile active");
    }

    #[test]
    fn health_mode_and_threshold_pair_charge_files() {
        let run = thermald(false);
        let r = temp_root("lt-health");
        r.write("/sys/bus/platform/drivers/acer-wmi/acer-wmi/health_mode", "0\n");
        let b = bench(&r, &run);
        assert_eq!(b.json("GetInfo", &())["choices"], json!([80, 100]));
        b.json("SetChargeLimit", &(80u32,));
        assert_eq!(r.read("/sys/bus/platform/drivers/acer-wmi/acer-wmi/health_mode"), "1\n");
        let r = temp_root("lt-pair");
        r.write(HUAWEI_FILE, "0 100\n");
        let b = bench(&r, &run);
        assert_eq!(b.json("GetInfo", &())["current"], json!(100));
        b.json("SetChargeLimit", &(80u32,));
        assert_eq!(r.read(HUAWEI_FILE), "75 80\n");
        assert_eq!(b.json("GetLaptopInfo", &())["charge_limit"]["percent"], json!(80));
        assert_eq!(b.error("SetChargeLimit", &(10u32,)), "Invalid");
    }

    #[test]
    fn a_desktop_is_no_laptop_and_every_change_is_refused() {
        let r = temp_root("lt-desktop");
        r.write("/sys/class/dmi/id/chassis_type", "3\n");
        // A desktop with RAPL and a mouse battery still has no laptop controls.
        r.write(MSR_PL1, "125000000\n");
        r.write("/sys/class/power_supply/hid/type", "Battery\n");
        r.write("/sys/class/power_supply/hid/scope", "Device\n");
        let run = thermald(true);
        let b = bench(&r, &run);
        let i = b.json("GetLaptopInfo", &());
        assert_eq!((&i["is_laptop"], &i["cpu_power"]["supported"], &i["fan"]["supported"]), (&json!(false), &json!(false), &json!(false)));
        assert_eq!((&i["charge_limit"]["supported"], &i["extras"]), (&json!(false), &json!([])));
        assert_eq!(b.error("SetCpuPowerUnlock", &(true,)), "NotSupported");
        assert_eq!(b.error("SetFanProfile", &("auto",)), "NotSupported");
        assert_eq!(b.error("SetIntelPsrFix", &(true,)), "NotSupported");
        assert_eq!(b.error("SetLaptopExtra", &("fn_lock", true)), "NotSupported");
        assert_eq!(r.read(MSR_PL1), "125000000\n");
        // Polkit comes first (GetLaptopInfo without a prompt, then the four changes); the hardware
        // is looked at only for an authorized caller.
        assert_eq!(b.auth.asked.lock().unwrap().len(), 5);
        assert!(run.lines().iter().all(|l| !l.contains("stop")));
        // Unknown switches and malformed fan names are refused before the prompt.
        assert_eq!(b.error("SetLaptopExtra", &("../x", true)), "Invalid");
        assert_eq!(b.error("SetFanProfile", &("a b",)), "Invalid");
        assert_eq!(b.auth.asked.lock().unwrap().len(), 5);
    }

    #[test]
    fn a_refused_caller_learns_nothing_about_the_hardware() {
        // A desktop without any battery control: a refused caller gets the refusal, not
        // "this computer has no battery charge limit".
        let r = temp_root("cl-probe");
        r.write("/sys/class/dmi/id/chassis_type", "3\n");
        for (answer, gate, kind) in refusals() {
            let run = thermald(true);
            let b = Bench::with(&r.config(), Arc::new(ChargeLimit::new(r.config(), run.clone())), answer, gate);
            assert_eq!(b.error("SetChargeLimit", &(80u32,)), kind);
            assert_eq!(b.error("SetCpuPowerUnlock", &(true,)), kind);
            assert_eq!(b.error("SetFanProfile", &("silent",)), kind);
            assert_eq!(b.error("SetIntelPsrFix", &(true,)), kind);
            assert_eq!(b.error("SetLaptopExtra", &("fn_lock", true)), kind);
            assert!(run.lines().is_empty(), "nothing ran for a refused caller");
        }
    }

    #[test]
    fn laptop_info_needs_an_active_session_and_is_rate_limited() {
        let r = vendor_laptop("lt-probe");
        let run = thermald(true);
        let denied = Bench::with(&r.config(), Arc::new(ChargeLimit::new(r.config(), run.clone())), Ok(crate::polkit::Verdict::Denied), Arc::new(crate::testing::OpenGate));
        assert_eq!(denied.error("GetLaptopInfo", &()), "NotAuthorized");
        assert!(run.lines().is_empty(), "systemctl never ran for a refused caller");
        let b = bench(&r, &run);
        let mut busy = 0;
        for _ in 0..40 {
            match b.call("GetLaptopInfo", &()) {
                Ok(_) => {}
                Err(e) => {
                    assert!(e.name().ends_with(".Busy"), "{e:?}");
                    busy += 1;
                }
            }
        }
        assert!(busy >= 10, "a flood is cut short ({busy} refused)");
        assert_eq!(b.auth.asked.lock().unwrap()[0], (ACTIVE_READ.to_string(), false), "no prompt for a read");
    }

    #[test]
    fn refused_callers_change_no_laptop_setting() {
        for (answer, gate, kind) in refusals() {
            let r = vendor_laptop("lt-deny");
            let run = thermald(true);
            let b = Bench::with(&r.config(), Arc::new(ChargeLimit::new(r.config(), run.clone())), answer, gate);
            assert_eq!(b.error("SetCpuPowerUnlock", &(true,)), kind);
            assert_eq!(b.error("SetFanProfile", &("silent",)), kind);
            assert_eq!(b.error("SetIntelPsrFix", &(true,)), kind);
            assert_eq!(b.error("SetLaptopExtra", &("fn_lock", true)), kind);
            assert_eq!(r.read(MMIO_PL1), "15000000\n");
            assert_eq!(r.read(&format!("{LG}/fan_mode")), "0\n");
            assert_eq!(r.read(&format!("{LG}/fn_lock")), "0\n");
            assert!(!r.path(PSR_CONF).exists() && !r.path(CPU_STATE).exists());
            assert!(run.lines().iter().all(|l| l.contains("is-active")), "{:?}", run.lines());
        }
    }
}
