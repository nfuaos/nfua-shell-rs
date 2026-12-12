//! Three-tier laptop cooling and fan profile integration mirroring `cooling.py`.
//!
//! 1. Standard kernel ACPI `platform_profile` (`/sys/firmware/acpi/platform_profile`).
//! 2. Verified `hwmon` `pwm*_enable` write+readback+restore fallback.
//! 3. Optional `lg-laptop` 4-level `fan_mode` detection (`/sys/devices/platform/lg-laptop/fan_mode`).
//!
//! Respects `$NFUA_POWER_SYSROOT` (default `/`) for isolated testing and enforces a strict
//! read-only gate inside agent automation sessions (agent-session env / `NFUA_AUTOMATION`).

use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const SYSROOT_ENV: &str = "NFUA_POWER_SYSROOT";
const ACPI_PROFILE: &str = "sys/firmware/acpi/platform_profile";
const ACPI_CHOICES: &str = "sys/firmware/acpi/platform_profile_choices";
const LG_FAN_MODE: &str = "sys/devices/platform/lg-laptop/fan_mode";
const CHARGE_LIMIT_DEST: &str = "io.github.nfuaos.ChargeLimit1";
const CHARGE_LIMIT_PATH: &str = "/io/github/nfuaos/ChargeLimit1";
const CHARGE_LIMIT_IFACE: &str = "io.github.nfuaos.ChargeLimit1";
const CHARGE_LIMIT_DBUS_SVC: &str =
    "/usr/share/dbus-1/system-services/io.github.nfuaos.ChargeLimit1.service";

