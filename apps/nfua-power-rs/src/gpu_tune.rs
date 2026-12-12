//! Power plan → GPU responsiveness tuning.
//!
//! Every time a power plan is applied (window click, `--plan`, D-Bus, daemon start, AC ↔ battery
//! change) the graphics card follows it:
//!
//! | plan              | PowerMizer: desktop / laptop on AC | PowerMizer: laptop on battery | helper plan       |
//! |-------------------|------------------------------------|-------------------------------|-------------------|
//! | `power-saver`     | Auto (2)                           | Auto (2)                      | `power-saver`     |
//! | `balanced`        | Auto (2)                           | Auto (2)                      | `balanced`        |
//! | `performance`     | Adaptive (0)                       | Auto (2)                      | `performance`     |
//! | `max-performance` | Prefer Maximum Performance (1)     | Adaptive (0)                  | `max-performance` |
//!
//! A laptop on battery never gets Prefer Maximum Performance (full-wattage P0/P2 clocks).
//!
//! Two independent, best-effort steps run off the caller's thread with a short time limit:
//! 1. `nvidia-settings -a [gpu:0]/GpuPowerMizerMode=<mode>`, only when `/dev/nvidiactl`, `DISPLAY`
//!    and the `nvidia-settings` binary all exist (silent no-op on other cards / headless), and only
//!    when `~/.config/nfua/settings/gpu.json` does not say `"powermizer_follow_plan": false`.
//! 2. `io.github.nfuaos.Gpu1.ApplyPowerPlan(plan)` then `io.github.nfuaos.Gpu1.ApplyCpuPowerPlan(plan)`
//!    on the system bus (GPU clock floor, then CPU governor / EPP / min clock); an older helper
//!    without a method (or no helper at all) is ignored quietly, and one failing call never stops
//!    the other.
//!
//! Unit tests, hidden test sessions, automation sessions (agent-session env, `NFUA_AUTOMATION`),
//! `NFUA_POWER_TEST` and `NFUA_POWER_DRY_RUN` never reach the real tool or the real bus.

use crate::cooling;
use crate::power;
use crate::ui;
use nfua_common_rs::paths::{self, XdgKind};
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub const GPU_DEST: &str = "io.github.nfuaos.Gpu1";
pub const GPU_PATH: &str = "/io/github/nfuaos/Gpu1";
pub const GPU_IFACE: &str = "io.github.nfuaos.Gpu1";
pub const GPU_METHOD: &str = "ApplyPowerPlan";
pub const CPU_METHOD: &str = "ApplyCpuPowerPlan";
/// Helper methods called for every plan application, in order.
pub const HELPER_METHODS: [&str; 2] = [GPU_METHOD, CPU_METHOD];
pub const AC_TYPES: [&str; 2] = ["Mains", "USB"];
pub const NVIDIA_CTL: &str = "/dev/nvidiactl";
pub const NVIDIA_SETTINGS: &str = "nvidia-settings";
/// Upper bound on how long a caller that waits (CLI `--plan`) may be held up by GPU tuning.
pub const TIMEOUT: Duration = Duration::from_secs(2);

/// NVIDIA `GpuPowerMizerMode` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerMizer {
    Adaptive = 0,
    PreferMaximum = 1,
    Auto = 2,
}

impl PowerMizer {
    pub fn value(self) -> u8 {
        self as u8
    }
}

/// What a plan asks of the graphics card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuPlan {
    pub powermizer: PowerMizer,
    pub helper_plan: &'static str,
}

/// Where the power comes from right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PowerSource {
    pub is_laptop: bool,
    pub on_battery: bool,
}

#[cfg(test)]
impl PowerSource {
    pub const DESKTOP: PowerSource = PowerSource { is_laptop: false, on_battery: false };
    pub const LAPTOP_AC: PowerSource = PowerSource { is_laptop: true, on_battery: false };
    pub const LAPTOP_BATTERY: PowerSource = PowerSource { is_laptop: true, on_battery: true };
}

impl PowerSource {
    /// Only a laptop can be "on battery" (a desktop with a UPS or wireless mouse is not).
    pub fn battery_mode(&self) -> bool {
        self.is_laptop && self.on_battery
    }

    /// From the live sysfs (for callers without a UPower snapshot, e.g. the CLI).
    pub fn detect() -> Self {
        Self::detect_in(Path::new(ui::POWER_SUPPLY_DIR), Path::new(ui::DMI_CHASSIS_TYPE))
    }

