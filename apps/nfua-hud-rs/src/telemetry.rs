//! Out-of-band CPU, RAM, and GPU telemetry reader for `nfua-hud`.
//!
//! Runs strictly on the low-priority background thread (never on the render/present thread!)
//! and NEVER touches X11 / XNVCtrl / Xorg. On NVIDIA GPUs it loads `libnvidia-ml.so.1`
//! directly via `dlopen` (including `/run/host/...` inside Steam `pressure-vessel` sandboxes)
//! so we get real GPU power draw, clocks, temperature, load, and VRAM with zero Xorg stalls.

use std::ffi::{CStr, CString};
use std::fs;
use std::os::raw::{c_char, c_int, c_uint, c_ulonglong, c_void};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Default)]
pub struct TelemetrySnap {
    pub cpu_load: f32,
    pub cpu_temp: f32,
    pub cpu_mhz: u32,
    pub cpu_power_w: f32,
    pub gpu_load: u32,
    pub gpu_temp: u32,
    pub gpu_core_clock: u32,
    pub gpu_mem_clock: u32,
    pub gpu_vram_gib: f32,
    pub gpu_vram_total_gib: f32,
    pub gpu_power_w: f32,
    pub gpu_fan_pct: u32,
    pub ram_used_gib: f32,
    pub ram_total_gib: f32,
}

#[derive(Clone)]
pub struct HostMeta {
    pub os_name: String,
    pub cpu_name: String,
    pub gpu_name: String,
    pub ram_kib: u64,
    pub kernel: String,
    pub driver: String,
    pub governor: String,
}

#[repr(C)]
struct NvmlUtilization {
    gpu: c_uint,
    memory: c_uint,
}

#[repr(C)]
struct NvmlMemory {
    total: c_ulonglong,
    free: c_ulonglong,
    used: c_ulonglong,
}

type NvmlDevice = *mut c_void;
type FnInit = unsafe extern "C" fn() -> c_int;
type FnShutdown = unsafe extern "C" fn() -> c_int;
type FnGetHandle = unsafe extern "C" fn(c_uint, *mut NvmlDevice) -> c_int;
type FnGetUtil = unsafe extern "C" fn(NvmlDevice, *mut NvmlUtilization) -> c_int;
type FnGetTemp = unsafe extern "C" fn(NvmlDevice, c_uint, *mut c_uint) -> c_int;
type FnGetClock = unsafe extern "C" fn(NvmlDevice, c_uint, *mut c_uint) -> c_int;
type FnGetPower = unsafe extern "C" fn(NvmlDevice, *mut c_uint) -> c_int;
type FnGetFan = unsafe extern "C" fn(NvmlDevice, *mut c_uint) -> c_int;
type FnGetMem = unsafe extern "C" fn(NvmlDevice, *mut NvmlMemory) -> c_int;
type FnGetName = unsafe extern "C" fn(NvmlDevice, *mut c_char, c_uint) -> c_int;
type FnGetDriver = unsafe extern "C" fn(*mut c_char, c_uint) -> c_int;

struct NvmlHandle {
    lib: *mut c_void,
    dev: NvmlDevice,
    shutdown: Option<FnShutdown>,
    get_util: Option<FnGetUtil>,
    get_temp: Option<FnGetTemp>,
    get_clock: Option<FnGetClock>,
    get_power: Option<FnGetPower>,
    get_fan: Option<FnGetFan>,
    get_mem: Option<FnGetMem>,
    gpu_name: String,
    driver_ver: String,
}

unsafe impl Send for NvmlHandle {}