#[derive(Debug, Clone)]
pub struct PlatformProfileInfo {
    pub available: bool,
    pub current: Option<String>,
    pub choices: Vec<String>,
    pub writable: bool,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct HwmonNode {
    pub path: PathBuf,
    pub hwmon: String,
    pub name: String,
    pub control: String,
    pub current: Option<String>,
    pub writable: bool,
    pub verified: bool,
    pub boost_value: String,
    pub auto_value: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct VendorFanInfo {
    pub driver: &'static str,
    pub available: bool,
    pub mode: Option<u32>,
    pub mode_name: Option<String>,
    pub writable: bool,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct CoolingState {
    pub profile: Option<String>,
    pub choices: Vec<String>,
    pub platform_profile: PlatformProfileInfo,
    pub fan_boost_available: bool,
    pub fan_boost_active: bool,
    pub verified_nodes: Vec<HwmonNode>,
    pub candidates: Vec<HwmonNode>,
    pub vendor_fan: VendorFanInfo,
    pub summary: String,
}

impl CoolingState {
    pub fn to_json(&self) -> Value {
        let verified_json: Vec<Value> = self.verified_nodes.iter().map(hwmon_to_json).collect();
        let cand_json: Vec<Value> = self.candidates.iter().map(hwmon_to_json).collect();
        json!({
            "profile": self.profile,
            "choices": self.choices,
            "platform_profile": {
                "available": self.platform_profile.available,
                "current": self.platform_profile.current,
                "choices": self.platform_profile.choices,
                "writable": self.platform_profile.writable,
                "path": self.platform_profile.path.to_string_lossy(),
            },
            "fan_boost": {
                "available": self.fan_boost_available,
                "active": self.fan_boost_active,
                "verified_nodes": verified_json,
                "candidates": cand_json,
            },
            "vendor_fan": {
                "driver": self.vendor_fan.driver,
                "available": self.vendor_fan.available,
                "mode": self.vendor_fan.mode,
                "mode_name": self.vendor_fan.mode_name,
                "modes": {
                    "0": "Normal",
                    "1": "Low / Silent",
                    "2": "High / Performance",
                    "3": "No Noise",
                },
                "writable": self.vendor_fan.writable,
                "path": self.vendor_fan.path.to_string_lossy(),
            },
            "summary": self.summary,
        })
    }
}

fn hwmon_to_json(n: &HwmonNode) -> Value {
    json!({
        "path": n.path.to_string_lossy(),
        "hwmon": n.hwmon,
        "name": n.name,
        "control": n.control,
        "current": n.current,
        "writable": n.writable,
        "verified": n.verified,
        "boost_value": n.boost_value,
        "auto_value": n.auto_value,
        "reason": n.reason,
    })
}

static PROBE_CACHE: Mutex<Option<HashMap<(PathBuf, PathBuf), HwmonNode>>> = Mutex::new(None);

#[cfg(test)]
pub fn clear_cache() {
    if let Ok(mut guard) = PROBE_CACHE.lock() {
        *guard = None;
    }
}

pub fn sysroot(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    env::var_os(SYSROOT_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// True when this process runs for an automation session: its own environment carries agent
/// markers, or one of its ancestors does (so `env -i nfua-power --do shutdown` launched from such
/// a session is still recognised). Hidden test runs may opt out with
/// `NFUA_ALLOW_AUTOMATION_WRITE=1`.
pub fn in_automation() -> bool {
    if (cfg!(test) || crate::power::in_test())
        && env::var("NFUA_ALLOW_AUTOMATION_WRITE").ok().as_deref() == Some("1")
    {
        return false;
    }
    env_is_automation(env::vars_os()) || ancestry_is_automation()
}

/// `true` if any non-empty variable of an environment marks an agent session.
fn env_is_automation(vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>) -> bool {
    vars.into_iter().any(|(k, v)| {
        !v.is_empty() && nfua_common_rs::agent_gate::is_agent_env_pair(k.as_encoded_bytes(), v.as_encoded_bytes())
    })
}

/// [`ancestry_is_automation_in`] for the real `/proc`, evaluated once per process (the
/// launching ancestry never changes meaningfully after start).
fn ancestry_is_automation() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        // SAFETY: `getppid` has no preconditions.
        let ppid = unsafe { libc::getppid() };
        ancestry_is_automation_in(Path::new("/proc"), u32::try_from(ppid).unwrap_or(0))
    })
}

/// Walk the ancestors of a process whose parent is `ppid` (shared ancestry-aware IPC gate).
/// A process reparented to init (`ppid <= 1`) has no launching session left and is not marked;
/// a parent whose environment cannot be read counts as automation unless it is a system
/// boundary: root-owned (a login manager) or the user's own `systemd --user`, which Linux marks
/// non-dumpable (so `nfua-power.service` started by it is not refused).
pub(crate) fn ancestry_is_automation_in(proc_root: &Path, ppid: u32) -> bool {
    if ppid <= 1 {
        return false;
    }
    let dir = proc_root.join(ppid.to_string());
    if fs::read(dir.join("environ")).is_err() {
        let root_owned = fs::read_to_string(dir.join("status")).ok().is_some_and(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("Uid:"))
                .and_then(|r| r.split_whitespace().next())
                == Some("0")
        });
        return !(root_owned || nfua_common_rs::ipc::is_user_service_manager_in(&dir));
    }
    nfua_common_rs::ipc::peer_is_automation_in(proc_root, ppid, std::process::id())
}

fn write_gate() -> Option<String> {
    if in_automation() {
        Some("refused from an automation session (sysfs writes are read-only)".into())
    } else {
        None
    }
}

fn read_text(path: &Path) -> Result<String, std::io::Error> {
    Ok(fs::read_to_string(path)?.trim().to_string())
}

fn write_text(path: &Path, val: &str) -> Result<(), std::io::Error> {
    fs::write(path, format!("{val}\n"))
}

fn is_writable(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: Valid NUL-terminated path passed to POSIX `access`.
    unsafe { libc::access(cpath.as_ptr(), libc::W_OK) == 0 }
}

pub fn lg_fan_mode_name(mode: u32) -> Option<&'static str> {
    match mode {
        0 => Some("Normal"),
        1 => Some("Low / Silent"),
        2 => Some("High / Performance"),
        3 => Some("No Noise"),
        _ => None,
    }
}

/// Map `lg-laptop` numeric `fan_mode` to `io.github.nfuaos.ChargeLimit1.SetFanProfile` mode name.
pub fn lg_fan_profile_name(mode: u32) -> Option<&'static str> {
    match mode {
        0 => Some("normal"),
        1 => Some("silent"),
        2 => Some("performance"),
        3 => Some("no-noise"),
        _ => None,
    }
}

