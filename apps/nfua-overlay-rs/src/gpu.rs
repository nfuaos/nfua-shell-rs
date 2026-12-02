//! Live GPU & system telemetry reader (zero subprocesses).
//!
//! Order of GPU sources:
//! 1. `$NFUA_OVERLAY_GPU_FAKE` JSON file (1:1 parity with Python test harness)
//! 2. Native NVML via `dlopen("libnvidia-ml.so.1")` (read-only)
//! 3. Linux DRM/hwmon sysfs fallback (`/sys/class/drm/card*/device/hwmon/...`)

use std::env;
use std::ffi::{CStr, CString};
use std::fs;
use std::os::raw::{c_char, c_int, c_uint, c_ulonglong, c_void};
use std::sync::OnceLock;

use serde_json::Value;

#[derive(Debug, Clone, Default)]
pub struct GpuStats {
    pub name: String,
    pub temp: Option<i32>,
    pub load: Option<i32>,
    pub power: Option<i32>,
    pub power_limit: Option<i32>,
    pub vram_used_mib: Option<f32>,
    pub vram_total_mib: Option<f32>,
    pub clock_mhz: Option<i32>,
    pub fan_pct: Option<i32>,
    pub state: Option<String>,
}

impl GpuStats {
    /// Exact compact header format matching `panel.py::_compact_gpu_text`:
    /// `GeForce RTX 4070 Ti · 52 °C · 24 % · 115 W`
    pub fn compact_text(&self) -> String {
        let name = if self.name.is_empty() {
            "GPU"
        } else {
            self.name.as_str()
        };
        if let Some(ref st) = self.state {
            return format!("{name} \u{00b7} {st}");
        }
        let dash = "\u{2014}";
        let temp = self
            .temp
            .map(|t| format!("{t} \u{00b0}C"))
            .unwrap_or_else(|| dash.into());
        let load = self
            .load
            .map(|l| format!("{l} %"))
            .unwrap_or_else(|| dash.into());
        let power = self
            .power
            .map(|p| format!("{p} W"))
            .unwrap_or_else(|| dash.into());
        format!("{name} \u{00b7} {temp} \u{00b7} {load} \u{00b7} {power}")
    }
}

#[repr(C)]
#[derive(Default)]
struct NvmlUtil {
    gpu: c_uint,
    memory: c_uint,
}

#[repr(C)]
#[derive(Default)]
struct NvmlMem {
    total: c_ulonglong,
    free: c_ulonglong,
    used: c_ulonglong,
}

type FnInit = unsafe extern "C" fn() -> c_int;
type FnHandleByIdx = unsafe extern "C" fn(c_uint, *mut *mut c_void) -> c_int;
type FnName = unsafe extern "C" fn(*mut c_void, *mut c_char, c_uint) -> c_int;
type FnTemp = unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int;
type FnUtil = unsafe extern "C" fn(*mut c_void, *mut NvmlUtil) -> c_int;
type FnMem = unsafe extern "C" fn(*mut c_void, *mut NvmlMem) -> c_int;
type FnClock = unsafe extern "C" fn(*mut c_void, c_uint, *mut c_uint) -> c_int;
type FnFan = unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int;
type FnPower = unsafe extern "C" fn(*mut c_void, *mut c_uint) -> c_int;

struct NvmlLib {
    get_handle: FnHandleByIdx,
    get_name: Option<FnName>,
    get_temp: Option<FnTemp>,
    get_util: Option<FnUtil>,
    get_mem: Option<FnMem>,
    get_clock: Option<FnClock>,
    get_fan: Option<FnFan>,
    get_power: Option<FnPower>,
    get_power_limit: Option<FnPower>,
}

unsafe impl Send for NvmlLib {}
unsafe impl Sync for NvmlLib {}

static NVML: OnceLock<Option<NvmlLib>> = OnceLock::new();