impl NvmlHandle {
    fn try_open() -> Option<Self> {
        let candidates = [
            "libnvidia-ml.so.1",
            "/usr/lib/x86_64-linux-gnu/libnvidia-ml.so.1",
            "/run/host/usr/lib/x86_64-linux-gnu/libnvidia-ml.so.1",
            "/usr/lib64/libnvidia-ml.so.1",
            "/run/host/usr/lib64/libnvidia-ml.so.1",
            "/usr/lib/libnvidia-ml.so.1",
            "/run/host/usr/lib/libnvidia-ml.so.1",
        ];
        let mut lib: *mut c_void = std::ptr::null_mut();
        for path in candidates {
            if let Ok(cstr) = CString::new(path) {
                let h = unsafe { libc::dlopen(cstr.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
                if !h.is_null() {
                    lib = h;
                    break;
                }
            }
        }
        if lib.is_null() {
            return None;
        }
        unsafe {
            let sym = |name: &[u8]| -> *mut c_void {
                libc::dlsym(lib, name.as_ptr() as *const c_char)
            };
            let init_ptr = sym(b"nvmlInit_v2\0");
            if init_ptr.is_null() {
                libc::dlclose(lib);
                return None;
            }
            let init: FnInit = std::mem::transmute(init_ptr);
            if init() != 0 {
                libc::dlclose(lib);
                return None;
            }
            let shutdown: Option<FnShutdown> = {
                let p = sym(b"nvmlShutdown\0");
                if p.is_null() { None } else { Some(std::mem::transmute::<*mut c_void, FnShutdown>(p)) }
            };
            let get_handle_ptr = sym(b"nvmlDeviceGetHandleByIndex_v2\0");
            if get_handle_ptr.is_null() {
                if let Some(sd) = shutdown { let _ = sd(); }
                libc::dlclose(lib);
                return None;
            }
            let get_handle: FnGetHandle = std::mem::transmute(get_handle_ptr);
            let mut dev: NvmlDevice = std::ptr::null_mut();
            if get_handle(0, &mut dev) != 0 || dev.is_null() {
                if let Some(sd) = shutdown { let _ = sd(); }
                libc::dlclose(lib);
                return None;
            }

            let opt_fn = |name: &[u8]| -> *mut c_void { sym(name) };
            let get_util: Option<FnGetUtil> = {
                let p = opt_fn(b"nvmlDeviceGetUtilizationRates\0");
                if p.is_null() { None } else { Some(std::mem::transmute::<*mut c_void, FnGetUtil>(p)) }
            };
            let get_temp: Option<FnGetTemp> = {
                let p = opt_fn(b"nvmlDeviceGetTemperature\0");
                if p.is_null() { None } else { Some(std::mem::transmute::<*mut c_void, FnGetTemp>(p)) }
            };
            let get_clock: Option<FnGetClock> = {
                let p = opt_fn(b"nvmlDeviceGetClockInfo\0");
                if p.is_null() { None } else { Some(std::mem::transmute::<*mut c_void, FnGetClock>(p)) }
            };
            let get_power: Option<FnGetPower> = {
                let p = opt_fn(b"nvmlDeviceGetPowerUsage\0");
                if p.is_null() { None } else { Some(std::mem::transmute::<*mut c_void, FnGetPower>(p)) }
            };
            let get_fan: Option<FnGetFan> = {
                let p = opt_fn(b"nvmlDeviceGetFanSpeed\0");
                if p.is_null() { None } else { Some(std::mem::transmute::<*mut c_void, FnGetFan>(p)) }
            };
            let get_mem: Option<FnGetMem> = {
                let p = opt_fn(b"nvmlDeviceGetMemoryInfo\0");
                if p.is_null() { None } else { Some(std::mem::transmute::<*mut c_void, FnGetMem>(p)) }
            };

            let mut gpu_name = String::from("NVIDIA GPU");
            let name_ptr = opt_fn(b"nvmlDeviceGetName\0");
            if !name_ptr.is_null() {
                let get_name: FnGetName = std::mem::transmute(name_ptr);
                let mut buf = [0u8; 96];
                if get_name(dev, buf.as_mut_ptr() as *mut c_char, buf.len() as c_uint) == 0 {
                    buf[buf.len() - 1] = 0;
                    if let Ok(s) = CStr::from_ptr(buf.as_ptr() as *const c_char).to_str() {
                        if !s.trim().is_empty() {
                            gpu_name = s.trim().to_string();
                        }
                    }
                }
            }

            let mut driver_ver = String::new();
            let drv_ptr = opt_fn(b"nvmlSystemGetDriverVersion\0");
            if !drv_ptr.is_null() {
                let get_drv: FnGetDriver = std::mem::transmute(drv_ptr);
                let mut buf = [0u8; 80];
                if get_drv(buf.as_mut_ptr() as *mut c_char, buf.len() as c_uint) == 0 {
                    buf[buf.len() - 1] = 0;
                    if let Ok(s) = CStr::from_ptr(buf.as_ptr() as *const c_char).to_str() {
                        driver_ver = format!("NVIDIA {}", s.trim());
                    }
                }
            }

            Some(Self {
                lib,
                dev,
                shutdown,
                get_util,
                get_temp,
                get_clock,
                get_power,
                get_fan,
                get_mem,
                gpu_name,
                driver_ver,
            })
        }
    }

    fn sample(&self, out: &mut TelemetrySnap) {
        unsafe {
            if let Some(f) = self.get_util {
                let mut u = NvmlUtilization { gpu: 0, memory: 0 };
                if f(self.dev, &mut u) == 0 {
                    out.gpu_load = u.gpu;
                }
            }
            if let Some(f) = self.get_temp {
                let mut t = 0u32;
                if f(self.dev, 0, &mut t) == 0 {
                    out.gpu_temp = t;
                }
            }
            if let Some(f) = self.get_clock {
                let mut gr = 0u32;
                if f(self.dev, 0, &mut gr) == 0 {
                    out.gpu_core_clock = gr;
                }
                let mut mem = 0u32;
                if f(self.dev, 2, &mut mem) == 0 {
                    out.gpu_mem_clock = mem;
                }
            }
            if let Some(f) = self.get_power {
                let mut mw = 0u32;
                if f(self.dev, &mut mw) == 0 {
                    out.gpu_power_w = (mw as f32) / 1000.0;
                }
            }
            if let Some(f) = self.get_fan {
                let mut pct = 0u32;
                if f(self.dev, &mut pct) == 0 {
                    out.gpu_fan_pct = pct.min(100);
                }
            }
            if let Some(f) = self.get_mem {
                let mut m = NvmlMemory { total: 0, free: 0, used: 0 };
                if f(self.dev, &mut m) == 0 {
                    out.gpu_vram_gib = (m.used as f64 / (1024.0 * 1024.0 * 1024.0)) as f32;
                    out.gpu_vram_total_gib = (m.total as f64 / (1024.0 * 1024.0 * 1024.0)) as f32;
                }
            }
        }
    }
}

impl Drop for NvmlHandle {
    fn drop(&mut self) {
        unsafe {
            if let Some(f) = self.shutdown {
                let _ = f();
            }
            if !self.lib.is_null() {
                libc::dlclose(self.lib);
            }
        }
    }
}

pub struct TelemetryCollector {
    nvml: Option<NvmlHandle>,
    cpu_temp_path: Option<PathBuf>,
    rapl_energy_path: Option<PathBuf>,
    rapl_max_uj: u64,
    hwmon_power: Option<HwmonPower>,
    prev_rapl_uj: Option<u64>,
    prev_rapl_ns: u64,
    prev_cpu_total: u64,
    prev_cpu_idle: u64,
    ram_total_gib: f32,
    pub meta: HostMeta,
}

impl Default for TelemetryCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryCollector {
    pub fn new() -> Self {
        let nvml = NvmlHandle::try_open();
        let cpu_temp_path = find_cpu_temp_hwmon();
        let (rapl_energy_path, rapl_max_uj) = find_rapl_energy_path();
        // RAPL `energy_uj` is root-only on current kernels: fall back to a user-readable hwmon.
        let hwmon_power = if rapl_energy_path.is_none() { find_hwmon_cpu_power() } else { None };
        let prev_rapl_uj = rapl_energy_path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok()?.trim().parse::<u64>().ok());
        let prev_rapl_ns = monotonic_ns_tel();
        let (prev_cpu_total, prev_cpu_idle) = read_proc_stat_totals().unwrap_or((0, 0));
        let ram_kib = read_mem_total_kib();
        let ram_total_gib = (ram_kib as f64 / (1024.0 * 1024.0)) as f32;
        let meta = HostMeta {
            os_name: read_os_name(),
            cpu_name: read_cpu_model(),
            gpu_name: nvml
                .as_ref()
                .map(|n| n.gpu_name.clone())
                .unwrap_or_else(|| "Unknown GPU".into()),
            ram_kib,
            kernel: fs::read_to_string("/proc/sys/kernel/osrelease")
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "unknown".into()),
            driver: nvml
                .as_ref()
                .map(|n| n.driver_ver.clone())
                .unwrap_or_default(),
            governor: fs::read_to_string("/sys/devices/system/cpu/cpufreq/policy0/scaling_governor")
                .map(|s| s.trim().to_string())
                .unwrap_or_default(),
        };
        Self {
            nvml,
            cpu_temp_path,
            rapl_energy_path,
            rapl_max_uj,
            hwmon_power,
            prev_rapl_uj,
            prev_rapl_ns,
            prev_cpu_total,
            prev_cpu_idle,
            ram_total_gib,
            meta,
        }
    }