fn has_charge_limit_on_bus(bus: &zbus::blocking::Connection) -> bool {
    if let Ok(rep) = bus.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "NameHasOwner",
        &(CHARGE_LIMIT_DEST,),
    ) {
        if rep.body().deserialize::<bool>().unwrap_or(false) {
            return true;
        }
    }
    if let Ok(rep) = bus.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "ListActivatableNames",
        &(),
    ) {
        if let Ok(names) = rep.body().deserialize::<Vec<String>>() {
            if names.iter().any(|n| n == CHARGE_LIMIT_DEST) {
                return true;
            }
        }
    }
    false
}

fn helperd_fan_available(explicit_root: Option<&Path>) -> bool {
    let custom_sysroot = explicit_root.is_some()
        || env::var_os(SYSROOT_ENV)
            .filter(|v| !v.is_empty())
            .is_some();
    if custom_sysroot {
        let test_bus = env::var("DBUS_SYSTEM_BUS_ADDRESS")
            .ok()
            .filter(|s| crate::power::is_private_bus_address(s))
            .is_some();
        if !test_bus {
            return false;
        }
        return crate::power::safe_system_bus()
            .ok()
            .is_some_and(|b| has_charge_limit_on_bus(&b));
    }
    if !crate::power::in_test() && Path::new(CHARGE_LIMIT_DBUS_SVC).is_file() {
        return true;
    }
    crate::power::safe_system_bus()
        .ok()
        .is_some_and(|b| has_charge_limit_on_bus(&b))
}

fn set_vendor_fan_via_helper(val: u32) -> (bool, String) {
    let Some(profile) = lg_fan_profile_name(val) else {
        return (false, format!("unsupported lg-laptop fan mode {val}"));
    };
    let bus = match crate::power::safe_system_bus() {
        Ok(b) => b,
        Err(e) => return (false, format!("helper SetFanProfile({profile}) unavailable: {e}")),
    };
    match bus.call_method(
        Some(CHARGE_LIMIT_DEST),
        CHARGE_LIMIT_PATH,
        Some(CHARGE_LIMIT_IFACE),
        "SetFanProfile",
        &(profile,),
    ) {
        Ok(reply) => {
            if let Ok(raw) = reply.body().deserialize::<String>() {
                if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                    if v.get("ok").and_then(Value::as_bool) == Some(false) {
                        let msg = v
                            .get("message")
                            .or_else(|| v.get("error"))
                            .and_then(Value::as_str)
                            .unwrap_or("SetFanProfile failed");
                        return (false, msg.to_string());
                    }
                }
            }
            (
                true,
                format!("{val} ({})", lg_fan_mode_name(val).unwrap_or(profile)),
            )
        }
        Err(e) => (false, format!("helper SetFanProfile({profile}) failed: {e}")),
    }
}

pub fn normalize_vendor_fan_mode(raw: &str) -> Result<u32, String> {
    let s = raw.trim().to_ascii_lowercase();
    if let Ok(n) = s.parse::<u32>() {
        if lg_fan_mode_name(n).is_some() {
            return Ok(n);
        }
    }
    match s.as_str() {
        "normal" => Ok(0),
        "silent" | "low" => Ok(1),
        "performance" | "high" => Ok(2),
        "no-noise" | "nonoise" => Ok(3),
        _ => Err(format!(
            "unknown vendor fan mode {raw:?} (0=Normal, 1=Low/Silent, 2=High/Performance, 3=No Noise)"
        )),
    }
}

pub fn plan_to_lg_fan_mode(plan: &str) -> Option<u32> {
    match plan {
        "balanced" => Some(0),
        "power-saver" => Some(1),
        "performance" | "max-performance" => Some(2),
        _ => None,
    }
}

