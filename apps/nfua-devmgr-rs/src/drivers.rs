//! Driver & Firmware (`fwupd`) discovery, dry-run planning, restore-point checks,
//! recovery note generation, and user-initiated handoff (`nfua-install` / `fwupdmgr`)
//! matching `nfua-devmgr/drivers.py`, `drvjob.py`, and `run.py`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths;
use serde_json::{json, Value};

use crate::hw::Device;

pub const APP: &str = "nfua-devmgr";
pub const VAAPI_PKG: &str = "nvidia-vaapi-driver";
const TOOLS: &[&str] = &["ubuntu-drivers", "dpkg-query", "fwupdmgr", "dkms", "apt-cache"];
const BOOT_KEY_PLUGINS: &[&str] = &["uefi_db", "uefi_dbx", "uefi_kek", "uefi_pk", "uefi_sbat"];

pub const AGENT_GATE: &str =
    "Not from an automation session: a driver or firmware change is only made by the user.";
pub const HARNESS_GATE: &str = "Inside a test harness only the stand-in tools may run.";
pub const NO_INSTALLER: &str =
    "App Installer (nfua-install) is not installed: it carries out package changes.";
pub const OLD_INSTALLER: &str =
    "This App Installer cannot take driver jobs yet (it has no --packages).";