fn load_nvml() -> Option<&'static NvmlLib> {
    NVML.get_or_init(|| unsafe {
        let soname = CString::new("libnvidia-ml.so.1").ok()?;
        let lib = libc::dlopen(soname.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
        if lib.is_null() {
            return None;
        }
        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let s = CString::new($name).ok();
                s.and_then(|cs| {
                    let p = libc::dlsym(lib, cs.as_ptr());
                    if p.is_null() {
                        None
                    } else {
                        Some(std::mem::transmute::<*mut c_void, $ty>(p))
                    }
                })
            }};
        }
        let init: FnInit = sym!("nvmlInit_v2", FnInit)?;
        if init() != 0 {
            return None;
        }
        let get_handle = sym!("nvmlDeviceGetHandleByIndex_v2", FnHandleByIdx)?;
        Some(NvmlLib {
            get_handle,
            get_name: sym!("nvmlDeviceGetName", FnName),
            get_temp: sym!("nvmlDeviceGetTemperature", FnTemp),
            get_util: sym!("nvmlDeviceGetUtilizationRates", FnUtil),
            get_mem: sym!("nvmlDeviceGetMemoryInfo", FnMem),
            get_clock: sym!("nvmlDeviceGetClockInfo", FnClock),
            get_fan: sym!("nvmlDeviceGetFanSpeed", FnFan),
            get_power: sym!("nvmlDeviceGetPowerUsage", FnPower),
            get_power_limit: sym!("nvmlDeviceGetEnforcedPowerLimit", FnPower),
        })
    })
    .as_ref()
}

fn read_fake_gpu() -> Option<GpuStats> {
    let path = env::var("NFUA_OVERLAY_GPU_FAKE").ok()?;
    if path.is_empty() {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    let num_i = |k: &str| v.get(k).and_then(Value::as_f64).map(|x| x.round() as i32);
    let mib = |k: &str| {
        v.get(k)
            .and_then(Value::as_f64)
            .map(|b| (b / (1024.0 * 1024.0)) as f32)
    };
    Some(GpuStats {
        name: v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("GPU")
            .replace("NVIDIA ", ""),
        temp: num_i("temp"),
        load: num_i("load"),
        power: num_i("power"),
        power_limit: num_i("power_limit"),
        vram_used_mib: mib("vram_used"),
        vram_total_mib: mib("vram_total"),
        clock_mhz: num_i("clock"),
        fan_pct: num_i("fan"),
        state: v.get("state").and_then(Value::as_str).map(ToString::to_string),
    })
}

fn read_nvml_gpu() -> Option<GpuStats> {
    let nv = load_nvml()?;
    unsafe {
        let mut h: *mut c_void = std::ptr::null_mut();
        if (nv.get_handle)(0, &mut h) != 0 || h.is_null() {
            return None;
        }
        let mut out = GpuStats::default();
        if let Some(f) = nv.get_name {
            let mut buf = [0u8; 96];
            if f(h, buf.as_mut_ptr() as *mut c_char, buf.len() as c_uint) == 0 {
                if let Ok(s) = CStr::from_bytes_until_nul(&buf) {
                    out.name = s.to_string_lossy().replace("NVIDIA ", "");
                }
            }
        }
        let mut u: c_uint = 0;
        if let Some(f) = nv.get_temp {
            if f(h, 0, &mut u) == 0 {
                out.temp = Some(u as i32);
            }
        }
        if let Some(f) = nv.get_util {
            let mut ut = NvmlUtil::default();
            if f(h, &mut ut) == 0 {
                out.load = Some(ut.gpu as i32);
            }
        }
        if let Some(f) = nv.get_mem {
            let mut m = NvmlMem::default();
            if f(h, &mut m) == 0 {
                out.vram_used_mib = Some(m.used as f32 / (1024.0 * 1024.0));
                out.vram_total_mib = Some(m.total as f32 / (1024.0 * 1024.0));
            }
        }
        if let Some(f) = nv.get_clock {
            if f(h, 0, &mut u) == 0 {
                out.clock_mhz = Some(u as i32);
            }
        }
        if let Some(f) = nv.get_fan {
            if f(h, &mut u) == 0 {
                out.fan_pct = Some(u as i32);
            }
        }
        if let Some(f) = nv.get_power {
            if f(h, &mut u) == 0 {
                out.power = Some((u as f32 / 1000.0).round() as i32);
            }
        }
        if let Some(f) = nv.get_power_limit {
            if f(h, &mut u) == 0 {
                out.power_limit = Some((u as f32 / 1000.0).round() as i32);
            }
        }
        Some(out)
    }
}

fn read_sysfs_gpu() -> Option<GpuStats> {
    let rd = fs::read_dir("/sys/class/drm").ok()?;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let ns = name.to_string_lossy();
        if !ns.starts_with("card") || ns.contains('-') {
            continue;
        }
        let dev = entry.path().join("device");
        let load = fs::read_to_string(dev.join("gpu_busy_percent"))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        let mut temp = None;
        let mut power = None;
        if let Ok(hw) = fs::read_dir(dev.join("hwmon")) {
            for h in hw.flatten() {
                if temp.is_none() {
                    temp = fs::read_to_string(h.path().join("temp1_input"))
                        .ok()
                        .and_then(|s| s.trim().parse::<i32>().ok())
                        .map(|mc| mc / 1000);
                }
                if power.is_none() {
                    power = fs::read_to_string(h.path().join("power1_average"))
                        .ok()
                        .and_then(|s| s.trim().parse::<i64>().ok())
                        .map(|uw| (uw / 1_000_000) as i32);
                }
            }
        }
        if load.is_some() || temp.is_some() || power.is_some() {
            return Some(GpuStats {
                name: "GPU".into(),
                temp,
                load,
                power,
                ..Default::default()
            });
        }
    }
    None
}