pub fn profile_for_plan(plan: &str, choices: &[String]) -> Option<String> {
    let cands: &[&str] = match plan {
        "performance" | "max-performance" => &["performance"],
        "balanced" => &["balanced"],
        "power-saver" => &["low-power", "quiet"],
        _ => &[],
    };
    for &c in cands {
        if choices.iter().any(|x| x == c) {
            return Some(c.to_string());
        }
    }
    None
}

pub fn platform_profile_info(explicit_root: Option<&Path>) -> PlatformProfileInfo {
    let root = sysroot(explicit_root);
    let profile_path = root.join(ACPI_PROFILE);
    let choices_path = root.join(ACPI_CHOICES);
    let choices: Vec<String> = read_text(&choices_path)
        .map(|s| s.split_whitespace().map(String::from).collect())
        .unwrap_or_default();
    let current = read_text(&profile_path).ok().filter(|s| !s.is_empty());
    let available = !choices.is_empty() || current.is_some();
    let writable = available && is_writable(&profile_path);
    PlatformProfileInfo {
        available,
        current,
        choices,
        writable,
        path: profile_path,
    }
}

pub fn set_platform_profile(target: &str, explicit_root: Option<&Path>) -> (bool, String) {
    if let Some(why) = write_gate() {
        return (false, why);
    }
    let info = platform_profile_info(explicit_root);
    if !info.available {
        return (false, "ACPI platform_profile is not available".into());
    }
    if !info.choices.is_empty() && !info.choices.iter().any(|c| c == target) {
        return (
            false,
            format!(
                "platform_profile {target:?} is not supported (choices: {})",
                info.choices.join(", ")
            ),
        );
    }
    if let Err(e) = write_text(&info.path, target) {
        return (false, format!("write failed: {e}"));
    }
    match read_text(&info.path) {
        Ok(got) if got == target => (true, got),
        Ok(got) => (
            false,
            format!("firmware ignored platform_profile write (expected {target:?}, read back {got:?})"),
        ),
        Err(e) => (false, format!("readback failed: {e}")),
    }
}

pub fn scan_hwmon_pwm(explicit_root: Option<&Path>) -> Vec<HwmonNode> {
    let root = sysroot(explicit_root);
    let base = root.join("sys/class/hwmon");
    let Ok(rd) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.starts_with("hwmon"))
                .unwrap_or(false)
        })
        .collect();
    dirs.sort();

    let mut out = Vec::new();
    for hwdir in dirs {
        let hwmon = hwdir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("hwmon")
            .to_string();
        let name = read_text(&hwdir.join("name"))
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| hwmon.clone());
        let Ok(entries) = fs::read_dir(&hwdir) else {
            continue;
        };
        let mut ctrls: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("pwm") && n.ends_with("_enable"))
                    .unwrap_or(false)
            })
            .collect();
        ctrls.sort();
        for path in ctrls {
            let control = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            let current = read_text(&path).ok();
            let writable = is_writable(&path);
            out.push(HwmonNode {
                path,
                hwmon: hwmon.clone(),
                name: name.clone(),
                control,
                current,
                writable,
                verified: false,
                boost_value: "0".into(),
                auto_value: "2".into(),
                reason: String::new(),
            });
        }
    }
    out
}