    pub fn detect_in(power_supply_dir: &Path, dmi_chassis: &Path) -> Self {
        let is_laptop = ui::detect_form_factor_in(power_supply_dir, dmi_chassis) == ui::FormFactor::Laptop;
        let on_battery = is_laptop && sysfs_on_battery(power_supply_dir);
        PowerSource { is_laptop, on_battery }
    }
}

/// On battery = there are AC supplies and none is online; without any AC supply entry, a
/// system battery that reports `Discharging`.
fn sysfs_on_battery(dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    let read = |p: PathBuf| fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default();
    let (mut ac_seen, mut ac_online, mut discharging) = (false, false, false);
    for e in rd.flatten() {
        let d = e.path();
        let ty = read(d.join("type"));
        if AC_TYPES.contains(&ty.as_str()) {
            ac_seen = true;
            ac_online |= read(d.join("online")) == "1";
        } else if ty == "Battery" && read(d.join("scope")) != "Device" {
            discharging |= read(d.join("status")).eq_ignore_ascii_case("Discharging");
        }
    }
    if ac_seen {
        !ac_online
    } else {
        discharging
    }
}

/// Plan (any alias accepted by [`power::normalize_plan`]) → GPU tuning on a desktop / on AC;
/// `None` for unknown names.
#[cfg(test)]
pub fn gpu_plan_for(plan: &str) -> Option<GpuPlan> {
    gpu_plan_for_source(plan, PowerSource::DESKTOP)
}

/// [`gpu_plan_for`] for a given power source: a laptop on battery is held one PowerMizer step
/// lower and never gets Prefer Maximum Performance.
pub fn gpu_plan_for_source(plan: &str, src: PowerSource) -> Option<GpuPlan> {
    let bat = src.battery_mode();
    let (powermizer, helper_plan) = match power::normalize_plan(plan).as_str() {
        "power-saver" => (PowerMizer::Auto, "power-saver"),
        "balanced" => (PowerMizer::Auto, "balanced"),
        "performance" if bat => (PowerMizer::Auto, "performance"),
        "performance" => (PowerMizer::Adaptive, "performance"),
        "max-performance" if bat => (PowerMizer::Adaptive, "max-performance"),
        "max-performance" => (PowerMizer::PreferMaximum, "max-performance"),
        _ => return None,
    };
    Some(GpuPlan { powermizer, helper_plan })
}

/// `~/.config/nfua/settings/gpu.json`.
pub fn gpu_settings_file() -> PathBuf {
    paths::xdg_base(XdgKind::Config)
        .join("nfua")
        .join("settings")
        .join("gpu.json")
}