    pub fn has_nvml(&self) -> bool {
        self.nvml.is_some()
    }

    pub fn refresh_governor(&mut self) {
        if let Ok(g) = fs::read_to_string("/sys/devices/system/cpu/cpufreq/policy0/scaling_governor") {
            let trimmed = g.trim();
            if !trimmed.is_empty() {
                self.meta.governor = trimmed.to_string();
            }
        }
    }

    pub fn sample(&mut self) -> TelemetrySnap {
        let mut snap = TelemetrySnap::default();
        if let Some(ref nv) = self.nvml {
            nv.sample(&mut snap);
        }
        if let Some((tot, idle)) = read_proc_stat_totals() {
            let dt = tot.saturating_sub(self.prev_cpu_total);
            let di = idle.saturating_sub(self.prev_cpu_idle);
            if dt > 0 {
                snap.cpu_load = ((dt.saturating_sub(di) as f64) * 100.0 / (dt as f64)) as f32;
            }
            self.prev_cpu_total = tot;
            self.prev_cpu_idle = idle;
        }
        if let Some(ref tp) = self.cpu_temp_path {
            if let Ok(raw) = fs::read_to_string(tp) {
                if let Ok(milli) = raw.trim().parse::<i64>() {
                    snap.cpu_temp = (milli as f32) / 1000.0;
                }
            }
        }
        snap.cpu_mhz = read_cpu_max_mhz();
        snap.ram_used_gib = read_ram_used_gib();
        snap.ram_total_gib = self.ram_total_gib;
        match &mut self.hwmon_power {
            Some(HwmonPower::Watts(p)) => {
                snap.cpu_power_w = fs::read_to_string(&*p)
                    .ok()
                    .and_then(|r| r.trim().parse::<u64>().ok())
                    .map(|uw| uw as f32 / 1e6)
                    .filter(|w| w.is_finite() && *w <= 600.0)
                    .unwrap_or(f32::NAN);
            }
            Some(HwmonPower::Energy { path, prev_uj, prev_ns }) => {
                let now_ns = monotonic_ns_tel();
                snap.cpu_power_w = f32::NAN;
                if let Some(uj) = fs::read_to_string(&*path).ok().and_then(|r| r.trim().parse::<u64>().ok()) {
                    let dt = now_ns.saturating_sub(*prev_ns);
                    if *prev_uj != 0 && uj >= *prev_uj && dt >= 100_000_000 {
                        let w = ((uj - *prev_uj) as f64 * 1000.0 / dt as f64) as f32;
                        if w.is_finite() && w <= 600.0 {
                            snap.cpu_power_w = w;
                        }
                    }
                    *prev_uj = uj;
                    *prev_ns = now_ns;
                }
            }
            None if self.rapl_energy_path.is_none() => snap.cpu_power_w = f32::NAN,
            None => {}
        }
        if let Some(ref rp) = self.rapl_energy_path {
            let now_ns = monotonic_ns_tel();
            if let Ok(raw) = fs::read_to_string(rp) {
                if let Ok(uj) = raw.trim().parse::<u64>() {
                    if let Some(prev_uj) = self.prev_rapl_uj {
                        let dt_ns = now_ns.saturating_sub(self.prev_rapl_ns);
                        if dt_ns >= 100_000_000 {
                            let duj = if uj >= prev_uj {
                                uj - prev_uj
                            } else if self.rapl_max_uj > prev_uj {
                                (self.rapl_max_uj - prev_uj).saturating_add(uj)
                            } else {
                                0
                            };
                            let w = ((duj as f64) * 1000.0 / (dt_ns as f64)) as f32;
                            if w.is_finite() && w <= 600.0 {
                                snap.cpu_power_w = w;
                            }
                        }
                    }
                    self.prev_rapl_uj = Some(uj);
                    self.prev_rapl_ns = now_ns;
                }
            }
        }
        snap
    }
}