pub fn probe_hwmon_pwm(path: &Path, explicit_root: Option<&Path>, force: bool) -> HwmonNode {
    let root = sysroot(explicit_root);
    let real_root = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let key = (real_root, path.to_path_buf());

    if !force {
        if let Ok(guard) = PROBE_CACHE.lock() {
            if let Some(cached) = guard.as_ref().and_then(|m| m.get(&key)) {
                let mut res = cached.clone();
                if let Ok(cur) = read_text(path) {
                    res.current = Some(cur);
                }
                return res;
            }
        }
    }

    let hwdir = path.parent().unwrap_or_else(|| Path::new(""));
    let hwmon = hwdir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("hwmon")
        .to_string();
    let name = read_text(&hwdir.join("name"))
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| hwmon.clone());
    let control = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();

    let mut base = HwmonNode {
        path: path.to_path_buf(),
        hwmon,
        name,
        control,
        current: read_text(path).ok(),
        writable: is_writable(path),
        verified: false,
        boost_value: "0".into(),
        auto_value: "2".into(),
        reason: String::new(),
    };

    if let Some(why) = write_gate() {
        base.reason = why;
        return base;
    }

    let finish = |res: HwmonNode| -> HwmonNode {
        if let Ok(mut guard) = PROBE_CACHE.lock() {
            guard
                .get_or_insert_with(HashMap::new)
                .insert(key.clone(), res.clone());
        }
        res
    };

    if !base.writable {
        base.reason = "PermissionError: sysfs attribute is not writable".into();
        return finish(base);
    }

    let orig = match read_text(path) {
        Ok(s) => s,
        Err(e) => {
            base.reason = format!("read error: {e}");
            return finish(base);
        }
    };
    base.current = Some(orig.clone());

    let test_val = if orig != "0" { "0" } else { "2" };
    if let Err(e) = write_text(path, test_val) {
        base.reason = format!("write error: {e}");
        return finish(base);
    }
    let got = match read_text(path) {
        Ok(s) => s,
        Err(e) => {
            let _ = write_text(path, &orig);
            base.reason = format!("readback error: {e}");
            return finish(base);
        }
    };
    if got != test_val {
        let _ = write_text(path, &orig);
        base.reason = format!("write ignored (expected {test_val:?}, read back {got:?})");
        return finish(base);
    }
    if let Err(e) = write_text(path, &orig) {
        base.reason = format!("restore failed ({e})");
        return finish(base);
    }
    match read_text(path) {
        Ok(restored) if restored == orig => {
            base.verified = true;
            base.current = Some(restored);
            base.auto_value = if orig == "0" { "2".into() } else { orig };
            base.reason = "verified".into();
            finish(base)
        }
        Ok(restored) => {
            base.reason = format!("restore verification failed (expected {orig:?}, read back {restored:?})");
            finish(base)
        }
        Err(e) => {
            base.reason = format!("restore readback failed: {e}");
            finish(base)
        }
    }
}

pub fn set_hwmon_fan_boost(enabled: bool, explicit_root: Option<&Path>) -> (bool, String) {
    if let Some(why) = write_gate() {
        return (false, why);
    }
    let targets = scan_hwmon_pwm(explicit_root);
    if targets.is_empty() {
        return (false, "no hwmon pwm*_enable fan control found".into());
    }
    let mut verified = Vec::new();
    let mut reasons = Vec::new();
    for item in &targets {
        let p = probe_hwmon_pwm(&item.path, explicit_root, false);
        if p.verified {
            verified.push(p);
        } else if !p.reason.is_empty() {
            reasons.push(format!("{}: {}", p.control, p.reason));
        }
    }
    if verified.is_empty() {
        return (
            false,
            if reasons.is_empty() {
                "no verified writable hwmon fan control".into()
            } else {
                reasons.join("; ")
            },
        );
    }
    let root = sysroot(explicit_root);
    let real_root = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let mut changed = Vec::new();
    for p in verified {
        let want = if enabled { &p.boost_value } else { &p.auto_value };
        if let Err(e) = write_text(&p.path, want) {
            return (false, format!("{}: {e}", p.control));
        }
        match read_text(&p.path) {
            Ok(got) if got == *want => {
                if let Ok(mut guard) = PROBE_CACHE.lock() {
                    if let Some(entry) = guard
                        .as_mut()
                        .and_then(|m| m.get_mut(&(real_root.clone(), p.path.clone())))
                    {
                        entry.current = Some(got.clone());
                    }
                }
                changed.push(format!("{}={got}", p.control));
            }
            Ok(got) => {
                return (
                    false,
                    format!("{} ignored write (expected {want:?}, read back {got:?})", p.control),
                );
            }
            Err(e) => return (false, format!("{}: {e}", p.control)),
        }
    }
    (true, changed.join(", "))
}