/// Whether PowerMizer follows the power plan, given the parsed `gpu.json` (missing file,
/// junk, or a missing / non-boolean key all mean "follow").
pub fn powermizer_follows_plan(gpu_json: Option<&Value>) -> bool {
    gpu_json
        .and_then(|v| v.get("powermizer_follow_plan"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn read_gpu_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// The process situation the safety gate looks at.
#[derive(Debug, Clone, Copy, Default)]
pub struct Gate {
    pub unit_test: bool,
    pub hidden_test: bool,
    pub automation: bool,
    pub power_test: bool,
    pub dry_run: bool,
}

impl Gate {
    pub fn current() -> Self {
        let set = |k: &str| env::var(k).map(|v| !v.is_empty() && v != "0").unwrap_or(false);
        Gate {
            unit_test: cfg!(test),
            hidden_test: power::in_test(),
            automation: cooling::in_automation(),
            power_test: set("NFUA_POWER_TEST"),
            dry_run: set("NFUA_POWER_DRY_RUN"),
        }
    }

    /// `None` = live calls allowed; otherwise why they are refused.
    pub fn refusal(&self) -> Option<&'static str> {
        if self.unit_test {
            Some("unit test")
        } else if self.hidden_test {
            Some("hidden test session")
        } else if self.automation {
            Some("automation session")
        } else if self.power_test {
            Some("NFUA_POWER_TEST")
        } else if self.dry_run {
            Some("dry run")
        } else {
            None
        }
    }
}

/// The concrete steps for one plan application, decided without touching anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Steps {
    /// `nvidia-settings` arguments, or `None` when PowerMizer is left alone.
    pub nvidia_args: Option<Vec<String>>,
    /// `ApplyPowerPlan` / `ApplyCpuPowerPlan` argument.
    pub helper_plan: &'static str,
}

impl Steps {
    /// The helper calls, in order: `(method, plan)`.
    pub fn helper_calls(&self) -> Vec<(&'static str, &'static str)> {
        HELPER_METHODS.iter().map(|m| (*m, self.helper_plan)).collect()
    }
}

/// Decide the steps for `plan` on a desktop / on AC: `nvidia_present` = `/dev/nvidiactl` +
/// `DISPLAY` + the binary.
#[cfg(test)]
pub fn plan_steps(plan: &str, gpu_json: Option<&Value>, nvidia_present: bool) -> Option<Steps> {
    plan_steps_for(plan, PowerSource::DESKTOP, gpu_json, nvidia_present)
}

const PCI_DEVICES_DIR: &str = "/sys/bus/pci/devices";
const NVIDIA_VENDOR: &str = "0x10de";

fn normal_pci_bus(bus: &str) -> String {
    let b = bus.trim().to_ascii_lowercase();
    match b.split_once(':') {
        Some((dom, rest)) if rest.matches(':').count() == 1 => match u32::from_str_radix(dom, 16) {
            Ok(d) => format!("{d:04x}:{rest}"),
            Err(_) => b,
        },
        _ => b,
    }
}

/// Detect the 0-based NVIDIA GPU index for `nvidia-settings` (`[gpu:<idx>]`) without waking
/// RTD3-suspended cards:
/// 1. Explicit `gpu_index` in `gpu.json` if set.
/// 2. Matching `card` PCI bus in `gpu.json` against NVIDIA display PCI devices (sorted by bus).
/// 3. The NVIDIA display PCI device with `boot_vga == 1` on multi-GPU setups.
/// 4. Safe fallback to `0` (`[gpu:0]`).
pub fn detect_nvidia_gpu_index_in(pci_dir: &Path, gpu_json: Option<&Value>) -> u32 {
    if let Some(idx) = gpu_json
        .and_then(|v| v.get("gpu_index"))
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
    {
        return idx;
    }
    let Ok(rd) = fs::read_dir(pci_dir) else {
        return 0;
    };
    let read = |p: PathBuf| fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default();
    let mut nv_gpus: Vec<(String, bool)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let dir = e.path();
            let vendor = read(dir.join("vendor"));
            let class = read(dir.join("class"));
            if vendor.eq_ignore_ascii_case(NVIDIA_VENDOR)
                && class.to_ascii_lowercase().starts_with("0x03")
            {
                let boot_vga = read(dir.join("boot_vga")) == "1";
                Some((normal_pci_bus(&name), boot_vga))
            } else {
                None
            }
        })
        .collect();
    nv_gpus.sort_by(|a, b| a.0.cmp(&b.0));
    if nv_gpus.is_empty() {
        return 0;
    }
    if let Some(card) = gpu_json.and_then(|v| v.get("card")).and_then(Value::as_str) {
        let want = normal_pci_bus(card);
        if let Some(pos) = nv_gpus.iter().position(|(bus, _)| *bus == want) {
            return pos as u32;
        }
    }
    nv_gpus
        .iter()
        .position(|(_, boot_vga)| *boot_vga)
        .map(|pos| pos as u32)
        .unwrap_or(0)
}

pub fn detect_nvidia_gpu_index(gpu_json: Option<&Value>) -> u32 {
    detect_nvidia_gpu_index_in(Path::new(PCI_DEVICES_DIR), gpu_json)
}

/// [`plan_steps`] for a given power source.
#[cfg(test)]
pub fn plan_steps_for(
    plan: &str,
    src: PowerSource,
    gpu_json: Option<&Value>,
    nvidia_present: bool,
) -> Option<Steps> {
    let idx = gpu_json
        .and_then(|v| v.get("gpu_index"))
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0);
    plan_steps_for_gpu(plan, src, gpu_json, nvidia_present, idx)
}

/// [`plan_steps_for`] targeting a specific detected NVIDIA GPU index (`[gpu:<gpu_index>]`).
pub fn plan_steps_for_gpu(
    plan: &str,
    src: PowerSource,
    gpu_json: Option<&Value>,
    nvidia_present: bool,
    gpu_index: u32,
) -> Option<Steps> {
    let g = gpu_plan_for_source(plan, src)?;
    let nvidia_args = (nvidia_present && powermizer_follows_plan(gpu_json)).then(|| {
        vec![
            "-a".to_string(),
            format!("[gpu:{gpu_index}]/GpuPowerMizerMode={}", g.powermizer.value()),
        ]
    });
    Some(Steps {
        nvidia_args,
        helper_plan: g.helper_plan,
    })
}