fn monotonic_ns_tel() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64)
}

/// User-readable CPU package power from hwmon: `zenpower` (`power1_input`, µW) or
/// `amd_energy` (`energy*_input` socket counter, µJ).
enum HwmonPower {
    Watts(PathBuf),
    Energy { path: PathBuf, prev_uj: u64, prev_ns: u64 },
}

fn find_hwmon_cpu_power() -> Option<HwmonPower> {
    let rd = fs::read_dir("/sys/class/hwmon").ok()?;
    let mut dirs: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
    dirs.sort();
    for d in dirs {
        let name = fs::read_to_string(d.join("name")).unwrap_or_default();
        match name.trim() {
            "zenpower" => {
                let p = d.join("power1_input");
                if fs::read_to_string(&p).is_ok() {
                    return Some(HwmonPower::Watts(p));
                }
            }
            "amd_energy" => {
                // The socket counter is the last energyN_input (after the per-core ones).
                let mut best: Option<(u32, PathBuf)> = None;
                for e in fs::read_dir(&d).ok()?.filter_map(|e| e.ok()) {
                    let n = e.file_name().to_string_lossy().into_owned();
                    if let Some(idx) = n.strip_prefix("energy").and_then(|r| r.strip_suffix("_input")).and_then(|i| i.parse::<u32>().ok()) {
                        if best.as_ref().is_none_or(|b| idx > b.0) {
                            best = Some((idx, e.path()));
                        }
                    }
                }
                if let Some((_, p)) = best {
                    if fs::read_to_string(&p).is_ok() {
                        return Some(HwmonPower::Energy { path: p, prev_uj: 0, prev_ns: 0 });
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn find_rapl_energy_path() -> (Option<PathBuf>, u64) {
    for dir in [
        "/sys/class/powercap/intel-rapl:0",
        "/sys/class/powercap/intel-rapl/intel-rapl:0",
    ] {
        let ep = PathBuf::from(dir).join("energy_uj");
        if fs::read_to_string(&ep).is_ok() {
            let max_uj = fs::read_to_string(PathBuf::from(dir).join("max_energy_range_uj"))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            return (Some(ep), max_uj);
        }
    }
    (None, 0)
}

/// Detect active Linux CPU scheduler (`nfua-sched`, `scx_cake`, `EEVDF`, etc.) with zero overhead.
pub fn read_active_scheduler() -> String {
    if let Ok(st) = fs::read_to_string("/sys/kernel/sched_ext/state") {
        if st.trim() == "enabled" {
            if let Ok(ops) = fs::read_to_string("/sys/kernel/sched_ext/root/ops") {
                let name = ops.trim();
                if !name.is_empty() {
                    return name.replace('_', "-");
                }
            }
            return "sched-ext".into();
        }
    }
    "EEVDF".into()
}

pub fn format_local_clock_hm() -> String {
    let mut t: libc::time_t = 0;
    unsafe { libc::time(&mut t) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

fn read_proc_stat_totals() -> Option<(u64, u64)> {
    let text = fs::read_to_string("/proc/stat").ok()?;
    let first = text.lines().next()?;
    let nums: Vec<u64> = first
        .split_whitespace()
        .skip(1)
        .filter_map(|s| s.parse::<u64>().ok())
        .collect();
    if nums.len() < 4 {
        return None;
    }
    // Sum only user..steal (first 8 fields) — fields 9-10 (guest/guest_nice) are already included in user/nice!
    let total: u64 = nums.iter().take(8).sum();
    let idle = nums[3] + nums.get(4).copied().unwrap_or(0);
    Some((total, idle))
}

fn find_cpu_temp_hwmon() -> Option<PathBuf> {
    let entries = fs::read_dir("/sys/class/hwmon").ok()?;
    let mut fallback: Option<PathBuf> = None;
    for e in entries.flatten() {
        let dir = e.path();
        let name = fs::read_to_string(dir.join("name"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let t1 = ["temp1_input", "temp2_input", "temp3_input"]
            .iter()
            .map(|n| dir.join(n))
            .find(|p| p.is_file());
        let Some(t1) = t1 else {
            continue;
        };
        if name == "k10temp" || name == "zenpower" || name == "coretemp" {
            return Some(t1);
        }
        if fallback.is_none() && (name.contains("cpu") || name.contains("acpi")) {
            fallback = Some(t1);
        }
    }
    fallback
}

fn read_cpu_max_mhz() -> u32 {
    let mut max_khz = 0u64;
    if let Ok(entries) = fs::read_dir("/sys/devices/system/cpu/cpufreq") {
        for e in entries.flatten() {
            let p = e.path().join("scaling_cur_freq");
            if let Ok(raw) = fs::read_to_string(p) {
                if let Ok(khz) = raw.trim().parse::<u64>() {
                    if khz > max_khz {
                        max_khz = khz;
                    }
                }
            }
        }
    }
    (max_khz / 1000) as u32
}

fn read_mem_total_kib() -> u64 {
    let Ok(txt) = fs::read_to_string("/proc/meminfo") else {
        return 0;
    };
    for line in txt.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            if let Some(v) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) {
                return v;
            }
        }
    }
    0
}

fn read_ram_used_gib() -> f32 {
    let Ok(txt) = fs::read_to_string("/proc/meminfo") else {
        return 0.0;
    };
    let mut total = 0u64;
    let mut avail = 0u64;
    for line in txt.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = rest.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail = rest.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
        }
    }
    let used_kib = total.saturating_sub(avail);
    (used_kib as f64 / (1024.0 * 1024.0)) as f32
}

fn read_cpu_model() -> String {
    let Ok(txt) = fs::read_to_string("/proc/cpuinfo") else {
        return "Unknown CPU".into();
    };
    for line in txt.lines() {
        if let Some(rest) = line.strip_prefix("model name") {
            if let Some((_, val)) = rest.split_once(':') {
                let s = val.trim();
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
    }
    "Unknown CPU".into()
}

fn read_os_name() -> String {
    for path in ["/run/host/etc/os-release", "/etc/os-release"] {
        if let Ok(txt) = fs::read_to_string(path) {
            for line in txt.lines() {
                if let Some(rest) = line.strip_prefix("PRETTY_NAME=") {
                    return rest.trim().trim_matches('"').to_string();
                }
            }
        }
    }
    "Linux".into()
}

pub fn proc_name_clean() -> String {
    let raw = fs::read_to_string("/proc/self/comm")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "vulkan_app".into());
    let base = raw.strip_suffix(".exe").unwrap_or(&raw);
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        "vulkan_app".into()
    } else {
        clean
    }
}

pub fn default_cache_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.trim().is_empty() {
            return Path::new(xdg.trim()).join("nfua-hud");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return Path::new(home.trim()).join(".cache/nfua-hud");
        }
    }
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
        if !rt.trim().is_empty() {
            return Path::new(rt.trim()).join("nfua-hud");
        }
    }
    PathBuf::from(format!("/tmp/nfua-hud-u{}", unsafe { libc::geteuid() }))
}

pub fn default_logs_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return Path::new(home.trim()).join("Documents/Benchmarks/logs");
        }
    }
    PathBuf::from(format!("/tmp/nfua-hud-logs-u{}", unsafe { libc::geteuid() }))
}