pub fn vendor_fan_info(explicit_root: Option<&Path>) -> VendorFanInfo {
    let root = sysroot(explicit_root);
    let path = root.join(LG_FAN_MODE);
    if !path.exists() {
        return VendorFanInfo {
            driver: "lg-laptop",
            available: false,
            mode: None,
            mode_name: None,
            writable: false,
            path,
        };
    }
    let mode = read_text(&path)
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&v| lg_fan_mode_name(v).is_some());
    let writable = is_writable(&path) || helperd_fan_available(explicit_root);
    VendorFanInfo {
        driver: "lg-laptop",
        available: true,
        mode,
        mode_name: mode.and_then(lg_fan_mode_name).map(String::from),
        writable,
        path,
    }
}

pub fn set_vendor_fan_mode(mode_raw: &str, explicit_root: Option<&Path>) -> (bool, String) {
    if let Some(why) = write_gate() {
        return (false, why);
    }
    let val = match normalize_vendor_fan_mode(mode_raw) {
        Ok(v) => v,
        Err(e) => return (false, e),
    };
    let info = vendor_fan_info(explicit_root);
    if !info.available {
        return (false, "lg-laptop fan_mode is not present".into());
    }
    if !is_writable(&info.path) {
        return set_vendor_fan_via_helper(val);
    }
    let val_str = val.to_string();
    if let Err(e) = write_text(&info.path, &val_str) {
        return (false, format!("write failed: {e}"));
    }
    match read_text(&info.path) {
        Ok(got) if got == val_str => (
            true,
            format!("{val} ({})", lg_fan_mode_name(val).unwrap_or("unknown")),
        ),
        Ok(got) => (
            false,
            format!("lg-laptop ignored fan_mode write (expected {val_str:?}, read back {got:?})"),
        ),
        Err(e) => (false, format!("readback failed: {e}")),
    }
}

pub fn inspect(explicit_root: Option<&Path>, probe: bool) -> CoolingState {
    let root = sysroot(explicit_root);
    let real_root = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let t1 = platform_profile_info(Some(&root));
    let mut candidates = scan_hwmon_pwm(Some(&root));
    let mut verified_nodes = Vec::new();

    if probe && !in_automation() {
        for cand in &mut candidates {
            let res = probe_hwmon_pwm(&cand.path, Some(&root), false);
            cand.verified = res.verified;
            cand.reason = res.reason.clone();
            if res.verified {
                verified_nodes.push(res);
            }
        }
    } else if let Ok(guard) = PROBE_CACHE.lock() {
        for cand in &mut candidates {
            if let Some(cached) = guard
                .as_ref()
                .and_then(|m| m.get(&(real_root.clone(), cand.path.clone())))
            {
                if cached.verified {
                    let mut entry = cached.clone();
                    entry.current = cand.current.clone();
                    cand.verified = true;
                    cand.reason = "verified".into();
                    verified_nodes.push(entry);
                    continue;
                }
            }
            cand.verified = false;
            cand.reason = if cand.writable {
                "not probed".into()
            } else {
                "PermissionError: sysfs attribute is not writable".into()
            };
        }
    }

    let t3 = vendor_fan_info(Some(&root));
    let fan_boost_available = !verified_nodes.is_empty();
    let fan_boost_active = verified_nodes
        .iter()
        .any(|n| n.current.as_deref() == Some(n.boost_value.as_str()));

    let mut parts = Vec::new();
    if t1.available {
        parts.push(format!(
            "ACPI platform_profile: {}",
            t1.current.as_deref().unwrap_or("unknown")
        ));
    }
    if fan_boost_available {
        parts.push(format!(
            "Fan boost: {} ({} verified)",
            if fan_boost_active { "on" } else { "auto" },
            verified_nodes.len()
        ));
    }
    if t3.available {
        parts.push(format!(
            "Vendor fan mode: {}",
            t3.mode_name.as_deref().unwrap_or("unknown")
        ));
    }

    let summary = if parts.is_empty() {
        "no controllable sysfs cooling profile detected".into()
    } else {
        parts.join(" · ")
    };

    CoolingState {
        profile: t1.current.clone(),
        choices: t1.choices.clone(),
        platform_profile: t1,
        fan_boost_available,
        fan_boost_active,
        verified_nodes,
        candidates,
        vendor_fan: t3,
        summary,
    }
}