fn nvidia_settings_exe() -> Option<PathBuf> {
    if !Path::new(NVIDIA_CTL).exists() {
        return None;
    }
    if env::var("DISPLAY").unwrap_or_default().is_empty() {
        return None;
    }
    power::which(NVIDIA_SETTINGS)
}

fn run_nvidia_settings(exe: &Path, args: &[String], deadline: Instant) -> Result<(), String> {
    let mut child = Command::new(exe)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("nvidia-settings: {e}"))?;
    loop {
        match child.try_wait() {
            Ok(Some(st)) if st.success() => return Ok(()),
            Ok(Some(st)) => return Err(format!("nvidia-settings: {st}")),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("nvidia-settings: timed out".into());
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(format!("nvidia-settings: {e}")),
        }
    }
}

/// D-Bus errors that only mean "no helper / an older helper": not worth a word.
pub fn is_benign_dbus_error(name: &str) -> bool {
    matches!(
        name,
        "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.UnknownObject"
            | "org.freedesktop.DBus.Error.UnknownInterface"
            | "org.freedesktop.DBus.Error.NameHasNoOwner"
            | "org.freedesktop.DBus.Error.Spawn.ServiceNotFound"
    )
}

fn call_helper(bus: &zbus::blocking::Connection, method: &str, plan: &str) -> Result<(), String> {
    match bus.call_method(Some(GPU_DEST), GPU_PATH, Some(GPU_IFACE), method, &(plan,)) {
        Ok(_) => Ok(()),
        Err(zbus::Error::MethodError(name, _, _)) if is_benign_dbus_error(name.as_str()) => Ok(()),
        Err(e) => Err(format!("{GPU_IFACE}.{method}: {e}")),
    }
}

/// Run every helper call of `steps` through `call`; each one runs even when an earlier one
/// failed. Returns the error notes.
pub fn run_helper_calls<F>(steps: &Steps, mut call: F) -> Vec<String>
where
    F: FnMut(&str, &str) -> Result<(), String>,
{
    steps
        .helper_calls()
        .into_iter()
        .filter_map(|(method, plan)| call(method, plan).err())
        .collect()
}

/// Outcome of one dispatch (for the CLI / logs; callers may ignore it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Skipped(String),
    Done(Vec<String>),
    Pending,
}

/// Apply the GPU side of `plan` in the background. With `wait = Some(d)` the caller waits at most
/// `d` (capped at [`TIMEOUT`]) for the result; with `None` it returns at once.
/// The power source is read from sysfs; the daemon passes its UPower view via [`dispatch_for`].
pub fn dispatch(plan: &str, wait: Option<Duration>) -> Outcome {
    let gate = Gate::current();
    if let Some(why) = gate.refusal() {
        return Outcome::Skipped(format!("GPU tuning skipped ({why})"));
    }
    dispatch_with_gate(plan, PowerSource::detect(), wait, gate)
}

/// [`dispatch`] with a known power source.
pub fn dispatch_for(plan: &str, src: PowerSource, wait: Option<Duration>) -> Outcome {
    dispatch_with_gate(plan, src, wait, Gate::current())
}

struct DesiredJob {
    plan: String,
    src: PowerSource,
    nv: Option<PathBuf>,
    steps: Steps,
}

struct WorkerSlot {
    desired: Option<DesiredJob>,
    waiters: Vec<mpsc::Sender<Vec<String>>>,
}

/// Single dedicated serialized worker consuming a coalesced latest-desired `(plan, PowerSource)` slot
/// so rapid plan / AC-battery transitions never race out-of-order across detached threads.
struct GpuWorker {
    slot: Mutex<WorkerSlot>,
    cv: Condvar,
}

impl GpuWorker {
    fn start<F>(exec: F) -> Arc<Self>
    where
        F: Fn(DesiredJob) -> Vec<String> + Send + 'static,
    {
        let w = Arc::new(Self {
            slot: Mutex::new(WorkerSlot {
                desired: None,
                waiters: Vec::new(),
            }),
            cv: Condvar::new(),
        });
        let bg = Arc::clone(&w);
        let _ = thread::Builder::new()
            .name("nfua-power-gpu".into())
            .spawn(move || loop {
                let (job, waiters) = {
                    let mut g = bg.slot.lock().unwrap_or_else(|e| {
                        eprintln!("nfua-powerd: warning: GpuWorker mutex poisoned; recovering");
                        e.into_inner()
                    });
                    while g.desired.is_none() {
                        g = bg.cv.wait(g).unwrap_or_else(|e| {
                            eprintln!("nfua-powerd: warning: GpuWorker condvar mutex poisoned; recovering");
                            e.into_inner()
                        });
                    }
                    let job = g.desired.take().unwrap();
                    let waiters = std::mem::take(&mut g.waiters);
                    (job, waiters)
                };
                let notes = exec(job);
                for tx in waiters {
                    let _ = tx.send(notes.clone());
                }
            });
        w
    }