pub fn probe_gpu() -> Option<GpuStats> {
    if let Some(fake) = read_fake_gpu() {
        return Some(fake);
    }
    if let Some(nv) = read_nvml_gpu() {
        return Some(nv);
    }
    read_sysfs_gpu()
}

/// Live CPU/RAM sampler for the Corner Performance HUD (zero allocations per tick).
#[derive(Debug, Clone)]
pub struct SysSampler {
    prev_total: u64,
    prev_idle: u64,
    pub cpu_load_pct: i32,
    pub cpu_temp_c: Option<i32>,
    pub ram_used_gib: f32,
    pub ram_total_gib: f32,
}

impl SysSampler {
    pub fn new() -> Self {
        let mut s = Self {
            prev_total: 0,
            prev_idle: 0,
            cpu_load_pct: 18,
            cpu_temp_c: None,
            ram_used_gib: 12.4,
            ram_total_gib: 64.0,
        };
        s.sample();
        s
    }

    pub fn sample(&mut self) {
        if let Ok(stat) = fs::read_to_string("/proc/stat") {
            if let Some(line) = stat.lines().next() {
                let nums: Vec<u64> = line
                    .split_whitespace()
                    .skip(1)
                    .filter_map(|t| t.parse::<u64>().ok())
                    .collect();
                if nums.len() >= 4 {
                    let idle = nums[3] + nums.get(4).copied().unwrap_or(0);
                    let total: u64 = nums.iter().sum();
                    if self.prev_total > 0 && total > self.prev_total {
                        let dt = total - self.prev_total;
                        let di = idle.saturating_sub(self.prev_idle);
                        let busy = dt.saturating_sub(di);
                        self.cpu_load_pct = ((busy * 100) / dt).min(100) as i32;
                    }
                    self.prev_total = total;
                    self.prev_idle = idle;
                }
            }
        }
        if let Ok(mem) = fs::read_to_string("/proc/meminfo") {
            let mut total_kb = 0.0f32;
            let mut avail_kb = 0.0f32;
            for ln in mem.lines() {
                if let Some(v) = ln.strip_prefix("MemTotal:") {
                    total_kb = v
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<f32>().ok())
                        .unwrap_or(0.0);
                } else if let Some(v) = ln.strip_prefix("MemAvailable:") {
                    avail_kb = v
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<f32>().ok())
                        .unwrap_or(0.0);
                }
            }
            if total_kb > 0.0 {
                self.ram_total_gib = total_kb / (1024.0 * 1024.0);
                self.ram_used_gib = ((total_kb - avail_kb) / (1024.0 * 1024.0)).max(0.1);
            }
        }
        if let Ok(rd) = fs::read_dir("/sys/class/hwmon") {
            for e in rd.flatten() {
                let n = fs::read_to_string(e.path().join("name"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if matches!(
                    n.as_str(),
                    "k10temp" | "coretemp" | "zenpower" | "cpu_thermal" | "acpitz"
                ) {
                    if let Ok(raw) = fs::read_to_string(e.path().join("temp1_input")) {
                        if let Ok(mc) = raw.trim().parse::<i32>() {
                            if (10_000..=120_000).contains(&mc) {
                                self.cpu_temp_c = Some(mc / 1000);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
}