pub fn sync_for_plan(
    plan: &str,
    explicit_root: Option<&Path>,
    probe: bool,
    fan_boost: &str,
    vendor_mode: &str,
) -> Value {
    sync_for_plan_opts(plan, explicit_root, probe, fan_boost, vendor_mode, true)
}

/// Background-safe variant used by `nfua-powerd::apply_all`: never triggers `auth_admin`
/// `ChargeLimit1.SetFanProfile` opportunistically when sysfs `fan_mode` is not directly writable.
pub fn sync_for_plan_background(
    plan: &str,
    explicit_root: Option<&Path>,
    probe: bool,
    fan_boost: &str,
    vendor_mode: &str,
) -> Value {
    sync_for_plan_opts(plan, explicit_root, probe, fan_boost, vendor_mode, false)
}

fn sync_for_plan_opts(
    plan: &str,
    explicit_root: Option<&Path>,
    probe: bool,
    fan_boost: &str,
    vendor_mode: &str,
    allow_privileged_helper: bool,
) -> Value {
    if let Some(why) = write_gate() {
        return json!({"ok": false, "refused": why, "tier": Value::Null});
    }
    let root = sysroot(explicit_root);
    let t1 = platform_profile_info(Some(&root));
    let mut t1_ok = false;
    let mut t1_res = Value::Null;
    if t1.available {
        if let Some(target) = profile_for_plan(plan, &t1.choices) {
            if t1.current.as_deref() == Some(target.as_str()) {
                t1_res = json!({"ok": true, "target": target, "detail": target});
                t1_ok = true;
            } else {
                let (ok, detail) = set_platform_profile(&target, Some(&root));
                t1_res = json!({"ok": ok, "target": target, "detail": detail});
                t1_ok = ok;
            }
        }
    }

    let info = inspect(Some(&root), probe);
    let mut t2_res = Value::Null;
    if info.fan_boost_available {
        let want_boost = match fan_boost {
            "off" => false,
            "on" => true,
            _ => (plan == "performance" && !t1_ok) || plan == "max-performance",
        };
        if want_boost || info.fan_boost_active {
            let (ok, detail) = set_hwmon_fan_boost(want_boost, Some(&root));
            t2_res = json!({
                "ok": ok,
                "active": if ok { want_boost } else { info.fan_boost_active },
                "detail": detail,
            });
        }
    }

    let mut t3_res = Value::Null;
    let can_write_vendor = info.vendor_fan.available
        && (is_writable(&info.vendor_fan.path)
            || (allow_privileged_helper && info.vendor_fan.writable));
    if can_write_vendor {
        let target_v = if vendor_mode == "auto" {
            plan_to_lg_fan_mode(plan).map(|n| n.to_string())
        } else {
            Some(vendor_mode.to_string())
        };
        if let Some(tv) = target_v {
            if let Some(n) = normalize_vendor_fan_mode(&tv)
                .ok()
                .filter(|&n| !is_writable(&info.vendor_fan.path) && info.vendor_fan.mode == Some(n))
            {
                t3_res = json!({
                    "ok": true,
                    "detail": format!("{n} ({})", lg_fan_mode_name(n).unwrap_or("unknown")),
                });
            } else {
                let (ok, detail) = set_vendor_fan_mode(&tv, Some(&root));
                t3_res = json!({"ok": ok, "detail": detail});
            }
        }
    }

    json!({
        "plan": plan,
        "platform_profile": t1_res,
        "fan_boost": t2_res,
        "vendor_fan": t3_res,
    })

}

#[cfg(test)]
mod ancestry_tests {
    use super::*;