    fn submit(&self, job: DesiredJob, wait: Option<Duration>) -> Outcome {
        let rx = {
            let mut g = self.slot.lock().unwrap_or_else(|e| {
                eprintln!("nfua-powerd: warning: GpuWorker mutex poisoned; recovering");
                e.into_inner()
            });
            g.desired = Some(job);
            let rx = if wait.is_some() {
                let (tx, rx) = mpsc::channel();
                g.waiters.push(tx);
                Some(rx)
            } else {
                None
            };
            self.cv.notify_one();
            rx
        };
        match (wait, rx) {
            (Some(d), Some(rx)) => match rx.recv_timeout(d.min(TIMEOUT)) {
                Ok(notes) => Outcome::Done(notes),
                Err(_) => Outcome::Pending,
            },
            _ => Outcome::Pending,
        }
    }
}

fn live_worker() -> &'static Arc<GpuWorker> {
    static WORKER: OnceLock<Arc<GpuWorker>> = OnceLock::new();
    WORKER.get_or_init(|| {
        GpuWorker::start(|job| {
            let _ = (&job.plan, job.src);
            let deadline = Instant::now() + TIMEOUT;
            let mut notes = Vec::new();
            if let (Some(exe), Some(args)) = (job.nv, job.steps.nvidia_args.as_ref()) {
                if let Err(e) = run_nvidia_settings(&exe, args, deadline) {
                    notes.push(e);
                }
            }
            match power::safe_system_bus() {
                Ok(bus) => {
                    notes.extend(run_helper_calls(&job.steps, |m, p| call_helper(&bus, m, p)))
                }
                Err(e) => notes.push(e),
            }
            notes
        })
    })
}