fn drivers_root() -> PathBuf {
    env::var("NFUA_DEVMGR_DRIVERS_ROOT")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn rp(path: &str) -> PathBuf {
    drivers_root().join(path.trim_start_matches('/'))
}

pub fn in_harness() -> bool {
    for k in [
        "NFUA_COMMON_RESTART_TEST",
        "NFUA_NO_BUS",
        "NFUA_HIDDEN_DISPLAY",
        "NFUA_HARNESS",
        "PYTEST_CURRENT_TEST",
        "RUST_TEST_THREADS",
    ] {
        if env::var(k).map(|v| !v.is_empty()).unwrap_or(false) {
            return true;
        }
    }
    let home = env::var("HOME").unwrap_or_default();
    home.starts_with("/tmp") || home.starts_with("/var/tmp") || home.starts_with("/dev/shm")
}

fn stand_in_active() -> bool {
    env::var("NFUA_DEVMGR_DRIVERS_STAND_IN")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
        && env::var("NFUA_DEVMGR_DRIVERS_ROOT")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
        && env::var("NFUA_DEVMGR_DRIVERS_BIN")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
}

pub fn in_automation_env() -> bool {
    for (k, v) in env::vars() {
        if v.is_empty() {
            continue;
        }
        // Agent-session / tool-family prefixes are hashed (see `agent_gate`).
        let kb = k.as_bytes();
        if nfua_common_rs::agent_gate::is_agent_env_key(kb)
            || nfua_common_rs::agent_gate::is_family_env_key(kb)
            || k.starts_with("MCP_")
            || nfua_common_rs::agent_gate::is_agent_env_pair(kb, v.as_bytes())
        {
            return true;
        }
    }
    false
}

pub fn change_gate() -> Option<String> {
    if in_automation_env() {
        return Some(AGENT_GATE.into());
    }
    if env::var("NFUA_DEVMGR_READONLY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        return Some("Read-only mode ($NFUA_DEVMGR_READONLY): nothing is changed.".into());
    }
    if in_harness() && !stand_in_active() {
        return Some(HARNESS_GATE.into());
    }
    None
}

fn is_exec(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

pub fn find_tool(name: &str) -> Option<PathBuf> {
    if let Ok(only) = env::var("NFUA_DEVMGR_DRIVERS_BIN") {
        if !only.is_empty() {
            let p = PathBuf::from(only).join(name);
            return is_exec(&p).then_some(p);
        }
    }
    if in_harness() {
        return None;
    }
    let mut dirs: Vec<PathBuf> = env::var_os("PATH")
        .map(|p| env::split_paths(&p).collect())
        .unwrap_or_else(|| vec![PathBuf::from("/usr/bin"), PathBuf::from("/bin")]);
    let local_bin = paths::home_dir().join(".local/bin");
    if !dirs.contains(&local_bin) {
        dirs.push(local_bin);
    }
    for d in dirs {
        let p = d.join(name);
        if is_exec(&p) {
            return Some(p);
        }
    }
    None
}

fn run_tool(name: &str, args: &[&str]) -> Option<(i32, String, String)> {
    let exe = find_tool(name)?;
    let out = Command::new(exe)
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .env("LANG", "C.UTF-8")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    Some((
        out.status.code().unwrap_or(1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

// ---------------------------------------------------------------------------
// Package Description & Flavour/Branch Matching
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PackageDesc {
    pub package: String,
    pub family: String,
    pub branch: Option<String>,
    pub server: bool,
    pub open: Option<bool>,
    pub builtin: bool,
    pub tag: Option<String>,
    pub label: String,
}

pub fn describe_package(pkg: &str) -> PackageDesc {
    if let Some(rest) = pkg.strip_prefix("nvidia-driver-") {
        let mut s = rest;
        let open = if let Some(stripped) = s.strip_suffix("-open") {
            s = stripped;
            true
        } else {
            false
        };
        let server = if let Some(stripped) = s.strip_suffix("-server") {
            s = stripped;
            true
        } else {
            false
        };
        if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
            let label = format!(
                "NVIDIA driver {s}{} ({} kernel modules)",
                if server { " for servers" } else { "" },
                if open { "open" } else { "proprietary" }
            );
            return PackageDesc {
                package: pkg.to_string(),
                family: "nvidia".into(),
                branch: Some(s.to_string()),
                server,
                open: Some(open),
                builtin: false,
                tag: Some(rest.to_string()),
                label,
            };
        }
    }
    if pkg == "xserver-xorg-video-nouveau" {
        return PackageDesc {
            package: pkg.to_string(),
            family: "nouveau".into(),
            branch: None,
            server: false,
            open: Some(true),
            builtin: true,
            tag: None,
            label: "Free driver nouveau (part of the system)".into(),
        };
    }
    PackageDesc {
        package: pkg.to_string(),
        family: "other".into(),
        branch: None,
        server: false,
        open: None,
        builtin: false,
        tag: None,
        label: pkg.to_string(),
    }
}

fn is_nv_driver_pkg(pkg: &str) -> bool {
    describe_package(pkg).family == "nvidia"
}

fn is_nv_family_pkg(pkg: &str) -> bool {
    pkg.starts_with("nvidia-")
        || pkg.starts_with("libnvidia-")
        || pkg.starts_with("linux-modules-nvidia-")
        || pkg.starts_with("linux-objects-nvidia-")
        || pkg.starts_with("linux-signatures-nvidia-")
        || pkg.starts_with("xserver-xorg-video-nvidia-")
}

fn share_key(tag: &str) -> &str {
    tag.strip_suffix("-open").unwrap_or(tag)
}

fn flavour_packages(tag: &str, names: &[String]) -> Vec<String> {
    let exact: HashSet<String> = [
        format!("nvidia-driver-{tag}"),
        format!("nvidia-dkms-{tag}"),
        format!("nvidia-kernel-source-{tag}"),
    ]
    .into_iter()
    .collect();
    let prefixes = [
        format!("linux-modules-nvidia-{tag}-"),
        format!("linux-objects-nvidia-{tag}-"),
        format!("linux-signatures-nvidia-{tag}-"),
    ];
    let mut out = Vec::new();
    for n in names {
        if exact.contains(n) {
            out.push(n.clone());
            continue;
        }
        if let Some(rest) = prefixes.iter().find_map(|p| n.strip_prefix(p.as_str())) {
            if !rest.starts_with("open") && !rest.starts_with("server") {
                out.push(n.clone());
            }
        }
    }
    out
}

fn branch_packages(share: &str, names: &[String]) -> Vec<String> {
    let needle = format!("-{share}");
    let server_needle = format!("-{share}-server");
    let mut out = Vec::new();
    for n in names {
        if !is_nv_family_pkg(n) {
            continue;
        }
        if !share.ends_with("-server") && n.contains(&server_needle) {
            continue;
        }
        if let Some(pos) = n.find(&needle) {
            let after = &n[pos + needle.len()..];
            let ok = after.is_empty()
                || after.starts_with("-open")
                || after.starts_with("-generic")
                || after.starts_with("-lowlatency")
                || (after.starts_with('-')
                    && after
                        .as_bytes()
                        .get(1)
                        .map(|b| b.is_ascii_digit())
                        .unwrap_or(false));
            if ok {
                out.push(n.clone());
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Driver State Data Structures & Discovery
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DriverChoice {
    pub package: String,
    pub family: String,
    pub branch: Option<String>,
    pub server: bool,
    pub open: Option<bool>,
    pub builtin: bool,
    pub tag: Option<String>,
    pub label: String,
    pub free: bool,
    pub recommended: bool,
    pub source: String,
    pub modules: Option<String>,
    pub installed: bool,
    pub in_use: bool,
}

impl DriverChoice {
    pub fn as_json(&self) -> Value {
        json!({
            "package": self.package,
            "family": self.family,
            "branch": self.branch,
            "server": self.server,
            "open": self.open,
            "builtin": self.builtin,
            "tag": self.tag,
            "label": self.label,
            "free": self.free,
            "recommended": self.recommended,
            "source": self.source,
            "modules": self.modules,
            "installed": self.installed,
            "in_use": self.in_use,
        })
    }
}

#[derive(Debug, Clone)]
pub struct LoadedNvidia {
    pub version: String,
    pub open: Option<bool>,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct PreviousDriver {
    pub package: String,
    pub date: String,
    pub label: String,
    pub offered: bool,
}

#[derive(Debug, Clone)]
pub struct DriverDevice {
    pub syspath: String,
    pub id: String,
    pub modalias: String,
    pub vendor: String,
    pub model: String,
    pub display: bool,
    pub choices: Vec<DriverChoice>,
    pub in_use: Option<String>,
    pub in_use_label: String,
    pub loaded: Option<LoadedNvidia>,
    pub previous: Option<PreviousDriver>,
}

impl DriverDevice {
    pub fn as_json(&self) -> Value {
        json!({
            "syspath": self.syspath,
            "id": self.id,
            "modalias": self.modalias,
            "vendor": self.vendor,
            "model": self.model,
            "display": self.display,
            "choices": self.choices.iter().map(|c| c.as_json()).collect::<Vec<_>>(),
            "in_use": self.in_use,
            "in_use_label": self.in_use_label,
            "loaded": self.loaded.as_ref().map(|l| json!({
                "version": l.version,
                "open": l.open,
                "text": l.text,
            })),
            "previous": self.previous.as_ref().map(|p| json!({
                "package": p.package,
                "date": p.date,
                "label": p.label,
                "offered": p.offered,
            })),
        })
    }
}

#[derive(Debug, Clone)]
pub struct InstalledPkg {
    pub package: String,
    pub arch: String,
    pub version: String,
}

#[derive(Debug, Clone)]
pub struct AptEvent {
    pub date: String,
    pub command: String,
    pub installed: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct VrrState {
    pub off: bool,
    pub file: Option<String>,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct DkmsState {
    pub present: bool,
    pub modules: Vec<String>,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct VaapiState {
    pub package: String,
    pub installed: bool,
    pub available: bool,
    pub candidate: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DriversState {
    pub tools: BTreeMap<String, bool>,
    pub devices: Vec<DriverDevice>,
    pub installed: Vec<InstalledPkg>,
    pub errors: Vec<String>,
    pub vrr: VrrState,
    pub dkms: DkmsState,
    pub vaapi: VaapiState,
    pub history: Vec<AptEvent>,
}

impl DriversState {
    pub fn display_device(&self) -> Option<&DriverDevice> {
        self.devices.iter().find(|d| d.display)
    }

    pub fn device(&self, dev_id: &str) -> Option<&DriverDevice> {
        let norm = dev_id.strip_prefix("/sys").unwrap_or(dev_id);
        self.devices
            .iter()
            .find(|d| d.id == norm || d.syspath == dev_id)
    }

    pub fn as_json(&self) -> Value {
        let display = self.display_device().map(|d| d.as_json());
        json!({
            "tools": self.tools,
            "devices": self.devices.iter().map(|d| d.as_json()).collect::<Vec<_>>(),
            "installed": self.installed.iter().map(|p| json!({
                "package": p.package,
                "arch": p.arch,
                "version": p.version,
            })).collect::<Vec<_>>(),
            "errors": self.errors,
            "vrr": {
                "off": self.vrr.off,
                "file": self.vrr.file,
                "note": self.vrr.note,
            },
            "dkms": {
                "present": self.dkms.present,
                "modules": self.dkms.modules,
                "note": self.dkms.note,
            },
            "vaapi": {
                "package": self.vaapi.package,
                "installed": self.vaapi.installed,
                "available": self.vaapi.available,
                "candidate": self.vaapi.candidate,
            },
            "history": self.history.iter().map(|e| json!({
                "date": e.date,
                "command": e.command,
                "installed": e.installed,
                "removed": e.removed,
            })).collect::<Vec<_>>(),
            "display": display,
        })
    }

    pub fn summary_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        let disp = self.display_device();
        if let Some(d) = disp {
            out.push(format!("Display adapter: {}", d.model));
            out.push(format!("  Driver in use: {}", d.in_use_label));
            if let Some(ref l) = d.loaded {
                let kind = match l.open {
                    Some(true) => "open",
                    Some(false) => "proprietary",
                    None => "?",
                };
                out.push(format!("  Loaded module: {} ({kind})", l.version));
            }
            if let Some(ref p) = d.previous {
                out.push(format!("  Used before: {} ({})", p.label, p.date));
            }
            out.push(format!("  Variable refresh: {}", self.vrr.note));
            out.push("  Offered:".into());
            for c in &d.choices {
                let mut tags = Vec::new();
                if c.in_use {
                    tags.push("in use");
                }
                if c.recommended {
                    tags.push("recommended");
                }
                if c.installed && !c.in_use {
                    tags.push("installed");
                }
                let tag_s = if tags.is_empty() {
                    String::new()
                } else {
                    format!("  ({})", tags.join(", "))
                };
                out.push(format!("    {}  [{}]{tag_s}", c.package, c.label));
            }
        }
        for d in &self.devices {
            if disp.map(|x| x.id == d.id).unwrap_or(false) {
                continue;
            }
            let title = if d.model.is_empty() { &d.id } else { &d.model };
            out.push(format!("{title}: {}", d.in_use_label));
            for c in &d.choices {
                out.push(format!("    {}", c.package));
            }
        }
        out.push(format!("Kernel module builds: {}", self.dkms.note));
        for e in &self.errors {
            out.push(format!("Note: {e}"));
        }
        out
    }
}

pub fn parse_ubuntu_drivers_devices(text: &str) -> Vec<DriverDevice> {
    let mut out: Vec<DriverDevice> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("== ") {
            if let Some(sp) = rest.strip_suffix(" ==") {
                let sp = sp.trim().to_string();
                let id = sp.strip_prefix("/sys").unwrap_or(&sp).to_string();
                out.push(DriverDevice {
                    syspath: sp,
                    id,
                    modalias: String::new(),
                    vendor: String::new(),
                    model: String::new(),
                    display: false,
                    choices: Vec::new(),
                    in_use: None,
                    in_use_label: String::new(),
                    loaded: None,
                    previous: None,
                });
                continue;
            }
        }
        let Some(cur) = out.last_mut() else {
            continue;
        };
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        match k {
            "modalias" => cur.modalias = v.to_string(),
            "vendor" => cur.vendor = v.to_string(),
            "model" => cur.model = v.to_string(),
            "driver" => {
                let (pkg, flag_str) = match v.split_once(" - ") {
                    Some((p, f)) => (p.trim(), f.trim()),
                    None => (v, ""),
                };
                let flags: Vec<&str> = flag_str.split_whitespace().collect();
                let desc = describe_package(pkg);
                let free = flags.contains(&"free") && !flags.contains(&"non-free");
                let recommended = flags.contains(&"recommended");
                let builtin = flags.contains(&"builtin") || desc.builtin;
                let source = flags.first().copied().unwrap_or("").to_string();
                cur.choices.push(DriverChoice {
                    package: desc.package,
                    family: desc.family,
                    branch: desc.branch,
                    server: desc.server,
                    open: desc.open,
                    builtin,
                    tag: desc.tag,
                    label: desc.label,
                    free,
                    recommended,
                    source,
                    modules: None,
                    installed: false,
                    in_use: false,
                });
            }
            _ => {}
        }
    }
    for d in &mut out {
        sort_choices(&mut d.choices);
    }
    out
}

/// The driver tool prints its choices in hash order, so the same machine showed a
/// different list order on every launch. Sort them stably: vendor drivers first, newest
/// branch first, desktop before server, open before proprietary; built-in drivers last.
pub fn sort_choices(choices: &mut [DriverChoice]) {
    fn branch_num(c: &DriverChoice) -> u64 {
        c.branch
            .as_deref()
            .and_then(|b| b.parse::<u64>().ok())
            .unwrap_or(0)
    }
    choices.sort_by(|a, b| {
        a.builtin
            .cmp(&b.builtin)
            .then_with(|| a.family.cmp(&b.family))
            .then_with(|| branch_num(b).cmp(&branch_num(a)))
            .then_with(|| a.server.cmp(&b.server))
            .then_with(|| (a.open != Some(true)).cmp(&(b.open != Some(true))))
            .then_with(|| a.package.cmp(&b.package))
    });
}

pub fn parse_ubuntu_drivers_list(text: &str) -> HashMap<String, Option<String>> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let pkg = t
            .split(|c: char| c.is_whitespace() || c == ',')
            .next()
            .unwrap_or("");
        if pkg.is_empty()
            || !pkg
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-'))
        {
            continue;
        }
        let mods = t
            .split_once("kernel modules provided by ")
            .and_then(|(_, rest)| rest.split(|c: char| c == ')' || c.is_whitespace()).next())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.insert(pkg.to_string(), mods);
    }
    out
}

fn read_installed_packages() -> Vec<InstalledPkg> {
    let Some((_, stdout, _)) = run_tool(
        "dpkg-query",
        &[
            "-W",
            "-f",
            "${db:Status-Abbrev}\t${Package}\t${Architecture}\t${Version}\n",
            "nvidia-*",
            "libnvidia-*",
            "linux-modules-nvidia-*",
            "linux-objects-nvidia-*",
            "linux-signatures-nvidia-*",
            "xserver-xorg-video-nouveau",
        ],
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in stdout.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() == 4 && f[0].starts_with("ii") {
            out.push(InstalledPkg {
                package: f[1].to_string(),
                arch: f[2].to_string(),
                version: f[3].to_string(),
            });
        }
    }
    out
}

fn loaded_nvidia() -> Option<LoadedNvidia> {
    if let Ok(t) = fs::read_to_string(rp("/proc/driver/nvidia/version")) {
        let first = t.lines().next().unwrap_or("").trim().to_string();
        let version = first
            .split_whitespace()
            .find(|tok| {
                let mut parts = tok.split('.');
                let a = parts.next().unwrap_or("");
                let b = parts.next().unwrap_or("");
                !a.is_empty()
                    && !b.is_empty()
                    && a.bytes().all(|c| c.is_ascii_digit())
                    && b.bytes().all(|c| c.is_ascii_digit())
            })
            .unwrap_or("")
            .to_string();
        return Some(LoadedNvidia {
            version,
            open: Some(first.contains("Open Kernel Module")),
            text: first,
        });
    }
    if let Ok(v) = fs::read_to_string(rp("/sys/module/nvidia/version")) {
        return Some(LoadedNvidia {
            version: v.trim().to_string(),
            open: None,
            text: String::new(),
        });
    }
    None
}

fn nouveau_loaded() -> bool {
    rp("/sys/module/nouveau").is_dir()
}

fn read_vrr_state() -> VrrState {
    let dir = rp("/etc/X11/xorg.conf.d");
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("conf"))
        .collect();
    files.sort();
    for f in files {
        let Ok(t) = fs::read_to_string(&f) else {
            continue;
        };
        for line in t.lines() {
            let l = line.trim();
            if l.starts_with('#') {
                continue;
            }
            let low = l.to_ascii_lowercase();
            let gsync_off = low.contains("allowgsynccompatible")
                && low.contains('=')
                && low.contains("off");
            let vrr_off = low.contains("\"variablerefresh\"")
                && (low.contains("\"false\"") || low.contains("\"off\"") || low.contains("\"0\""));
            if gsync_off || vrr_off {
                let name = f
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                return VrrState {
                    off: true,
                    file: Some(name.clone()),
                    note: format!(
                        "Off from the first frame (X settings file {name}); it applies to every NVIDIA driver, so a driver change keeps it off."
                    ),
                };
            }
        }
    }
    VrrState {
        off: false,
        file: None,
        note: "Not kept off by an X settings file.".into(),
    }
}

fn read_dkms_state() -> DkmsState {
    if find_tool("dkms").is_none() {
        return DkmsState {
            present: false,
            modules: Vec::new(),
            note: "Not installed: the distribution's prebuilt kernel modules are used.".into(),
        };
    }
    let mods: Vec<String> = run_tool("dkms", &["status"])
        .map(|(_, out, _)| {
            out.lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let note = if mods.is_empty() {
        "Installed, no modules built.".into()
    } else {
        format!("{} module build(s).", mods.len())
    };
    DkmsState {
        present: true,
        modules: mods,
        note,
    }
}

fn read_vaapi_state(installed_names: &HashSet<String>) -> VaapiState {
    let inst = installed_names.contains(VAAPI_PKG);
    let mut cand = None;
    if let Some((0, stdout, _)) = run_tool("apt-cache", &["policy", VAAPI_PKG]) {
        for line in stdout.lines() {
            if let Some(rest) = line.trim().strip_prefix("Candidate:") {
                let v = rest.trim();
                if !v.is_empty() && v != "(none)" {
                    cand = Some(v.to_string());
                }
                break;
            }
        }
    }
    VaapiState {
        package: VAAPI_PKG.into(),
        installed: inst,
        available: inst || cand.is_some(),
        candidate: cand,
    }
}

fn extract_apt_driver_pkgs(val: &str) -> Vec<String> {
    let mut out = Vec::new();
    for tok in val.split(',') {
        let t = tok.trim();
        let pkg = t.split(':').next().unwrap_or("").trim();
        if is_nv_driver_pkg(pkg) || pkg == "xserver-xorg-video-nouveau" {
            out.push(pkg.to_string());
        }
    }
    out
}

pub fn parse_apt_history_text(text: &str) -> Vec<AptEvent> {
    let mut events = Vec::new();
    let mut cur = AptEvent {
        date: String::new(),
        command: String::new(),
        installed: Vec::new(),
        removed: Vec::new(),
    };
    let flush = |cur: &mut AptEvent, events: &mut Vec<AptEvent>| {
        if !cur.installed.is_empty() || !cur.removed.is_empty() {
            events.push(cur.clone());
        }
        cur.date.clear();
        cur.command.clear();
        cur.installed.clear();
        cur.removed.clear();
    };
    for line in text.lines() {
        if line.trim().is_empty() {
            flush(&mut cur, &mut events);
            continue;
        }
        let Some((k, v)) = line.split_once(": ") else {
            continue;
        };
        match k {
            "Start-Date" => cur.date = v.split_whitespace().collect::<Vec<_>>().join(" "),
            "Commandline" => cur.command = v.trim().to_string(),
            "Install" | "Reinstall" | "Upgrade" | "Downgrade" => {
                cur.installed.extend(extract_apt_driver_pkgs(v));
            }
            "Remove" | "Purge" => {
                cur.removed.extend(extract_apt_driver_pkgs(v));
            }
            _ => {}
        }
    }
    flush(&mut cur, &mut events);
    events
}

fn read_apt_history() -> Vec<AptEvent> {
    let log = rp("/var/log/apt/history.log");
    let Ok(text) = fs::read_to_string(log) else {
        return Vec::new();
    };
    parse_apt_history_text(&text)
}

pub fn find_previous_driver(current: Option<&str>, events: &[AptEvent]) -> Option<(String, String)> {
    let cur = current?;
    for ev in events.iter().rev() {
        if ev.installed.iter().any(|p| p == cur) {
            if let Some(gone) = ev
                .removed
                .iter()
                .find(|p| p.as_str() != cur && is_nv_driver_pkg(p))
            {
                return Some((gone.clone(), ev.date.clone()));
            }
            return None;
        }
    }
    None
}

pub fn collect_state() -> DriversState {
    let mut tools = BTreeMap::new();
    for &t in TOOLS {
        tools.insert(t.to_string(), find_tool(t).is_some());
    }
    let mut errors = Vec::new();
    let mut devs = Vec::new();
    let mut mods: HashMap<String, Option<String>> = HashMap::new();

    if *tools.get("ubuntu-drivers").unwrap_or(&false) {
        match run_tool("ubuntu-drivers", &["devices"]) {
            Some((0, out, _)) => devs = parse_ubuntu_drivers_devices(&out),
            Some((_, out, err)) => {
                let msg = if !err.trim().is_empty() { err } else { out };
                let snippet: String = msg.trim().chars().take(300).collect();
                errors.push(format!("ubuntu-drivers devices: {snippet}"));
            }
            None => errors.push("ubuntu-drivers devices: missing".into()),
        }
        if let Some((0, out, _)) = run_tool("ubuntu-drivers", &["list"]) {
            mods = parse_ubuntu_drivers_list(&out);
        }
    } else {
        errors.push("ubuntu-drivers is not installed: no list of offered drivers.".into());
    }

    let inst = read_installed_packages();
    let names: HashSet<String> = inst.iter().map(|p| p.package.clone()).collect();
    let loaded = loaded_nvidia();
    let events = read_apt_history();

    for d in &mut devs {
        let display = d
            .choices
            .iter()
            .any(|c| c.family == "nvidia" || c.family == "nouveau")
            || (d.modalias.starts_with("pci:") && d.modalias.contains("bc03"));
        d.display = display;
        for c in &mut d.choices {
            c.modules = mods.get(&c.package).cloned().flatten();
            c.installed = names.contains(&c.package);
        }
        let in_use_pkg: Option<(String, String)> = if display {
            if let Some(ref ld) = loaded {
                let nv: Vec<&DriverChoice> = d
                    .choices
                    .iter()
                    .filter(|c| c.family == "nvidia" && c.installed)
                    .collect();
                let pick = nv
                    .iter()
                    .find(|c| ld.open.is_none() || c.open == ld.open)
                    .or_else(|| nv.first());
                if let Some(c) = pick {
                    Some((c.package.clone(), c.label.clone()))
                } else {
                    let mut have: Vec<&String> =
                        names.iter().filter(|n| is_nv_driver_pkg(n)).collect();
                    have.sort();
                    have.first().map(|p| {
                        let desc = describe_package(p);
                        (desc.package, desc.label)
                    })
                }
            } else if nouveau_loaded() {
                if let Some(c) = d.choices.iter().find(|c| c.family == "nouveau") {
                    Some((c.package.clone(), c.label.clone()))
                } else {
                    let desc = describe_package("xserver-xorg-video-nouveau");
                    Some((desc.package, desc.label))
                }
            } else {
                None
            }
        } else {
            d.choices
                .iter()
                .find(|c| c.installed)
                .map(|c| (c.package.clone(), c.label.clone()))
        };

        d.in_use = in_use_pkg.as_ref().map(|(p, _)| p.clone());
        d.in_use_label = in_use_pkg
            .map(|(_, l)| l)
            .unwrap_or_else(|| "No extra driver (the kernel's own, if any)".into());
        for c in &mut d.choices {
            c.in_use = d.in_use.as_deref() == Some(c.package.as_str());
        }
        d.loaded = if display { loaded.clone() } else { None };
        d.previous = if display {
            find_previous_driver(d.in_use.as_deref(), &events).map(|(pkg, date)| {
                let desc = describe_package(&pkg);
                let offered = d.choices.iter().any(|c| c.package == pkg);
                PreviousDriver {
                    package: pkg,
                    date,
                    label: desc.label,
                    offered,
                }
            })
        } else {
            None
        };
    }

    let history_tail = if events.len() > 20 {
        events[events.len() - 20..].to_vec()
    } else {
        events
    };

    DriversState {
        tools,
        devices: devs,
        installed: inst,
        errors,
        vrr: read_vrr_state(),
        dkms: read_dkms_state(),
        vaapi: read_vaapi_state(&names),
        history: history_tail,
    }
}

// ---------------------------------------------------------------------------
// Firmware (`fwupd`) Discovery & Planning
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct FirmwareRelease {
    pub version: String,
    pub summary: String,
    pub size: u64,
    pub urgency: String,
}

#[derive(Debug, Clone)]
pub struct FirmwareDevice {
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub plugin: String,
    pub serial: String,
    pub updatable: bool,
    pub flags: Vec<String>,
    pub risk: Option<String>,
    pub updates: Vec<FirmwareRelease>,
}

impl FirmwareDevice {
    pub fn as_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "vendor": self.vendor,
            "version": self.version,
            "plugin": self.plugin,
            "serial": self.serial,
            "updatable": self.updatable,
            "flags": self.flags,
            "risk": self.risk,
            "updates": self.updates.iter().map(|u| json!({
                "version": u.version,
                "summary": u.summary,
                "size": u.size,
                "urgency": u.urgency,
            })).collect::<Vec<_>>(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct FirmwareState {
    pub present: bool,
    pub devices: Vec<FirmwareDevice>,
    pub error: Option<String>,
}

impl FirmwareState {
    pub fn as_json(&self) -> Value {
        json!({
            "present": self.present,
            "devices": self.devices.iter().map(|d| d.as_json()).collect::<Vec<_>>(),
            "error": self.error,
        })
    }

    pub fn summary_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for d in &self.devices {
            let vend = if d.vendor.is_empty() {
                String::new()
            } else {
                format!(" ({})", d.vendor)
            };
            let ver = if d.version.is_empty() { "?" } else { &d.version };
            let upd = d
                .updates
                .first()
                .map(|u| format!("  -> update {}", u.version))
                .unwrap_or_default();
            let risk = if d.risk.as_deref() == Some("boot-keys") {
                "  [boot signature list]"
            } else {
                ""
            };
            lines.push(format!("{}{vend}: {ver}{upd}{risk}", d.name));
        }
        if let Some(ref e) = self.error {
            lines.push(e.clone());
        }
        lines
    }
}

pub fn parse_fwupd_json(devices_json: &str, updates_json: Option<&str>) -> Result<Vec<FirmwareDevice>, String> {
    let dev_doc: Value = serde_json::from_str(devices_json)
        .map_err(|_| "fwupd answered something unreadable.".to_string())?;
    let devs = dev_doc
        .get("Devices")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut ups: HashMap<String, Vec<FirmwareRelease>> = HashMap::new();
    if let Some(uj) = updates_json {
        if let Ok(upd_doc) = serde_json::from_str::<Value>(uj) {
            if let Some(arr) = upd_doc.get("Devices").and_then(Value::as_array) {
                for x in arr {
                    let Some(id) = x.get("DeviceId").and_then(Value::as_str) else {
                        continue;
                    };
                    let rels: Vec<FirmwareRelease> = x
                        .get("Releases")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .map(|u| FirmwareRelease {
                            version: u.get("Version").and_then(Value::as_str).unwrap_or("").into(),
                            summary: u.get("Summary").and_then(Value::as_str).unwrap_or("").into(),
                            size: u.get("Size").and_then(Value::as_u64).unwrap_or(0),
                            urgency: u.get("Urgency").and_then(Value::as_str).unwrap_or("").into(),
                        })
                        .collect();
                    ups.insert(id.to_string(), rels);
                }
            }
        }
    }

    let mut out = Vec::new();
    for x in devs {
        let name = x.get("Name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let id = x.get("DeviceId").and_then(Value::as_str).unwrap_or("").to_string();
        let plugin = x.get("Plugin").and_then(Value::as_str).unwrap_or("").to_string();
        let flags: Vec<String> = x
            .get("Flags")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        let risk = if BOOT_KEY_PLUGINS.contains(&plugin.as_str()) {
            Some("boot-keys".into())
        } else if flags.iter().any(|f| f == "require-ac" || f == "needs-reboot") {
            Some("restart".into())
        } else {
            None
        };
        let updates = ups.remove(&id).unwrap_or_default();
        out.push(FirmwareDevice {
            id,
            name: name.to_string(),
            vendor: x.get("Vendor").and_then(Value::as_str).unwrap_or("").into(),
            version: x.get("Version").and_then(Value::as_str).unwrap_or("").into(),
            plugin,
            serial: x.get("Serial").and_then(Value::as_str).unwrap_or("").into(),
            updatable: flags.iter().any(|f| f == "updatable"),
            flags,
            risk,
            updates,
        });
    }
    out.sort_by(|a, b| {
        a.updates
            .is_empty()
            .cmp(&b.updates.is_empty())
            .then_with(|| (!a.updatable).cmp(&!b.updatable))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    Ok(out)
}

pub fn collect_firmware() -> FirmwareState {
    if find_tool("fwupdmgr").is_none() {
        return FirmwareState {
            present: false,
            devices: Vec::new(),
            error: Some("fwupd is not installed: firmware is not shown.".into()),
        };
    }
    let Some((rc, stdout, stderr)) = run_tool("fwupdmgr", &["get-devices", "--json"]) else {
        return FirmwareState {
            present: true,
            devices: Vec::new(),
            error: Some("fwupd did not answer.".into()),
        };
    };
    if rc != 0 {
        let msg = if !stderr.trim().is_empty() { stderr } else { stdout };
        let snippet: String = msg.trim().chars().take(300).collect();
        return FirmwareState {
            present: true,
            devices: Vec::new(),
            error: Some(format!("fwupd did not answer: {snippet}")),
        };
    }
    let upd_json = run_tool("fwupdmgr", &["get-updates", "--json", "--no-metadata-check"])
        .filter(|(c, o, _)| *c == 0 && !o.trim().is_empty())
        .map(|(_, o, _)| o);
    match parse_fwupd_json(&stdout, upd_json.as_deref()) {
        Ok(devices) => FirmwareState {
            present: true,
            devices,
            error: None,
        },
        Err(e) => FirmwareState {
            present: true,
            devices: Vec::new(),
            error: Some(e),
        },
    }
}

#[allow(dead_code)]
pub fn firmware_for_device<'a>(fw: &'a FirmwareState, dev: &Device) -> Option<&'a FirmwareDevice> {
    let serial = dev.props.get("ID_SERIAL_SHORT").map(|s| s.as_str()).unwrap_or("");
    if !serial.is_empty() {
        if let Some(d) = fw.devices.iter().find(|x| !x.serial.is_empty() && x.serial == serial) {
            return Some(d);
        }
    }
    let dev_low = dev.name.to_ascii_lowercase();
    fw.devices.iter().find(|x| {
        !x.name.is_empty()
            && !BOOT_KEY_PLUGINS.contains(&x.plugin.as_str())
            && dev_low.contains(&x.name.to_ascii_lowercase())
    })
}

// ---------------------------------------------------------------------------
// Dry-Run Plans & Recovery Notes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DriverPlan {
    pub device: String,
    pub device_id: String,
    pub from: Option<String>,
    pub to: String,
    pub from_label: String,
    pub to_label: String,
    pub install: Vec<String>,
    pub remove: Vec<String>,
    pub display: bool,
    pub restart: bool,
    pub red: Vec<String>,
    pub refused: Option<String>,
    pub recovery: String,
    pub system_actions: Vec<String>,
}

impl DriverPlan {
    pub fn as_json(&self) -> Value {
        json!({
            "device": self.device,
            "device_id": self.device_id,
            "from": self.from,
            "to": self.to,
            "from_label": self.from_label,
            "to_label": self.to_label,
            "install": self.install,
            "remove": self.remove,
            "display": self.display,
            "restart": self.restart,
            "red": self.red,
            "refused": self.refused,
            "recovery": self.recovery,
            "system_actions": self.system_actions,
            "gate": change_gate(),
        })
    }
}

pub fn build_recovery_note(plan: &DriverPlan, restore_id: Option<&str>) -> String {
    let mut back: Vec<String> = Vec::new();
    if let Some(ref from_pkg) = plan.from {
        let fr = describe_package(from_pkg);
        back.push(from_pkg.clone());
        if fr.family == "nvidia" {
            if let Some(ref tag) = fr.tag {
                let meta = format!("linux-modules-nvidia-{tag}-generic");
                if plan.remove.contains(&meta) {
                    back.push(meta);
                }
            }
            for p in &plan.remove {
                if p.ends_with(":i386") || p.split(':').next() == Some(VAAPI_PKG) {
                    back.push(p.clone());
                }
            }
        }
    }
    let undo_new: Vec<String> = plan
        .install
        .iter()
        .filter(|p| !back.contains(p))
        .map(|p| {
            let base = p.split(':').next().unwrap_or(p);
            if p.ends_with(":i386") {
                format!("{base}:i386-")
            } else {
                format!("{base}-")
            }
        })
        .collect();
    let mut lines = vec![
        format!("Driver change: {} -> {}", plan.from_label, plan.to_label),
        format!("Device: {}", plan.device),
        String::new(),
        "If the desktop does not come back after the restart:".into(),
        "  1. Press Ctrl+Alt+F3 for a text console and sign in.".into(),
        "     (Black there too: restart, hold Shift or press Esc for the boot menu, pick".into(),
        "      Advanced options > recovery mode, then 'network' and 'root'.)".into(),
    ];
    if let Some(rid) = restore_id {
        lines.push(format!(
            "  2. Go back to the restore point made before the change ({rid}):"
        ));
        lines.push(format!("       sudo nfua-restore --restore {rid}"));
        lines.push("     or, if that is not possible:".into());
    } else {
        lines.push("  2. Put the previous driver back:".into());
    }
    if !back.is_empty() {
        let mut all = back;
        all.extend(undo_new);
        lines.push(format!("       sudo apt-get install {}", all.join(" ")));
    } else {
        let rm: Vec<&str> = plan
            .install
            .iter()
            .map(|p| p.split(':').next().unwrap_or(p.as_str()))
            .collect();
        lines.push(format!("       sudo apt-get remove {}", rm.join(" ")));
    }
    lines.push("  3. Restart:  sudo reboot".into());
    lines.push(String::new());
    lines.push("This note is kept in ~/.local/share/nfua/devmgr/driver-recovery.txt.".into());
    lines.join("\n") + "\n"
}

pub fn plan_switch(st: &DriversState, dev_id: &str, target: &str) -> DriverPlan {
    let d = st.device(dev_id);
    let to = describe_package(target);
    let from = d.and_then(|x| x.in_use.clone());
    let fr = from.as_deref().map(describe_package);
    let mut plan = DriverPlan {
        device: d.map(|x| x.model.clone()).unwrap_or_else(|| dev_id.into()),
        device_id: dev_id.into(),
        from: from.clone(),
        to: target.into(),
        from_label: fr
            .as_ref()
            .map(|x| x.label.clone())
            .unwrap_or_else(|| "No extra driver".into()),
        to_label: to.label.clone(),
        install: Vec::new(),
        remove: Vec::new(),
        display: d.map(|x| x.display).unwrap_or(false),
        restart: true,
        red: Vec::new(),
        refused: None,
        recovery: String::new(),
        system_actions: Vec::new(),
    };
    let Some(dev) = d else {
        plan.refused = Some("Device Manager has no driver list for this device.".into());
        return plan;
    };
    let Some(choice) = dev.choices.iter().find(|c| c.package == target) else {
        plan.refused = Some(format!(
            "{target} is not offered for this device by the distribution."
        ));
        return plan;
    };
    if from.as_deref() == Some(target) {
        plan.refused = Some(format!("{} is already in use.", to.label));
        return plan;
    }

    let mut names_seen = HashSet::new();
    let mut names = Vec::new();
    let mut arch_of: HashMap<String, BTreeSet<String>> = HashMap::new();
    for p in &st.installed {
        if names_seen.insert(p.package.clone()) {
            names.push(p.package.clone());
        }
        arch_of
            .entry(p.package.clone())
            .or_default()
            .insert(p.arch.clone());
    }

    if to.family == "nvidia" {
        plan.install.push(target.to_string());
        if let Some(ref m) = choice.modules {
            plan.install.push(m.clone());
        }
        if !to.server && st.vaapi.available && !st.vaapi.installed {
            plan.install.push(VAAPI_PKG.into());
        }
    } else if !choice.installed {
        plan.install.push(target.to_string());
    }

    if let Some(ref fr_desc) = fr {
        if fr_desc.family == "nvidia" {
            if let Some(ref fr_tag) = fr_desc.tag {
                let old_share = share_key(fr_tag);
                let new_share = if to.family == "nvidia" {
                    to.tag.as_deref().map(share_key)
                } else {
                    None
                };
                let mut gone: BTreeSet<String> =
                    flavour_packages(fr_tag, &names).into_iter().collect();
                if Some(old_share) != new_share {
                    gone.extend(branch_packages(old_share, &names));
                    if let Some(ns) = new_share {
                        let suffix = format!("-{old_share}");
                        for n in &names {
                            let has_i386 = arch_of
                                .get(n)
                                .map(|s| s.contains("i386"))
                                .unwrap_or(false);
                            if has_i386 && n.starts_with("libnvidia-") && n.ends_with(&suffix) {
                                let base = &n[..n.len() - old_share.len()];
                                plan.install.push(format!("{base}{ns}:i386"));
                            }
                        }
                    }
                }
                if to.family == "nouveau" && (names_seen.contains(VAAPI_PKG) || st.vaapi.installed) {
                    gone.insert(VAAPI_PKG.into());
                }
                for n in gone {
                    let arches = arch_of.get(&n);
                    if let Some(set) = arches {
                        for a in set {
                            if a == "i386" {
                                plan.remove.push(format!("{n}:i386"));
                            } else {
                                plan.remove.push(n.clone());
                            }
                        }
                    } else {
                        plan.remove.push(n);
                    }
                }
            }
        }
    }

    if plan.display {
        plan.red.push(
            "The screen runs on this driver. If the new one does not start, the desktop may not come back after the restart: keep the recovery note below."
                .into(),
        );
        if to.family == "nouveau" {
            plan.red.push(
                "The free driver gives far lower 3D speed; most games and video acceleration will not work well with it."
                    .into(),
            );
        }
        if let (Some(ref fr_desc), Some(ref to_b)) = (&fr, &to.branch) {
            if fr_desc.family == "nvidia" && to.family == "nvidia" {
                if let Some(ref fr_b) = fr_desc.branch {
                    if let (Ok(fb), Ok(tb)) = (fr_b.parse::<u32>(), to_b.parse::<u32>()) {
                        if tb < fb {
                            plan.red.push(format!(
                                "This is an older driver than the one in use ({fr_b} -> {to_b})."
                            ));
                        }
                    }
                }
            }
        }
        if to.family == "nvidia" && to.open == Some(false) {
            plan.red.push(
                "Proprietary kernel modules: the module is closed source; Secure Boot needs the distribution's signed build."
                    .into(),
            );
        }
    }
    if !plan.remove.is_empty() {
        plan.red
            .push(format!("{} package(s) are removed.", plan.remove.len()));
    }
    plan.recovery = build_recovery_note(&plan, None);
    plan
}

pub fn plan_rollback(st: &DriversState, dev_id: &str) -> DriverPlan {
    let d = st.device(dev_id);
    let prev = d.and_then(|x| x.previous.clone());
    let Some(prev) = prev else {
        let mut p = plan_switch(
            st,
            dev_id,
            d.and_then(|x| x.in_use.as_deref()).unwrap_or(""),
        );
        p.refused =
            Some("No earlier driver is known for this device (apt's history names none).".into());
        return p;
    };
    if !prev.offered {
        let mut p = plan_switch(st, dev_id, &prev.package);
        p.refused = Some(format!(
            "{} was used before, but the distribution no longer offers it.",
            prev.label
        ));
        return p;
    }
    plan_switch(st, dev_id, &prev.package)
}

#[derive(Debug, Clone)]
pub struct FirmwarePlan {
    pub device: String,
    pub fw_id: String,
    pub from: String,
    pub to: String,
    pub summary: String,
    pub risk: Option<String>,
    pub restart: bool,
    pub red: Vec<String>,
    pub refused: Option<String>,
}

impl FirmwarePlan {
    pub fn as_json(&self) -> Value {
        json!({
            "device": self.device,
            "fw_id": self.fw_id,
            "from": self.from,
            "to": self.to,
            "summary": self.summary,
            "risk": self.risk,
            "restart": self.restart,
            "red": self.red,
            "refused": self.refused,
            "gate": change_gate(),
        })
    }
}

pub fn plan_firmware(fw: &FirmwareState, fw_id: &str) -> FirmwarePlan {
    let x = fw.devices.iter().find(|d| d.id == fw_id);
    let Some(dev) = x else {
        return FirmwarePlan {
            device: fw_id.into(),
            fw_id: fw_id.into(),
            from: String::new(),
            to: String::new(),
            summary: String::new(),
            risk: None,
            restart: false,
            red: Vec::new(),
            refused: Some("fwupd does not list this device.".into()),
        };
    };
    let Some(up) = dev.updates.first() else {
        return FirmwarePlan {
            device: dev.name.clone(),
            fw_id: fw_id.into(),
            from: dev.version.clone(),
            to: String::new(),
            summary: String::new(),
            risk: dev.risk.clone(),
            restart: false,
            red: Vec::new(),
            refused: Some(format!("No firmware update is waiting for {}.", dev.name)),
        };
    };
    let restart = dev.flags.iter().any(|f| f == "needs-reboot");
    let mut red = Vec::new();
    if dev.risk.as_deref() == Some("boot-keys") {
        red.push(
            "This changes the list of signatures the firmware trusts at start-up. Other systems on this PC, older boot sticks or an older boot loader may be refused when Secure Boot is on, and it cannot simply be undone."
                .into(),
        );
    }
    if dev.flags.iter().any(|f| f == "require-ac") {
        red.push(
            "Do not switch the PC off while the update runs: the device could stop working.".into(),
        );
    }
    if restart {
        red.push("The update finishes at the next restart.".into());
    }
    FirmwarePlan {
        device: dev.name.clone(),
        fw_id: fw_id.into(),
        from: dev.version.clone(),
        to: up.version.clone(),
        summary: up.summary.clone(),
        risk: dev.risk.clone(),
        restart,
        red,
        refused: None,
    }
}

// ---------------------------------------------------------------------------
// Readiness Check (`--drivers --check`) & Execution Handoff
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CheckResult {
    pub installer_path: Option<String>,
    pub installer_jobs: bool,
    pub installer_why: Option<String>,
    pub restore_path: Option<String>,
    pub restore_enabled: bool,
    pub restore_why: Option<String>,
    pub gate: Option<String>,
    pub hold: Option<String>,
}

impl CheckResult {
    pub fn as_json(&self) -> Value {
        json!({
            "installer": {
                "path": self.installer_path,
                "jobs": self.installer_jobs,
                "why": self.installer_why,
            },
            "restore": {
                "path": self.restore_path,
                "enabled": self.restore_enabled,
                "why": self.restore_why,
            },
            "gate": self.gate,
            "hold": self.hold,
        })
    }
}

pub fn check_readiness() -> CheckResult {
    let (inst_path, inst_jobs, inst_why) = match find_tool("nfua-install") {
        None => (None, false, Some(NO_INSTALLER.to_string())),
        Some(p) => {
            let pstr = p.to_string_lossy().into_owned();
            let jobs = Command::new(&p)
                .arg("--help")
                .stdin(Stdio::null())
                .output()
                .map(|o| {
                    let s = format!(
                        "{}{}",
                        String::from_utf8_lossy(&o.stdout),
                        String::from_utf8_lossy(&o.stderr)
                    );
                    s.contains("--packages")
                })
                .unwrap_or(false);
            (
                Some(pstr),
                jobs,
                if jobs {
                    None
                } else {
                    Some(OLD_INSTALLER.to_string())
                },
            )
        }
    };

    let (rest_path, rest_en, rest_why) = match find_tool("nfua-restore") {
        None => (
            None,
            false,
            Some("Restore points are not available on this system yet (nfua-restore is not installed).".into()),
        ),
        Some(p) => {
            let pstr = p.to_string_lossy().into_owned();
            let en = Command::new(&p)
                .args(["--status", "--json"])
                .stdin(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
                .and_then(|v| v.get("enabled").and_then(Value::as_bool))
                .unwrap_or(false);
            (
                Some(pstr),
                en,
                if en {
                    None
                } else {
                    Some("System protection is switched off: no restore point can be made.".into())
                },
            )
        }
    };

    let hold = if !inst_jobs {
        Some(inst_why.clone().unwrap_or_else(|| NO_INSTALLER.into()))
    } else if !rest_en {
        Some(format!(
            "Driver changes wait for restore points: {}",
            rest_why.as_deref().unwrap_or("not available.")
        ))
    } else {
        None
    };

    CheckResult {
        installer_path: inst_path,
        installer_jobs: inst_jobs,
        installer_why: inst_why,
        restore_path: rest_path,
        restore_enabled: rest_en,
        restore_why: rest_why,
        gate: change_gate(),
        hold,
    }
}

fn data_dir() -> PathBuf {
    let base = env::var("XDG_DATA_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| paths::home_dir().join(".local/share"));
    base.join("nfua").join("devmgr")
}

fn log_driver_change(what: &str, result: &str, detail: &str) {
    let dir = data_dir();
    let _ = fs::create_dir_all(&dir);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let clean = detail.replace('\n', " ");
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("changes.log"))
    {
        let _ = writeln!(f, "{ts}\t{what}\t{result}\t{clean}");
    }
}

pub fn save_recovery_note(text: &str) -> Result<PathBuf, String> {
    let dir = data_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let main_path = dir.join("driver-recovery.txt");
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dated_path = dir.join(format!("driver-recovery-{ts}.txt"));
    for p in [&main_path, &dated_path] {
        let tmp = p.with_extension("txt.tmp");
        fs::write(&tmp, text).map_err(|e| e.to_string())?;
        fs::rename(&tmp, p).map_err(|e| e.to_string())?;
    }
    Ok(main_path)
}

/// Execute a planned driver switch or rollback (ONLY on user click, gated in automation sessions!).
pub fn execute_driver_plan(plan: &DriverPlan) -> Result<String, String> {
    if let Some(why) = change_gate() {
        return Err(why);
    }
    if let Some(ref r) = plan.refused {
        return Err(r.clone());
    }
    let note_path = save_recovery_note(&plan.recovery)
        .map_err(|e| format!("Could not save recovery note ({e}); nothing was changed."))?;
    let chk = check_readiness();
    let what = format!(
        "driver {}: {} -> {}",
        plan.device,
        plan.from.as_deref().unwrap_or("none"),
        plan.to
    );

    if let (true, true, Some(inst)) = (chk.installer_jobs, chk.restore_enabled, chk.installer_path.clone()) {
        let mut args: Vec<String> = vec!["--packages".into()];
        if !plan.install.is_empty() {
            args.push("--install".into());
            args.push(plan.install.join(","));
        }
        if !plan.remove.is_empty() {
            args.push("--remove".into());
            args.push(plan.remove.join(","));
            args.push("--accept-remove".into());
            args.push(plan.remove.join(","));
        }
        args.push("--reason".into());
        args.push(format!("Driver: {} -> {}", plan.from_label, plan.to_label));
        args.push("--from".into());
        args.push(APP.into());
        args.push("--restore-type".into());
        args.push("driver".into());
        args.push("--json-progress".into());
        let out = Command::new(inst)
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to start App Installer: {e}"))?;
        if out.status.success() {
            let msg = format!(
                "Driver switched to {}. Restart to use the new driver. Recovery note saved at {}.",
                plan.to_label,
                note_path.display()
            );
            log_driver_change(&what, "done", &msg);
            return Ok(msg);
        }
        let err_s = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let msg = if err_s.is_empty() {
            format!("App Installer exited with status {}.", out.status)
        } else {
            err_s
        };
        log_driver_change(&what, "failed", &msg);
        return Err(msg);
    }

    if let Some(hold) = chk.hold {
        log_driver_change(&what, "refused", &hold);
        return Err(hold);
    }

    Err("Driver change could not be started.".into())
}

/// Refresh fwupd metadata (ONLY on user click, gated in automation sessions!).
pub fn refresh_firmware_metadata() -> Result<String, String> {
    if let Some(why) = change_gate() {
        return Err(why);
    }
    let Some(exe) = find_tool("fwupdmgr") else {
        return Err("fwupdmgr is not installed.".into());
    };
    let out = Command::new(exe)
        .args(["refresh", "--force"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("fwupdmgr refresh failed: {e}"))?;
    if out.status.success() || out.status.code() == Some(2) {
        Ok("Firmware metadata refreshed.".into())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            "fwupdmgr refresh failed.".into()
        } else {
            err
        })
    }
}

/// Apply a planned firmware update via `fwupdmgr update` (ONLY on user click, gated!).
pub fn execute_firmware_plan(plan: &FirmwarePlan) -> Result<String, String> {
    if let Some(why) = change_gate() {
        return Err(why);
    }
    if let Some(ref r) = plan.refused {
        return Err(r.clone());
    }
    let Some(exe) = find_tool("fwupdmgr") else {
        return Err("fwupdmgr is not installed.".into());
    };
    let what = format!("firmware {}: {} -> {}", plan.device, plan.from, plan.to);
    let out = Command::new(exe)
        .args(["update", &plan.fw_id, "--assume-yes", "--no-reboot-check"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("fwupdmgr update failed: {e}"))?;
    if out.status.success() {
        let msg = if plan.restart {
            format!(
                "Firmware update staged for {} ({} -> {}). Restart to finish.",
                plan.device, plan.from, plan.to
            )
        } else {
            format!(
                "Firmware updated for {} ({} -> {}).",
                plan.device, plan.from, plan.to
            )
        };
        log_driver_change(&what, "done", &msg);
        Ok(msg)
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let msg = if err.is_empty() {
            format!("fwupdmgr update exited with status {}.", out.status)
        } else {
            err
        };
        log_driver_change(&what, "failed", &msg);
        Err(msg)
    }
}

// ---------------------------------------------------------------------------
// `--drivers` CLI Subcommand Suite
// ---------------------------------------------------------------------------

pub fn run_drivers_cli(rest_all: &[String]) -> i32 {
    let as_json = rest_all.iter().any(|a| a == "--json");
    let rest: Vec<&str> = rest_all
        .iter()
        .filter(|a| a.as_str() != "--json")
        .map(|s| s.as_str())
        .collect();

    let emit = |obj: &Value, lines: &[String]| {
        if as_json {
            println!(
                "{}",
                serde_json::to_string_pretty(obj).unwrap_or_else(|_| "{}".into())
            );
        } else {
            for l in lines {
                println!("{l}");
            }
        }
    };

    if rest.is_empty() {
        let st = collect_state();
        emit(&st.as_json(), &st.summary_lines());
        return 0;
    }

    match rest[0] {
        "--firmware" => {
            if rest.len() != 1 {
                eprintln!("nfua-devmgr: --drivers --firmware takes only --json");
                return 2;
            }
            let fw = collect_firmware();
            emit(&fw.as_json(), &fw.summary_lines());
            0
        }
        "--check" => {
            if rest.len() != 1 {
                eprintln!("nfua-devmgr: --drivers --check takes only --json");
                return 2;
            }
            let chk = check_readiness();
            let lines = vec![
                format!(
                    "App Installer: {}",
                    if chk.installer_jobs {
                        "ready"
                    } else {
                        chk.installer_why.as_deref().unwrap_or("unavailable")
                    }
                ),
                format!(
                    "Restore points: {}",
                    if chk.restore_enabled {
                        "ready"
                    } else {
                        chk.restore_why.as_deref().unwrap_or("unavailable")
                    }
                ),
                format!(
                    "Driver changes: {}",
                    chk.hold.as_deref().unwrap_or("can be made")
                ),
                format!(
                    "This session: {}",
                    chk.gate.as_deref().unwrap_or("may ask for changes")
                ),
            ];
            emit(&chk.as_json(), &lines);
            0
        }
        "--plan" => {
            if rest.len() < 2 {
                eprintln!(
                    "nfua-devmgr: --drivers --plan PACKAGE|rollback [--device ID] [--json]"
                );
                return 2;
            }
            let target = rest[1];
            let mut dev_override: Option<String> = None;
            let mut i = 2;
            while i < rest.len() {
                if rest[i] == "--device" {
                    if i + 1 >= rest.len() {
                        eprintln!("nfua-devmgr: --device needs a device id");
                        return 2;
                    }
                    let d = rest[i + 1];
                    dev_override = Some(d.strip_prefix("/sys").unwrap_or(d).to_string());
                    i += 2;
                } else {
                    eprintln!("nfua-devmgr: unknown --plan option {}", rest[i]);
                    return 2;
                }
            }
            let st = collect_state();
            let dev_id = dev_override.or_else(|| st.display_device().map(|d| d.id.clone()));
            let Some(dev_id) = dev_id else {
                eprintln!(
                    "nfua-devmgr: no display adapter with a driver list; name one with --device"
                );
                return 1;
            };
            let plan = if target == "rollback" {
                plan_rollback(&st, &dev_id)
            } else {
                plan_switch(&st, &dev_id, target)
            };
            let mut lines = vec![format!(
                "{}: {} -> {}",
                plan.device, plan.from_label, plan.to_label
            )];
            if let Some(ref r) = plan.refused {
                lines.push(format!("Refused: {r}"));
            }
            lines.push(format!(
                "Install: {}",
                if plan.install.is_empty() {
                    "-".into()
                } else {
                    plan.install.join(", ")
                }
            ));
            lines.push(format!(
                "Remove: {}",
                if plan.remove.is_empty() {
                    "-".into()
                } else {
                    plan.remove.join(", ")
                }
            ));
            lines.extend(plan.system_actions.clone());
            for r in &plan.red {
                lines.push(format!("! {r}"));
            }
            if !plan.recovery.is_empty() {
                lines.push(String::new());
                lines.push(plan.recovery.clone());
            }
            emit(&plan.as_json(), &lines);
            if plan.refused.is_some() { 1 } else { 0 }
        }
        "--plan-firmware" => {
            if rest.len() != 2 {
                eprintln!("nfua-devmgr: --drivers --plan-firmware FWUPD-ID [--json]");
                return 2;
            }
            let fw = collect_firmware();
            let plan = plan_firmware(&fw, rest[1]);
            let mut lines = vec![format!("{}: {} -> {}", plan.device, plan.from, plan.to)];
            if let Some(ref r) = plan.refused {
                lines.push(format!("Refused: {r}"));
            }
            for r in &plan.red {
                lines.push(format!("! {r}"));
            }
            emit(&plan.as_json(), &lines);
            if plan.refused.is_some() { 1 } else { 0 }
        }
        _ => {
            eprintln!(
                "nfua-devmgr: --drivers takes --firmware, --check, --plan PACKAGE|rollback or --plan-firmware ID"
            );
            2
        }
    }
}