    fn fake_proc(base: &Path, pid: u32, ppid: u32, comm: &str, environ: Option<&[u8]>, uid: u32) {
        let d = base.join(pid.to_string());
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("stat"), format!("{pid} ({comm}) S {ppid} 0 0")).unwrap();
        fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
        fs::write(
            d.join("status"),
            format!("Name:\t{comm}\nPPid:\t{ppid}\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
        if let Some(e) = environ {
            fs::write(d.join("environ"), e).unwrap();
        }
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!("nfua-power-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        base
    }

    /// `nfua-power --daemon` as `nfua-power.service`: its parent is `systemd --user`, whose
    /// `environ` is unreadable (non-dumpable) although it runs as the same user.
    #[test]
    fn user_service_manager_parent_is_not_automation() {
        let base = scratch("user-systemd");
        fake_proc(&base, 1367, 1, "systemd", None, 1000);
        fs::write(base.join("1367/cmdline"), b"/usr/lib/systemd/systemd\0--user\0").unwrap();
        assert!(!ancestry_is_automation_in(&base, 1367));
        fs::write(base.join("1367/cmdline"), b"/lib/systemd/systemd\0--user\0").unwrap();
        assert!(!ancestry_is_automation_in(&base, 1367));
        // Same shape but not the real service manager: still fails closed.
        fs::write(base.join("1367/cmdline"), b"/home/u/systemd\0--user\0").unwrap();
        assert!(ancestry_is_automation_in(&base, 1367));
        fake_proc(&base, 1368, 900, "systemd", None, 1000);
        fs::write(base.join("1368/cmdline"), b"/usr/lib/systemd/systemd\0--user\0").unwrap();
        assert!(ancestry_is_automation_in(&base, 1368), "a nested 'systemd' is not the session boundary");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn unreadable_same_user_shell_still_fails_closed() {
        let base = scratch("bash");
        fake_proc(&base, 800, 1, "bash", None, 1000);
        fs::write(base.join("800/cmdline"), b"/usr/lib/systemd/systemd\0--user\0").unwrap();
        assert!(ancestry_is_automation_in(&base, 800));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn agent_markers_still_refuse() {
        // On ourselves.
        let os = |k: &str, v: &str| (std::ffi::OsString::from(k), std::ffi::OsString::from(v));
        assert!(env_is_automation([os("HOME", "/h"), os("NFUA_AGENT_READONLY", "1")]));
        assert!(!env_is_automation([os("HOME", "/h"), os("NFUA_AGENT_READONLY", "")]));
        assert!(!env_is_automation([os("HOME", "/h"), os("DISPLAY", ":0")]));
        // On a readable ancestor, even with `systemd --user` further up.
        let base = scratch("agent");
        fake_proc(&base, 1367, 1, "systemd", None, 1000);
        fs::write(base.join("1367/cmdline"), b"/usr/lib/systemd/systemd\0--user\0").unwrap();
        fake_proc(&base, 900, 1367, "bash", Some(b"NFUA_AGENT_READONLY=1\0HOME=/h\0"), 1000);
        fake_proc(&base, 901, 900, "env", Some(b""), 1000);
        assert!(ancestry_is_automation_in(&base, 900));
        assert!(ancestry_is_automation_in(&base, 901));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn launching_ancestry_marks_an_emptied_environment() {
        let base = std::env::temp_dir().join(format!("nfua-power-ancestry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        // marked shell (300) -> env -i wrapper (400) -> us
        fake_proc(&base, 300, 200, "bash", Some(b"NFUA_AGENT_READONLY=1\0HOME=/h\0"), 1000);
        fake_proc(&base, 200, 100, "systemd", Some(b"HOME=/h\0"), 1000);
        fake_proc(&base, 400, 300, "env", Some(b""), 1000);
        assert!(ancestry_is_automation_in(&base, 400));
        // clean session: shell started by the session manager under systemd
        fake_proc(&base, 500, 200, "bash", Some(b"HOME=/h\0"), 1000);
        assert!(!ancestry_is_automation_in(&base, 500));
        // reparented to init: no launching session left
        assert!(!ancestry_is_automation_in(&base, 1));
        // unreadable root-owned parent (login manager) is the boundary
        fake_proc(&base, 600, 1, "lightdm", None, 0);
        assert!(!ancestry_is_automation_in(&base, 600));
        // unreadable parent of the same user fails closed
        fake_proc(&base, 700, 1, "mystery", None, 1000);
        assert!(ancestry_is_automation_in(&base, 700));
        let _ = fs::remove_dir_all(&base);
    }
}