pub fn dispatch_with_gate(plan: &str, src: PowerSource, wait: Option<Duration>, gate: Gate) -> Outcome {
    if let Some(why) = gate.refusal() {
        return Outcome::Skipped(format!("GPU tuning skipped ({why})"));
    }
    let gpu_json = read_gpu_json(&gpu_settings_file());
    let nv = nvidia_settings_exe();
    let gpu_index = if nv.is_some() {
        detect_nvidia_gpu_index(gpu_json.as_ref())
    } else {
        0
    };
    let Some(steps) = plan_steps_for_gpu(plan, src, gpu_json.as_ref(), nv.is_some(), gpu_index) else {
        return Outcome::Skipped(format!("GPU tuning skipped (unknown plan {plan:?})"));
    };
    live_worker().submit(
        DesiredJob {
            plan: plan.to_string(),
            src,
            nv,
            steps,
        },
        wait,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_plan_to_gpu_mapping() {
        let cases = [
            ("power-saver", PowerMizer::Auto, 2, "power-saver"),
            ("balanced", PowerMizer::Auto, 2, "balanced"),
            ("performance", PowerMizer::Adaptive, 0, "performance"),
            ("max-performance", PowerMizer::PreferMaximum, 1, "max-performance"),
        ];
        for (plan, pm, val, helper) in cases {
            let g = gpu_plan_for(plan).unwrap();
            assert_eq!(g.powermizer, pm, "{plan}");
            assert_eq!(g.powermizer.value(), val, "{plan}");
            assert_eq!(g.helper_plan, helper, "{plan}");
        }
    }

    #[test]
    fn test_plan_aliases() {
        for alias in ["ultimate-performance", "ultimate", "max", "Maximum_Performance"] {
            let g = gpu_plan_for(alias).unwrap();
            assert_eq!((g.powermizer.value(), g.helper_plan), (1, "max-performance"), "{alias}");
        }
        for alias in ["high-performance", "high_performance", " Performance "] {
            let g = gpu_plan_for(alias).unwrap();
            assert_eq!((g.powermizer.value(), g.helper_plan), (0, "performance"), "{alias}");
        }
        for alias in ["saver", "powersaver", "power_saver"] {
            let g = gpu_plan_for(alias).unwrap();
            assert_eq!((g.powermizer.value(), g.helper_plan), (2, "power-saver"), "{alias}");
        }
        assert_eq!(gpu_plan_for("BALANCED").unwrap().helper_plan, "balanced");
        assert_eq!(gpu_plan_for("turbo"), None);
        assert_eq!(gpu_plan_for(""), None);
    }

    #[test]
    fn test_serialized_worker_coalesces_to_latest_desired_plan() {
        let log = Arc::new(Mutex::new(Vec::<(String, PowerSource)>::new()));
        let gate_rx = Arc::new((Mutex::new(false), Condvar::new()));
        let log_bg = Arc::clone(&log);
        let gate_bg = Arc::clone(&gate_rx);
        let worker = GpuWorker::start(move |job| {
            let is_first = {
                let mut l = log_bg.lock().unwrap();
                l.push((job.plan.clone(), job.src));
                l.len() == 1
            };
            if is_first {
                let (m, cv) = &*gate_bg;
                let mut g = m.lock().unwrap();
                while !*g {
                    g = cv.wait(g).unwrap();
                }
            }
            Vec::new()
        });
        let mk = |plan: &str, src: PowerSource| DesiredJob {
            plan: plan.into(),
            src,
            nv: None,
            steps: plan_steps_for(plan, src, None, false).unwrap(),
        };
        let _ = worker.submit(mk("power-saver", PowerSource::LAPTOP_BATTERY), None);
        let dl = Instant::now() + Duration::from_secs(1);
        while log.lock().unwrap().is_empty() && Instant::now() < dl {
            thread::sleep(Duration::from_millis(5));
        }
        let _ = worker.submit(mk("balanced", PowerSource::LAPTOP_AC), None);
        let _ = worker.submit(mk("performance", PowerSource::LAPTOP_AC), None);
        let w_handle = {
            let w2 = Arc::clone(&worker);
            thread::spawn(move || {
                w2.submit(
                    mk("max-performance", PowerSource::LAPTOP_AC),
                    Some(Duration::from_secs(2)),
                )
            })
        };
        thread::sleep(Duration::from_millis(20));
        {
            let (m, cv) = &*gate_rx;
            *m.lock().unwrap() = true;
            cv.notify_all();
        }
        assert_eq!(w_handle.join().unwrap(), Outcome::Done(Vec::new()));
        let seen = log.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                ("power-saver".to_string(), PowerSource::LAPTOP_BATTERY),
                ("max-performance".to_string(), PowerSource::LAPTOP_AC),
            ],
            "intermediate rapid plans must coalesce to latest desired slot"
        );
    }

    #[test]
    fn test_powermizer_follow_override() {
        assert!(powermizer_follows_plan(None));
        assert!(powermizer_follows_plan(Some(&json!({}))));
        assert!(powermizer_follows_plan(Some(&json!({"powermizer_follow_plan": true}))));
        assert!(powermizer_follows_plan(Some(&json!({"powermizer_follow_plan": "no"}))));
        assert!(powermizer_follows_plan(Some(&json!([1, 2]))));
        assert!(!powermizer_follows_plan(Some(&json!({"powermizer_follow_plan": false}))));

        let off = json!({"powermizer_follow_plan": false});
        let s = plan_steps("max-performance", Some(&off), true).unwrap();
        assert_eq!(s.nvidia_args, None, "override leaves PowerMizer alone");
        assert_eq!(s.helper_plan, "max-performance", "the helper still follows the plan");

        let s = plan_steps("max-performance", None, true).unwrap();
        assert_eq!(
            s.nvidia_args,
            Some(vec!["-a".to_string(), "[gpu:0]/GpuPowerMizerMode=1".to_string()])
        );
        let s = plan_steps("balanced", None, true).unwrap();
        assert_eq!(s.nvidia_args.unwrap()[1], "[gpu:0]/GpuPowerMizerMode=2");
        let s = plan_steps("high-performance", None, true).unwrap();
        assert_eq!(s.nvidia_args.unwrap()[1], "[gpu:0]/GpuPowerMizerMode=0");

        // No NVIDIA card / no DISPLAY / no binary: PowerMizer step dropped, helper kept.
        let s = plan_steps("performance", None, false).unwrap();
        assert_eq!(s.nvidia_args, None);
        assert_eq!(s.helper_plan, "performance");
        assert_eq!(plan_steps("nope", None, true), None);
    }

    #[test]
    fn test_override_read_from_file() {
        let dir = std::env::temp_dir().join(format!("nfua-power-gpu-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("gpu.json");
        fs::write(&f, r#"{"powermizer_follow_plan": false}"#).unwrap();
        assert!(!powermizer_follows_plan(read_gpu_json(&f).as_ref()));
        fs::write(&f, "{ junk").unwrap();
        assert!(powermizer_follows_plan(read_gpu_json(&f).as_ref()));
        assert!(powermizer_follows_plan(read_gpu_json(&dir.join("missing.json")).as_ref()));
        let _ = fs::remove_dir_all(&dir);
        assert!(gpu_settings_file().ends_with("nfua/settings/gpu.json"));
    }

    #[test]
    fn test_harness_never_runs_live_tuning() {
        // Inside `cargo test` the gate always refuses, whatever the environment says.
        let g = Gate::current();
        assert!(g.unit_test);
        assert!(g.refusal().is_some());
        for plan in ["power-saver", "balanced", "performance", "max-performance"] {
            match dispatch(plan, Some(TIMEOUT)) {
                Outcome::Skipped(why) => assert!(why.contains("unit test"), "{why}"),
                other => panic!("live GPU tuning reached from a test: {other:?}"),
            }
            match dispatch_for(plan, PowerSource::LAPTOP_BATTERY, Some(TIMEOUT)) {
                Outcome::Skipped(why) => assert!(why.contains("unit test"), "{why}"),
                other => panic!("live GPU tuning reached from a test: {other:?}"),
            }
        }
        // Each gate on its own refuses.
        let each = [
            Gate { hidden_test: true, ..Gate::default() },
            Gate { automation: true, ..Gate::default() },
            Gate { power_test: true, ..Gate::default() },
            Gate { dry_run: true, ..Gate::default() },
        ];
        for g in each {
            assert!(g.refusal().is_some(), "{g:?}");
            for src in [PowerSource::DESKTOP, PowerSource::LAPTOP_AC, PowerSource::LAPTOP_BATTERY] {
                assert!(matches!(dispatch_with_gate("balanced", src, None, g), Outcome::Skipped(_)));
            }
        }
        assert_eq!(Gate::default().refusal(), None);
    }

    #[test]
    fn test_powermizer_by_power_source() {
        let cases = [
            ("power-saver", 2, 2),
            ("balanced", 2, 2),
            ("performance", 0, 2),
            ("max-performance", 1, 0),
        ];
        for (plan, on_ac, on_bat) in cases {
            for src in [PowerSource::DESKTOP, PowerSource::LAPTOP_AC] {
                let g = gpu_plan_for_source(plan, src).unwrap();
                assert_eq!(g.powermizer.value(), on_ac, "{plan} {src:?}");
                assert_eq!(g.helper_plan, plan);
            }
            let g = gpu_plan_for_source(plan, PowerSource::LAPTOP_BATTERY).unwrap();
            assert_eq!(g.powermizer.value(), on_bat, "{plan} on battery");
            assert_ne!(g.powermizer, PowerMizer::PreferMaximum, "never P0 on battery");
            assert_eq!(g.helper_plan, plan);
            // A "desktop on battery" (UPS, wireless mouse) is still treated as AC.
            let odd = PowerSource { is_laptop: false, on_battery: true };
            assert_eq!(gpu_plan_for_source(plan, odd).unwrap().powermizer.value(), on_ac);

            let s = plan_steps_for(plan, PowerSource::LAPTOP_BATTERY, None, true).unwrap();
            assert_eq!(s.nvidia_args.unwrap()[1], format!("[gpu:0]/GpuPowerMizerMode={on_bat}"));
        }
    }

    #[test]
    fn test_both_helper_methods_dispatched() {
        for plan in ["power-saver", "balanced", "performance", "max-performance"] {
            for src in [PowerSource::DESKTOP, PowerSource::LAPTOP_BATTERY] {
                let steps = plan_steps_for(plan, src, None, false).unwrap();
                let mut calls = Vec::new();
                let notes = run_helper_calls(&steps, |m, p| {
                    calls.push((m.to_string(), p.to_string()));
                    Ok(())
                });
                assert!(notes.is_empty());
                assert_eq!(
                    calls,
                    vec![
                        ("ApplyPowerPlan".to_string(), plan.to_string()),
                        ("ApplyCpuPowerPlan".to_string(), plan.to_string()),
                    ]
                );
            }
        }
        // A failing GPU call never stops the CPU call; errors become notes.
        let steps = plan_steps("balanced", None, false).unwrap();
        let mut calls = Vec::new();
        let notes = run_helper_calls(&steps, |m, _| {
            calls.push(m.to_string());
            if m == GPU_METHOD {
                Err("gpu failed".into())
            } else {
                Ok(())
            }
        });
        assert_eq!(calls, vec![GPU_METHOD, CPU_METHOD]);
        assert_eq!(notes, vec!["gpu failed".to_string()]);
    }

    fn fake_supply(root: &Path, name: &str, files: &[(&str, &str)]) {
        let d = root.join(name);
        fs::create_dir_all(&d).unwrap();
        for (k, v) in files {
            fs::write(d.join(k), format!("{v}\n")).unwrap();
        }
    }

    #[test]
    fn test_power_source_from_fake_sysfs() {
        let root = std::env::temp_dir().join(format!("nfua-power-src-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let none = root.join("no-chassis");

        let desk = root.join("desk");
        fake_supply(&desk, "hidpp_battery_0", &[("type", "Battery"), ("scope", "Device"), ("status", "Discharging")]);
        assert_eq!(PowerSource::detect_in(&desk, &none), PowerSource::DESKTOP);

        let lap = root.join("lap");
        fake_supply(&lap, "BAT0", &[("type", "Battery"), ("status", "Discharging")]);
        fake_supply(&lap, "AC", &[("type", "Mains"), ("online", "0")]);
        assert_eq!(PowerSource::detect_in(&lap, &none), PowerSource::LAPTOP_BATTERY);
        fake_supply(&lap, "AC", &[("type", "Mains"), ("online", "1")]);
        assert_eq!(PowerSource::detect_in(&lap, &none), PowerSource::LAPTOP_AC);

        // No AC entry: the battery status decides.
        let bare = root.join("bare");
        fake_supply(&bare, "BAT1", &[("type", "Battery"), ("status", "Charging")]);
        assert_eq!(PowerSource::detect_in(&bare, &none), PowerSource::LAPTOP_AC);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_benign_dbus_errors() {
        assert!(is_benign_dbus_error("org.freedesktop.DBus.Error.UnknownMethod"));
        assert!(is_benign_dbus_error("org.freedesktop.DBus.Error.ServiceUnknown"));
        assert!(!is_benign_dbus_error("org.freedesktop.DBus.Error.AccessDenied"));
        assert!(is_benign_dbus_error("org.freedesktop.DBus.Error.UnknownObject"));
    }

    #[test]
    fn test_multi_gpu_index_detection_and_fallback() {
        let root = std::env::temp_dir().join(format!("nfua-power-nvidx-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // Empty / missing dir falls back safely to [gpu:0].
        assert_eq!(detect_nvidia_gpu_index_in(&root, None), 0);

        // Two NVIDIA GPUs where the second drives the display (boot_vga=1) + an NVIDIA audio function.
        let mk = |bus: &str, vendor: &str, class: &str, boot: &str| {
            let d = root.join(bus);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("vendor"), format!("{vendor}\n")).unwrap();
            fs::write(d.join("class"), format!("{class}\n")).unwrap();
            fs::write(d.join("boot_vga"), format!("{boot}\n")).unwrap();
        };
        mk("0000:00:02.0", "0x8086", "0x030000", "0"); // Intel iGPU ignored
        mk("0000:0a:00.0", "0x10de", "0x030200", "0"); // NVIDIA GPU 0 (compute)
        mk("0000:0a:00.1", "0x10de", "0x040300", "0"); // NVIDIA audio ignored
        mk("0000:2b:00.0", "0x10de", "0x030000", "1"); // NVIDIA GPU 1 (display)

        assert_eq!(detect_nvidia_gpu_index_in(&root, None), 1);
        let steps = plan_steps_for_gpu("max-performance", PowerSource::DESKTOP, None, true, 1).unwrap();
        assert_eq!(steps.nvidia_args.unwrap()[1], "[gpu:1]/GpuPowerMizerMode=1");

        // Matching card PCI bus in gpu.json overrides boot_vga.
        let pick0 = json!({"card": "00000000:0A:00.0"});
        assert_eq!(detect_nvidia_gpu_index_in(&root, Some(&pick0)), 0);

        // Explicit gpu_index overrides everything.
        let explicit = json!({"gpu_index": 2});
        assert_eq!(detect_nvidia_gpu_index_in(&root, Some(&explicit)), 2);
        let s2 = plan_steps_for("performance", PowerSource::DESKTOP, Some(&explicit), true).unwrap();
        assert_eq!(s2.nvidia_args.unwrap()[1], "[gpu:2]/GpuPowerMizerMode=0");

        let _ = fs::remove_dir_all(&root);
    }
}
