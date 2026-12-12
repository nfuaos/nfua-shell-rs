//! System Information data model: 39 categories, readers, text/JSON export (1:1 with `nfua-msinfo/info.py`).
//!
//! Strictly read-only: `/proc`, `/sys`, `/etc`, udev database via `hw::Scan`, and read-only
//! commands (`xfce4-session`, `xrandr`, `pactl`, `ip`, `lsblk`, `lpstat`, `systemctl`, `coredumpctl`).
//! Stand-in test root supported via `$NFUA_MSINFO_ROOT` and `$NFUA_MSINFO_ENV_FILE`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::ffi::CStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::Serialize;

use crate::hw::{self, Device, Scan};
use crate::secrets::{self, NEEDS_ROOT, NOT_AVAILABLE};

// ------------------------------------------------------------------ CPU flags & psABI x86-64 levels

const X86_LEVEL_1: &[&str] = &["lm", "cmov", "cx8", "fpu", "fxsr", "mmx", "sse", "sse2"];
const X86_LEVEL_2: &[&str] = &["cx16", "lahf_lm", "popcnt", "pni", "sse4_1", "sse4_2", "ssse3"];
const X86_LEVEL_3: &[&str] = &[
    "avx", "avx2", "bmi1", "bmi2", "f16c", "fma", "abm", "movbe", "xsave",
];
const X86_LEVEL_4: &[&str] = &["avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl"];

const CPU_FEATURES: &[(&str, &str)] = &[
    ("mmx", "MMX"),
    ("sse", "SSE"),
    ("sse2", "SSE2"),
    ("pni", "SSE3"),
    ("ssse3", "SSSE3"),
    ("sse4_1", "SSE4.1"),
    ("sse4_2", "SSE4.2"),
    ("popcnt", "POPCNT"),
    ("aes", "AES-NI"),
    ("pclmulqdq", "CLMUL"),
    ("avx", "AVX"),
    ("f16c", "F16C"),
    ("fma", "FMA3"),
    ("bmi1", "BMI1"),
    ("bmi2", "BMI2"),
    ("movbe", "MOVBE"),
    ("avx2", "AVX2"),
    ("sha_ni", "SHA"),
    ("avx_vnni", "AVX-VNNI"),
    ("avx512f", "AVX-512"),
];

const AVX512_PARTS: &[(&str, &str)] = &[
    ("avx512f", "F"),
    ("avx512cd", "CD"),
    ("avx512bw", "BW"),
    ("avx512dq", "DQ"),
    ("avx512vl", "VL"),
    ("avx512ifma", "IFMA"),
    ("avx512vbmi", "VBMI"),
    ("avx512_vnni", "VNNI"),
    ("avx512_bf16", "BF16"),
    ("avx512_fp16", "FP16"),
];

const CPU_NEEDED: &[(&str, &str)] = &[
    ("sse4_2", "SSE4.2"),
    ("avx", "AVX"),
    ("avx2", "AVX2"),
    ("fma", "FMA3"),
    ("avx512f", "AVX-512"),
];

/// Intersection of `flags` across all processor blocks in `/proc/cpuinfo`, or `None` if absent.
pub fn parse_cpu_flags(text: &str) -> Option<BTreeSet<String>> {
    let mut sets: Vec<BTreeSet<String>> = Vec::new();
    for blk in text.split("\n\n") {
        for line in blk.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim() == "flags" {
                    sets.push(v.split_whitespace().map(ToString::to_string).collect());
                    break;
                }
            }
        }
    }
    let mut iter = sets.into_iter();
    let mut acc = iter.next()?;
    for s in iter {
        acc.retain(|f| s.contains(f));
    }
    Some(acc)
}

/// Highest x86-64 psABI level (1..=4) met by `flags`, or `0` when baseline isn't met.
pub fn x86_level(flags: &BTreeSet<String>) -> u8 {
    if flags.is_empty() {
        return 0;
    }
    let mut n = 0u8;
    for (lvl, req) in [
        (1u8, X86_LEVEL_1),
        (2u8, X86_LEVEL_2),
        (3u8, X86_LEVEL_3),
        (4u8, X86_LEVEL_4),
    ] {
        if !req.iter().all(|f| flags.contains(*f)) {
            break;
        }
        n = lvl;
    }
    n
}

/// Return `(present, missing, level)` rows for System Summary.
pub fn cpu_features(flags: Option<&BTreeSet<String>>) -> (String, String, String) {
    let Some(flags) = flags else {
        return (
            NOT_AVAILABLE.to_string(),
            NOT_AVAILABLE.to_string(),
            NOT_AVAILABLE.to_string(),
        );
    };
    let mut have = Vec::new();
    for &(f, name) in CPU_FEATURES {
        if flags.contains(f) {
            if f == "avx512f" {
                let parts: Vec<&str> = AVX512_PARTS
                    .iter()
                    .filter(|(k, _)| flags.contains(*k))
                    .map(|(_, p)| *p)
                    .collect();
                have.push(format!("{name} ({})", parts.join(", ")));
            } else {
                have.push(name.to_string());
            }
        }
    }
    let missing: Vec<&str> = CPU_NEEDED
        .iter()
        .filter(|(f, _)| !flags.contains(*f))
        .map(|(_, n)| *n)
        .collect();
    let lv = x86_level(flags);
    let level = if lv == 0 {
        NOT_AVAILABLE.to_string()
    } else {
        let mut s = if lv > 1 {
            format!("x86-64-v{lv}")
        } else {
            "x86-64 (baseline)".to_string()
        };
        if lv < 3 {
            s.push_str(": programs built for x86-64-v3 (AVX2) or newer will not start");
        }
        s
    };
    (
        if have.is_empty() {
            "None".to_string()
        } else {
            have.join(", ")
        },
        if missing.is_empty() {
            "None".to_string()
        } else {
            missing.join(", ")
        },
        level,
    )
}

// ------------------------------------------------------------------ Source

pub struct Src {
    pub root: PathBuf,
    pub fake: bool,
    hw: Option<Scan>,
    parts: Option<Vec<String>>,
    env_cache: Option<BTreeMap<String, String>>,
}

impl Src {
    pub fn new(root_override: Option<&Path>) -> Self {
        let root_str = root_override
            .map(|p| p.to_path_buf())
            .or_else(|| {
                env::var_os("NFUA_MSINFO_ROOT")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| PathBuf::from("/"));
        let root = fs::canonicalize(&root_str).unwrap_or(root_str);
        let fake = root != Path::new("/");
        Self {
            root,
            fake,
            hw: None,
            parts: None,
            env_cache: None,
        }
    }

    pub fn path(&self, p: &str) -> PathBuf {
        self.root.join(p.trim_start_matches('/'))
    }

    pub fn read(&self, p: &str, limit: usize) -> Option<String> {
        let mut data = fs::read(self.path(p)).ok()?;
        if data.len() > limit {
            data.truncate(limit);
        }
        Some(String::from_utf8_lossy(&data).into_owned())
    }

    pub fn line(&self, p: &str) -> String {
        self.read(p, 4096)
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    }

    pub fn listdir(&self, p: &str) -> Vec<String> {
        let Ok(rd) = fs::read_dir(self.path(p)) else {
            return Vec::new();
        };
        let mut out: Vec<String> = rd
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        out.sort();
        out
    }

    pub fn readlink(&self, p: &str) -> String {
        fs::read_link(self.path(p))
            .ok()
            .map(|pb| pb.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn cmd(&self, name: &str, argv: &[&str]) -> String {
        if self.fake {
            return self.read(&format!("/cmd/{name}.txt"), 4 << 20).unwrap_or_default();
        }
        let Some((prog, args)) = argv.split_first() else {
            return String::new();
        };
        Command::new(prog)
            .args(args)
            .env("LC_ALL", "C")
            .env("SYSTEMD_COLORS", "0")
            .env("SYSTEMD_PAGER", "")
            .stdin(Stdio::null())
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    pub fn environ(&mut self) -> BTreeMap<String, String> {
        if let Some(ref e) = self.env_cache {
            return e.clone();
        }
        let map = if let Ok(f) = env::var("NFUA_MSINFO_ENV_FILE") {
            let mut out = BTreeMap::new();
            if !f.is_empty() {
                if let Ok(text) = fs::read_to_string(&f) {
                    for ln in text.lines() {
                        if let Some((k, v)) = ln.split_once('=') {
                            out.insert(k.to_string(), v.to_string());
                        }
                    }
                }
            }
            out
        } else {
            env::vars().collect()
        };
        self.env_cache = Some(map.clone());
        map
    }

    pub fn parts(&mut self) -> Vec<String> {
        if let Some(ref p) = self.parts {
            return p.clone();
        }
        let env_map = self.environ();
        let p = secrets::hidden_parts(&env_map);
        self.parts = Some(p.clone());
        p
    }

    pub fn hw(&mut self) -> &Scan {
        if self.hw.is_none() {
            self.hw = Some(Scan::run(&self.root, self.fake));
        }
        self.hw.as_ref().unwrap()
    }
}

// ------------------------------------------------------------------ Helpers

fn kv(text: &str, sep: char) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for ln in text.lines() {
        if let Some((k, v)) = ln.split_once(sep) {
            out.entry(k.trim().to_string())
                .or_insert_with(|| v.trim().to_string());
        }
    }
    out
}

pub fn size_text(n_bytes: Option<u64>) -> String {
    let Some(n) = n_bytes else {
        return NOT_AVAILABLE.to_string();
    };
    let mut f = n as f64;
    for unit in ["bytes", "KB", "MB", "GB", "TB"] {
        if f < 1024.0 || unit == "TB" {
            return if unit == "bytes" {
                format!("{n} bytes")
            } else {
                format!("{f:.2} {unit}")
            };
        }
        f /= 1024.0;
    }
    format!("{n} bytes")
}

fn unq(v: Option<&String>) -> String {
    v.map(|s| s.trim().trim_matches('"').to_string())
        .unwrap_or_default()
}

fn capitalize_first(s: &str) -> String {
    let mut chs = s.chars();
    match chs.next() {
        None => String::new(),
        Some(first) => {
            let mut out = first.to_uppercase().to_string();
            out.push_str(&chs.as_str().to_lowercase());
            out
        }
    }
}

fn format_os_manufacturer(id: &str) -> String {
    if id.is_empty() {
        NOT_AVAILABLE.to_string()
    } else if id.eq_ignore_ascii_case("nfuaos")
        || id.eq_ignore_ascii_case("nfua-os")
        || id.eq_ignore_ascii_case("nfua")
    {
        "NFUA OS".to_string()
    } else {
        capitalize_first(id)
    }
}

fn uname_fields() -> (String, String, String) {
    // (nodename, release, machine)
    unsafe {
        let mut u: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut u) == 0 {
            let node = CStr::from_ptr(u.nodename.as_ptr()).to_string_lossy().into_owned();
            let rel = CStr::from_ptr(u.release.as_ptr()).to_string_lossy().into_owned();
            let mach = CStr::from_ptr(u.machine.as_ptr()).to_string_lossy().into_owned();
            return (node, rel, mach);
        }
    }
    ("localhost".into(), "0.0.0".into(), "x86_64".into())
}

fn uid_name(uid: u32) -> String {
    unsafe {
        let pw = libc::getpwuid(uid);
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            return CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned();
        }
    }
    uid.to_string()
}

fn current_user_home() -> String {
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            return CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
        }
    }
    env::var("HOME").unwrap_or_else(|_| "/home/user".to_string())
}

fn format_local_datetime(epoch_secs: i64) -> String {
    unsafe {
        let t = epoch_secs as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if !libc::localtime_r(&t, &mut tm).is_null() {
            return format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            );
        }
    }
    String::new()
}

fn now_local_datetime() -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        format_local_datetime(t as i64)
    }
}

// ------------------------------------------------------------------ Category tree

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PageId {
    SystemSummary,
    HardwareResources,
    ConflictsSharing,
    Dma,
    ForcedHardware,
    Io,
    Irqs,
    Memory,
    Components,
    Multimedia,
    AudioCodecs,
    SoundDevice,
    Display,
    Infrared,
    Input,
    Keyboard,
    PointingDevice,
    Network,
    NetAdapter,
    NetProtocol,
    Ports,
    PortsSerial,
    Storage,
    StorageDrives,
    StorageDisks,
    Printing,
    ProblemDevices,
    Usb,
    SoftwareEnvironment,
    SystemDrivers,
    EnvironmentVariables,
    PrintJobs,
    NetworkConnections,
    RunningTasks,
    LoadedModules,
    Services,
    ProgramGroups,
    StartupPrograms,
    ErrorReporting,
}

#[derive(Debug, Clone)]
pub struct PageDef {
    pub id: PageId,
    pub name: &'static str,
    pub columns: &'static [&'static str],
    pub note: &'static str,
    pub children: Vec<PageDef>,
}

const IV: &[&str] = &["Item", "Value"];
const EVENT_NOTE: &str = "Recent crashes (core dumps of the last 30 days); details in Event Viewer.";

fn p_leaf(id: PageId, name: &'static str, columns: &'static [&'static str], note: &'static str) -> PageDef {
    PageDef {
        id,
        name,
        columns,
        note,
        children: Vec::new(),
    }
}

fn p_branch(
    id: PageId,
    name: &'static str,
    columns: &'static [&'static str],
    note: &'static str,
    children: Vec<PageDef>,
) -> PageDef {
    PageDef {
        id,
        name,
        columns,
        note,
        children,
    }
}

pub fn tree() -> Vec<PageDef> {
    vec![p_branch(
        PageId::SystemSummary,
        "System Summary",
        IV,
        "",
        vec![
            p_branch(
                PageId::HardwareResources,
                "Hardware Resources",
                &[],
                "",
                vec![
                    p_leaf(
                        PageId::ConflictsSharing,
                        "Conflicts/Sharing",
                        &["Resource", "Device"],
                        "Interrupt lines shared by more than one device.",
                    ),
                    p_leaf(PageId::Dma, "DMA", &["Resource", "Device", "Status"], ""),
                    p_leaf(
                        PageId::ForcedHardware,
                        "Forced Hardware",
                        &["Device", "PNP Device ID"],
                        "Linux assigns resources itself: nothing is forced.",
                    ),
                    p_leaf(PageId::Io, "I/O", &["Resource", "Device", "Status"], ""),
                    p_leaf(PageId::Irqs, "IRQs", &["Resource", "Device", "Status"], ""),
                    p_leaf(
                        PageId::Memory,
                        "Memory",
                        &["Resource", "Device", "Status"],
                        "The kernel shows memory addresses only to root.",
                    ),
                ],
            ),
            p_branch(
                PageId::Components,
                "Components",
                &[],
                "",
                vec![
                    p_branch(
                        PageId::Multimedia,
                        "Multimedia",
                        &[],
                        "",
                        vec![
                            p_leaf(
                                PageId::AudioCodecs,
                                "Audio Codecs",
                                &["Codec", "Vendor ID", "Location", "Status"],
                                "",
                            ),
                            p_leaf(
                                PageId::SoundDevice,
                                "Sound Device",
                                &["Name", "Device", "Status"],
                                "",
                            ),
                        ],
                    ),
                    p_leaf(PageId::Display, "Display", IV, ""),
                    p_leaf(PageId::Infrared, "Infrared", IV, ""),
                    p_branch(
                        PageId::Input,
                        "Input",
                        &[],
                        "",
                        vec![
                            p_leaf(PageId::Keyboard, "Keyboard", IV, ""),
                            p_leaf(PageId::PointingDevice, "Pointing Device", IV, ""),
                        ],
                    ),
                    p_branch(
                        PageId::Network,
                        "Network",
                        &[],
                        "",
                        vec![
                            p_leaf(PageId::NetAdapter, "Adapter", IV, ""),
                            p_leaf(PageId::NetProtocol, "Protocol", &["Name", "Sockets"], ""),
                        ],
                    ),
                    p_branch(
                        PageId::Ports,
                        "Ports",
                        &[],
                        "",
                        vec![p_leaf(PageId::PortsSerial, "Serial", IV, "")],
                    ),
                    p_branch(
                        PageId::Storage,
                        "Storage",
                        &[],
                        "",
                        vec![
                            p_leaf(PageId::StorageDrives, "Drives", IV, ""),
                            p_leaf(PageId::StorageDisks, "Disks", IV, ""),
                        ],
                    ),
                    p_leaf(PageId::Printing, "Printing", &["Name", "Port Name", "Status"], ""),
                    p_leaf(
                        PageId::ProblemDevices,
                        "Problem Devices",
                        &["Device", "PNP Device ID", "Error Code"],
                        "The devices Device Manager marks with a yellow sign.",
                    ),
                    p_leaf(PageId::Usb, "USB", &["Device", "PNP Device ID"], ""),
                ],
            ),
            p_branch(
                PageId::SoftwareEnvironment,
                "Software Environment",
                &[],
                "",
                vec![
                    p_leaf(
                        PageId::SystemDrivers,
                        "System Drivers",
                        &["Name", "Size", "State", "Used By", "Type", "Status"],
                        "",
                    ),
                    p_leaf(
                        PageId::EnvironmentVariables,
                        "Environment Variables",
                        &["Variable", "Value", "User Name"],
                        "Values that look like secrets are hidden.",
                    ),
                    p_leaf(
                        PageId::PrintJobs,
                        "Print Jobs",
                        &["Document", "Owner", "Size", "Submitted"],
                        "",
                    ),
                    p_leaf(
                        PageId::NetworkConnections,
                        "Network Connections",
                        &["Protocol", "Local Address", "Remote Address", "State"],
                        "",
                    ),
                    p_leaf(
                        PageId::RunningTasks,
                        "Running Tasks",
                        &[
                            "Name",
                            "Path",
                            "Process ID",
                            "Priority",
                            "Memory",
                            "Threads",
                            "User",
                            "Start Time",
                        ],
                        "Right-click a task to see its loaded modules.",
                    ),
                    p_leaf(
                        PageId::LoadedModules,
                        "Loaded Modules",
                        &["Name", "Path", "Size"],
                        "Choose a task in Running Tasks and use Show loaded modules.",
                    ),
                    p_leaf(
                        PageId::Services,
                        "Services",
                        &[
                            "Display Name",
                            "Name",
                            "State",
                            "Status",
                            "Start Mode",
                            "Service Type",
                        ],
                        "",
                    ),
                    p_leaf(
                        PageId::ProgramGroups,
                        "Program Groups",
                        &["Group Name", "Count", "Programs"],
                        "",
                    ),
                    p_leaf(
                        PageId::StartupPrograms,
                        "Startup Programs",
                        &["Program", "Command", "User Name", "Location"],
                        "Change these in NFUA Startup.",
                    ),
                    p_leaf(
                        PageId::ErrorReporting,
                        "Error Reporting",
                        &["Time", "Type", "Program", "Details"],
                        EVENT_NOTE,
                    ),
                ],
            ),
        ],
    )]
}

#[derive(Debug, Clone)]
pub struct FlatPage {
    pub path: Vec<&'static str>,
    pub id: PageId,
    pub name: &'static str,
    pub columns: &'static [&'static str],
    pub note: &'static str,
    pub depth: usize,
    pub has_children: bool,
    pub parent_id: Option<PageId>,
}

pub fn walk_tree(pages: &[PageDef]) -> Vec<FlatPage> {
    fn rec(
        pages: &[PageDef],
        prefix: &mut Vec<&'static str>,
        parent: Option<PageId>,
        out: &mut Vec<FlatPage>,
    ) {
        for pg in pages {
            prefix.push(pg.name);
            out.push(FlatPage {
                path: prefix.clone(),
                id: pg.id,
                name: pg.name,
                columns: pg.columns,
                note: pg.note,
                depth: prefix.len() - 1,
                has_children: !pg.children.is_empty(),
                parent_id: parent,
            });
            rec(&pg.children, prefix, Some(pg.id), out);
            prefix.pop();
        }
    }
    let mut out = Vec::with_capacity(40);
    let mut prefix = Vec::new();
    rec(pages, &mut prefix, None, &mut out);
    out
}

pub fn find_page_by_name(name: &str) -> Option<FlatPage> {
    let low = name.trim().to_ascii_lowercase();
    if low.is_empty() {
        return None;
    }
    walk_tree(&tree())
        .into_iter()
        .find(|fp| fp.name.to_ascii_lowercase() == low || fp.path.join(" > ").to_ascii_lowercase() == low)
}

// ------------------------------------------------------------------ System Summary

fn chassis_role(code: &str) -> &'static str {
    match code {
        "3" | "4" | "6" | "7" | "13" | "35" | "36" => "Desktop",
        "8" | "9" | "10" | "14" | "31" => "Mobile",
        "17" | "23" => "Enterprise Server",
        "30" => "Slate",
        _ => NOT_AVAILABLE,
    }
}

fn dmi(s: &Src, name: &str) -> String {
    let v = s.line(&format!("/sys/class/dmi/id/{name}"));
    let low = v.to_ascii_lowercase();
    if v.is_empty()
        || matches!(
            low.as_str(),
            "to be filled by o.e.m."
                | "default string"
                | "system product name"
                | "system manufacturer"
                | "not specified"
        )
    {
        NOT_AVAILABLE.to_string()
    } else {
        v
    }
}

fn secure_boot(s: &Src) -> String {
    let d = "/sys/firmware/efi/efivars";
    for n in s.listdir(d) {
        if n.starts_with("SecureBoot-") {
            return match fs::read(s.path(&format!("{d}/{n}"))) {
                Ok(b) => {
                    if b.last().copied() == Some(1) {
                        "On".to_string()
                    } else {
                        "Off".to_string()
                    }
                }
                Err(_) => NOT_AVAILABLE.to_string(),
            };
        }
    }
    if s.listdir("/sys/firmware/efi").is_empty() {
        "Unsupported".to_string()
    } else {
        NOT_AVAILABLE.to_string()
    }
}

fn root_device(s: &Src) -> String {
    if let Some(mounts) = s.read("/proc/mounts", 1 << 20) {
        for ln in mounts.lines() {
            let p: Vec<&str> = ln.split_whitespace().collect();
            if p.len() > 2 && p[1] == "/" {
                return p[0].to_string();
            }
        }
    }
    NOT_AVAILABLE.to_string()
}

fn timezone(s: &Src) -> String {
    let tz = s.line("/etc/timezone");
    if !tz.is_empty() {
        return tz;
    }
    let link = s.readlink("/etc/localtime");
    if let Some((_, rest)) = link.split_once("zoneinfo/") {
        return rest.to_string();
    }
    NOT_AVAILABLE.to_string()
}

fn meminfo(s: &Src) -> HashMap<String, u64> {
    let mut out = HashMap::new();
    let text = s.read("/proc/meminfo", 1 << 20).unwrap_or_default();
    for (k, v) in kv(&text, ':') {
        if let Some(first) = v.split_whitespace().next() {
            if let Ok(kb) = first.parse::<u64>() {
                out.insert(k, kb * 1024);
            }
        }
    }
    out
}

fn extract_xfce_version(line: &str) -> Option<String> {
    if let Some(pos) = line.find("Xfce ") {
        let rest = &line[pos + 5..];
        let ver: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        if !ver.is_empty() {
            return Some(ver);
        }
    }
    None
}

fn summary(s: &mut Src) -> Vec<Vec<String>> {
    let osr_text = s
        .read("/etc/os-release", 65536)
        .or_else(|| s.read("/usr/lib/os-release", 65536))
        .unwrap_or_default();
    let osr = kv(&osr_text, '=');
    let env_map = s.environ();
    let mem = meminfo(s);

    let (u_node, u_rel, u_mach) = uname_fields();
    let kernel = if s.fake {
        let k = s.line("/proc/sys/kernel/osrelease");
        if k.is_empty() {
            u_rel
        } else {
            k
        }
    } else {
        u_rel
    };
    let arch = if s.fake {
        let a = s.line("/proc/sys/kernel/arch");
        if a.is_empty() {
            "x86_64".to_string()
        } else {
            a
        }
    } else {
        u_mach
    };
    let host = if s.fake {
        s.line("/etc/hostname")
    } else {
        u_node.split('.').next().unwrap_or(&u_node).to_string()
    };

    let mut desktop = env_map
        .get("XDG_CURRENT_DESKTOP")
        .filter(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| NOT_AVAILABLE.to_string());
    let session = env_map.get("XDG_SESSION_TYPE").cloned().unwrap_or_default();
    let xv = s
        .cmd("xfce-version", &["xfce4-session", "--version"])
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    if let Some(ver) = extract_xfce_version(&xv) {
        if desktop.eq_ignore_ascii_case("XFCE") {
            desktop = format!("Xfce {ver}");
        }
    }
    if !session.is_empty() {
        let sess_label = if session == "x11" {
            "X11".to_string()
        } else {
            capitalize_first(&session)
        };
        desktop = format!("{desktop} on {sess_label}");
    }

    // CPU summary
    let cpuinfo = s.read("/proc/cpuinfo", 4 << 20).unwrap_or_default();
    let first_blk = cpuinfo.split("\n\n").next().unwrap_or("");
    let first = kv(first_blk, ':');
    let cpu_name = first
        .get("model name")
        .cloned()
        .unwrap_or_else(|| NOT_AVAILABLE.to_string());
    let online = s.line("/sys/devices/system/cpu/online");
    let mut logical: u32 = 0;
    for part in online.split(',') {
        let p = part.trim();
        if let Some((a, b)) = p.split_once('-') {
            if let (Ok(ai), Ok(bi)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
                logical += bi.saturating_sub(ai) + 1;
            }
        } else if p.parse::<u32>().is_ok() {
            logical += 1;
        }
    }
    let mut core_set: BTreeSet<(String, String)> = BTreeSet::new();
    for blk in cpuinfo.split("\n\n") {
        let d = kv(blk, ':');
        if let Some(cid) = d.get("core id") {
            let pid = d.get("physical id").cloned().unwrap_or_else(|| "0".to_string());
            core_set.insert((pid, cid.clone()));
        }
    }
    let cores = if !core_set.is_empty() {
        core_set.len() as u32
    } else {
        logical
    };
    let mut mhz: Option<u32> = first
        .get("cpu MHz")
        .and_then(|v| v.parse::<f64>().ok())
        .map(|f| f.round() as u32);
    let mx = s.line("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq");
    if let Ok(khz) = mx.parse::<u32>() {
        mhz = Some(khz / 1000);
    }
    let first_flags: Vec<&str> = first
        .get("flags")
        .map(|f| f.split_whitespace().collect())
        .unwrap_or_default();
    let virt = first_flags.contains(&"vmx") || first_flags.contains(&"svm");
    let hypervisor = first_flags.contains(&"hypervisor");
    let common_flags = parse_cpu_flags(&cpuinfo);
    let (feats, missing, level) = cpu_features(common_flags.as_ref());

    let mut proc_str = cpu_name;
    if let Some(m) = mhz {
        if m > 0 {
            proc_str.push_str(&format!(", {m} Mhz"));
        }
    }
    if cores > 0 {
        proc_str.push_str(&format!(", {cores} Core(s)"));
    }
    if logical > 0 {
        proc_str.push_str(&format!(", {logical} Logical Processor(s)"));
    }

    let smt_raw = s.line("/sys/devices/system/cpu/smt/control");
    let smt = match smt_raw.as_str() {
        "" => NOT_AVAILABLE.to_string(),
        "off" => "Off".to_string(),
        "on" => "On".to_string(),
        "forceoff" => "Off (forced)".to_string(),
        "notsupported" => "Not available (off in firmware)".to_string(),
        other => other.to_string(),
    };

    let total = mem.get("MemTotal").copied();
    let installed = total.map(|t| {
        let two_gb: u64 = 2u64 << 30;
        let even_gb = 2 * t.div_ceil(two_gb);
        format!("{even_gb} GB")
    });
    let swaps: Vec<String> = s
        .read("/proc/swaps", 65536)
        .unwrap_or_default()
        .lines()
        .skip(1)
        .filter_map(|ln| ln.split_whitespace().next().map(ToString::to_string))
        .collect();
    let user = uid_name(unsafe { libc::getuid() });
    let bios_date = s.line("/sys/class/dmi/id/bios_date");
    let bios_date_str = if bios_date.is_empty() {
        NOT_AVAILABLE.to_string()
    } else {
        hw::dmi_date(&bios_date)
    };
    let os_ver = {
        let v = unq(osr.get("VERSION"));
        if v.is_empty() {
            unq(osr.get("VERSION_ID"))
        } else {
            v
        }
    };
    let os_pretty = {
        let v = unq(osr.get("PRETTY_NAME"));
        if v.is_empty() {
            NOT_AVAILABLE.to_string()
        } else {
            v
        }
    };
    let os_other = {
        let n = unq(osr.get("NAME"));
        if n.is_empty() {
            NOT_AVAILABLE.to_string()
        } else {
            format!("{n} GNU/Linux")
        }
    };
    let os_mfr = format_os_manufacturer(&unq(osr.get("ID")));
    let total_virt = total.unwrap_or(0) + mem.get("SwapTotal").copied().unwrap_or(0);
    let avail_virt =
        mem.get("MemAvailable").copied().unwrap_or(0) + mem.get("SwapFree").copied().unwrap_or(0);
    let cmdline = s
        .read("/proc/cmdline", 65536)
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| NOT_AVAILABLE.to_string());

    let pairs: Vec<(&str, String)> = vec![
        ("OS Name", os_pretty),
        ("Version", format!("{os_ver} (kernel {kernel})")),
        ("Other OS Description", os_other),
        ("Desktop", desktop),
        ("OS Manufacturer", os_mfr),
        (
            "System Name",
            if host.is_empty() {
                NOT_AVAILABLE.to_string()
            } else {
                host
            },
        ),
        ("System Manufacturer", dmi(s, "sys_vendor")),
        ("System Model", dmi(s, "product_name")),
        (
            "System Type",
            if arch == "x86_64" {
                "x64-based PC".to_string()
            } else {
                arch
            },
        ),
        ("System SKU", dmi(s, "product_sku")),
        ("Processor", proc_str),
        ("Processor Features", feats),
        ("Processor Features Missing", missing),
        ("x86-64 Level", level),
        ("Simultaneous multithreading", smt),
        (
            "BIOS Version/Date",
            format!(
                "{} {}, {}",
                dmi(s, "bios_vendor"),
                dmi(s, "bios_version"),
                bios_date_str
            ),
        ),
        (
            "BIOS Mode",
            if s.listdir("/sys/firmware/efi").is_empty() {
                "Legacy".to_string()
            } else {
                "UEFI".to_string()
            },
        ),
        ("BaseBoard Manufacturer", dmi(s, "board_vendor")),
        ("BaseBoard Product", dmi(s, "board_name")),
        ("BaseBoard Version", dmi(s, "board_version")),
        (
            "Platform Role",
            chassis_role(&s.line("/sys/class/dmi/id/chassis_type")).to_string(),
        ),
        ("Secure Boot State", secure_boot(s)),
        ("Boot Device", root_device(s)),
        (
            "Locale",
            env_map
                .get("LANG")
                .filter(|v| !v.is_empty())
                .cloned()
                .unwrap_or_else(|| NOT_AVAILABLE.to_string()),
        ),
        ("Time Zone", timezone(s)),
        ("User Name", user),
        (
            "Installed Physical Memory (RAM)",
            installed.unwrap_or_else(|| NOT_AVAILABLE.to_string()),
        ),
        ("Total Physical Memory", size_text(total)),
        (
            "Available Physical Memory",
            size_text(mem.get("MemAvailable").copied()),
        ),
        ("Total Virtual Memory", size_text(Some(total_virt))),
        ("Available Virtual Memory", size_text(Some(avail_virt))),
        (
            "Page File Space",
            size_text(mem.get("SwapTotal").copied()),
        ),
        (
            "Page File",
            if swaps.is_empty() {
                "None".to_string()
            } else {
                swaps.join(", ")
            },
        ),
        ("Kernel Command Line", cmdline),
        (
            "Virtualization Enabled in Firmware",
            if virt { "Yes" } else { "No" }.to_string(),
        ),
        (
            "Hypervisor",
            if hypervisor {
                "A hypervisor has been detected"
            } else {
                "None detected"
            }
            .to_string(),
        ),
    ];
    pairs
        .into_iter()
        .map(|(k, v)| vec![k.to_string(), v])
        .collect()
}

// ------------------------------------------------------------------ Hardware Resources

fn interrupts(s: &Src) -> Vec<(u32, Vec<String>)> {
    let text = s.read("/proc/interrupts", 2 << 20).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let ncpu = lines
        .first()
        .map(|l| l.split_whitespace().count())
        .unwrap_or(0);
    let mut out = Vec::new();
    for ln in lines.iter().skip(1) {
        let p: Vec<&str> = ln.split_whitespace().collect();
        let Some(first) = p.first() else {
            continue;
        };
        let Ok(num) = first.trim_end_matches(':').parse::<u32>() else {
            continue;
        };
        if p.len() <= 1 + ncpu {
            out.push((num, Vec::new()));
            continue;
        }
        let rest = &p[1 + ncpu..];
        let cut = rest
            .iter()
            .position(|x| {
                let low = x.to_ascii_lowercase();
                low.ends_with("edge") || low.ends_with("level") || low.ends_with("fasteoi")
            })
            .unwrap_or(1);
        let names = if cut + 1 < rest.len() {
            rest[cut + 1..].join(" ")
        } else {
            String::new()
        };
        let devs: Vec<String> = names
            .split(',')
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(ToString::to_string)
            .collect();
        out.push((num, devs));
    }
    out
}

fn irqs(s: &Src) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for (n, devs) in interrupts(s) {
        if devs.is_empty() {
            rows.push(vec![
                format!("IRQ {n}"),
                "(no name)".to_string(),
                "OK".to_string(),
            ]);
        } else {
            for d in devs {
                rows.push(vec![format!("IRQ {n}"), d, "OK".to_string()]);
            }
        }
    }
    rows
}

fn sharing(s: &Src) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for (n, devs) in interrupts(s) {
        if devs.len() > 1 {
            rows.push(vec![format!("IRQ {n}"), devs.join(" | ")]);
        }
    }
    rows
}

fn parse_ranges(text: &str) -> Vec<(String, String, usize)> {
    let mut out = Vec::new();
    for ln in text.lines() {
        if let Some((rng, name)) = ln.split_once(':') {
            let trimmed = rng.trim_start();
            let depth = (rng.len() - trimmed.len()) / 2;
            out.push((trimmed.trim().to_string(), name.trim().to_string(), depth));
        }
    }
    out
}

fn ranges_rows(text: Option<String>) -> Vec<Vec<String>> {
    let r = parse_ranges(&text.unwrap_or_default());
    let zero = !r.is_empty()
        && r.iter()
            .all(|(a, _, _)| a.bytes().all(|b| b == b'0' || b == b'-'));
    r.into_iter()
        .map(|(a, n, d)| {
            let addr = if zero {
                NEEDS_ROOT.to_string()
            } else {
                format!("0x{}", a.to_ascii_uppercase().replace('-', "-0x"))
            };
            vec![addr, format!("{}{}", "  ".repeat(d), n), "OK".to_string()]
        })
        .collect()
}

fn dma(s: &Src) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for ln in s.read("/proc/dma", 65536).unwrap_or_default().lines() {
        if let Some((ch, name)) = ln.split_once(':') {
            rows.push(vec![
                format!("Channel {}", ch.trim()),
                name.trim().to_string(),
                "OK".to_string(),
            ]);
        }
    }
    rows
}

// ------------------------------------------------------------------ Components

fn device_block(d: &Device, extra: Vec<(String, String)>) -> Vec<Vec<String>> {
    let mut rows = vec![
        vec!["Name".to_string(), d.name.clone()],
        vec![
            "Manufacturer".to_string(),
            if d.manufacturer.is_empty() {
                NOT_AVAILABLE.to_string()
            } else {
                d.manufacturer.clone()
            },
        ],
        vec![
            "Status".to_string(),
            if d.problem.is_some() { "Error" } else { "OK" }.to_string(),
        ],
        vec![
            "PNP Device ID".to_string(),
            match d.devpath {
                Some(ref dp) => format!("/sys{dp}"),
                None => d.id.clone(),
            },
        ],
    ];
    if !d.driver.is_empty() {
        rows.push(vec!["Driver".to_string(), d.driver.clone()]);
    }
    if let Some(ref m) = d.module {
        if m != &d.driver {
            rows.push(vec!["Kernel Module".to_string(), m.clone()]);
        }
    }
    for (k, v) in &d.resources {
        rows.push(vec![k.clone(), v.clone()]);
    }
    for (k, v) in extra {
        rows.push(vec![k, v]);
    }
    rows
}

fn device_blocks(devs: &[Device]) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for d in devs {
        if !rows.is_empty() {
            rows.push(vec![String::new(), String::new()]);
        }
        rows.extend(device_block(d, Vec::new()));
    }
    rows
}

fn xrandr_modes(s: &Src) -> BTreeMap<String, (String, String)> {
    let mut out = BTreeMap::new();
    let mut cur: Option<String> = None;
    for ln in s.cmd("xrandr", &["xrandr", "--current"]).lines() {
        if !ln.starts_with(' ') {
            let mut sp = ln.split_whitespace();
            if let (Some(name), Some("connected")) = (sp.next(), sp.next()) {
                cur = Some(name.to_string());
            } else {
                cur = None;
            }
            continue;
        }
        if let Some(ref name) = cur {
            if ln.contains('*') {
                let p: Vec<&str> = ln.split_whitespace().collect();
                if let Some(&res) = p.first() {
                    let rate = p
                        .iter()
                        .skip(1)
                        .find(|x| x.contains('*'))
                        .map(|x| x.replace(['*', '+'], ""))
                        .unwrap_or_default();
                    out.insert(name.clone(), (res.to_string(), rate));
                }
            }
        }
    }
    out
}

fn nvidia_version(s: &Src) -> Option<String> {
    let text = s.read("/proc/driver/nvidia/version", 65536)?;
    let idx = text.find("Kernel Module")?;
    let rest = &text[idx + "Kernel Module".len()..];
    for tok in rest.split_whitespace() {
        if tok.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
            && tok.chars().all(|c| c.is_ascii_digit() || c == '.')
        {
            return Some(tok.to_string());
        }
    }
    None
}

fn display_rows(s: &mut Src) -> Vec<Vec<String>> {
    let modes = xrandr_modes(s);
    let nv = nvidia_version(s);
    let devs: Vec<Device> = s.hw().by_categories(&["display"]).into_iter().cloned().collect();
    let mut rows = Vec::new();
    for d in &devs {
        if !rows.is_empty() {
            rows.push(vec![String::new(), String::new()]);
        }
        let mut extra = Vec::new();
        let mut ver = if d.driver == "nvidia" { nv.clone() } else { None };
        if ver.is_none() {
            if let Some(ref m) = d.module {
                let v = s.line(&format!("/sys/module/{m}/version"));
                if !v.is_empty() {
                    ver = Some(v);
                }
            }
        }
        extra.push((
            "Driver Version".to_string(),
            ver.unwrap_or_else(|| NOT_AVAILABLE.to_string()),
        ));
        for (o, (res, rate)) in &modes {
            let val = if let Some((w, h)) = res.split_once('x') {
                format!("{w} x {h}, {rate} Hz")
            } else {
                res.clone()
            };
            extra.push((format!("Resolution ({o})"), val));
        }
        rows.extend(device_block(d, extra));
    }
    rows
}

fn audio_codecs(s: &Src) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for c in s.listdir("/proc/asound") {
        if !c
            .strip_prefix("card")
            .map(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
            .unwrap_or(false)
        {
            continue;
        }
        for f in s.listdir(&format!("/proc/asound/{c}")) {
            if f.starts_with("codec#") {
                let d = kv(
                    &s.read(&format!("/proc/asound/{c}/{f}"), 4096)
                        .unwrap_or_default(),
                    ':',
                );
                rows.push(vec![
                    d.get("Codec")
                        .cloned()
                        .unwrap_or_else(|| NOT_AVAILABLE.to_string()),
                    d.get("Vendor Id").cloned().unwrap_or_default(),
                    format!("{c} {f}"),
                    "OK".to_string(),
                ]);
            }
        }
    }
    rows
}

fn sound_rows(s: &Src) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for ln in s
        .read("/proc/asound/cards", 65536)
        .unwrap_or_default()
        .lines()
    {
        let trimmed = ln.trim_start();
        if let Some((num_part, rest)) = trimmed.split_once('[') {
            let num = num_part.trim();
            if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
                if let Some((short, after)) = rest.split_once("]:") {
                    rows.push(vec![
                        after.trim().to_string(),
                        format!("card{num} ({})", short.trim()),
                        "OK".to_string(),
                    ]);
                }
            }
        }
    }
    for ln in s
        .cmd("pactl-cards", &["pactl", "list", "cards", "short"])
        .lines()
    {
        let p: Vec<&str> = ln.split('\t').collect();
        if p.len() >= 2 {
            rows.push(vec![
                p[1].to_string(),
                format!("PipeWire card {}", p[0]),
                "OK".to_string(),
            ]);
        }
    }
    rows
}

fn net_addresses(s: &Src) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for ln in s.cmd("ip-addr", &["ip", "-o", "addr", "show"]).lines() {
        let p: Vec<&str> = ln.split_whitespace().collect();
        if p.len() >= 4 {
            out.entry(p[1].trim_end_matches(':').to_string())
                .or_default()
                .push(p[3].to_string());
        }
    }
    out
}

fn net_adapters(s: &Src) -> Vec<Vec<String>> {
    let addrs = net_addresses(s);
    let mut rows = Vec::new();
    for n in s.listdir("/sys/class/net") {
        let base = format!("/sys/class/net/{n}/");
        if !rows.is_empty() {
            rows.push(vec![String::new(), String::new()]);
        }
        let kind = if n == "lo" {
            "Loopback"
        } else if !s.listdir(&format!("{base}wireless")).is_empty() {
            "Wireless"
        } else {
            "Ethernet 802.3"
        };
        let mac = {
            let a = s.line(&format!("{base}address"));
            if a.is_empty() {
                NOT_AVAILABLE.to_string()
            } else {
                a.to_ascii_uppercase()
            }
        };
        let state = {
            let st = s.line(&format!("{base}operstate"));
            if st.is_empty() {
                NOT_AVAILABLE.to_string()
            } else {
                capitalize_first(&st)
            }
        };
        rows.push(vec!["Name".to_string(), n.clone()]);
        rows.push(vec!["Adapter Type".to_string(), kind.to_string()]);
        rows.push(vec!["MAC Address".to_string(), mac]);
        rows.push(vec!["State".to_string(), state]);
        if let Ok(sp) = s.line(&format!("{base}speed")).parse::<i64>() {
            if sp > 0 {
                rows.push(vec!["Speed".to_string(), format!("{sp} Mbps")]);
            }
        }
        let drv_link = s.readlink(&format!("{base}device/driver"));
        if let Some(drv) = Path::new(&drv_link)
            .file_name()
            .map(|x| x.to_string_lossy().into_owned())
        {
            if !drv.is_empty() {
                rows.push(vec!["Driver".to_string(), drv]);
            }
        }
        if let Some(list) = addrs.get(&n) {
            for a in list {
                rows.push(vec!["IP Address".to_string(), a.clone()]);
            }
        }
    }
    rows
}

fn protocols(s: &Src) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for ln in s
        .read("/proc/net/protocols", 65536)
        .unwrap_or_default()
        .lines()
        .skip(1)
    {
        let p: Vec<&str> = ln.split_whitespace().collect();
        if !p.is_empty() {
            rows.push(vec![
                p[0].to_string(),
                p.get(2).copied().unwrap_or("").to_string(),
            ]);
        }
    }
    rows
}

fn lsblk_json(s: &Src) -> Vec<serde_json::Value> {
    let t = s.cmd(
        "lsblk",
        &[
            "lsblk",
            "-J",
            "-b",
            "-o",
            "NAME,TYPE,SIZE,FSTYPE,MOUNTPOINT,LABEL,MODEL,RM,RO",
        ],
    );
    serde_json::from_str::<serde_json::Value>(&t)
        .ok()
        .and_then(|v| v.get("blockdevices")?.as_array().cloned())
        .unwrap_or_default()
}

fn walk_lsblk<'a>(devs: &'a [serde_json::Value], out: &mut Vec<&'a serde_json::Value>) {
    for d in devs {
        out.push(d);
        if let Some(children) = d.get("children").and_then(|v| v.as_array()) {
            walk_lsblk(children, out);
        }
    }
}

fn val_str(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

fn val_u64(v: &serde_json::Value, key: &str) -> Option<u64> {
    let x = v.get(key)?;
    x.as_u64()
        .or_else(|| x.as_str().and_then(|s| s.parse::<u64>().ok()))
}

fn statvfs_avail(mp: &str) -> Option<u64> {
    let c = std::ffi::CString::new(mp).ok()?;
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut st) == 0 {
            return Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64));
        }
    }
    None
}

fn drives(s: &Src) -> Vec<Vec<String>> {
    let tree = lsblk_json(s);
    let mut flat = Vec::new();
    walk_lsblk(&tree, &mut flat);
    let mut rows = Vec::new();
    for d in flat {
        let fstype = val_str(d, "fstype");
        let mp = val_str(d, "mountpoint");
        if fstype.is_empty() || (fstype == "swap" && mp.is_empty()) {
            continue;
        }
        if !rows.is_empty() {
            rows.push(vec![String::new(), String::new()]);
        }
        let name = val_str(d, "name");
        let typ = val_str(d, "type");
        let desc = match typ.as_str() {
            "part" => "Partition".to_string(),
            "disk" => "Disk".to_string(),
            "crypt" => "Encrypted volume".to_string(),
            "lvm" => "Logical volume".to_string(),
            "rom" => "CD-ROM".to_string(),
            other => capitalize_first(other),
        };
        rows.push(vec!["Drive".to_string(), format!("/dev/{name}")]);
        rows.push(vec!["Description".to_string(), desc]);
        rows.push(vec!["File System".to_string(), fstype]);
        rows.push(vec!["Volume Name".to_string(), val_str(d, "label")]);
        rows.push(vec!["Size".to_string(), size_text(val_u64(d, "size"))]);
        rows.push(vec![
            "Mounted At".to_string(),
            if mp.is_empty() {
                "(not mounted)".to_string()
            } else {
                mp.clone()
            },
        ]);
        if !mp.is_empty() && !s.fake {
            if let Some(free) = statvfs_avail(&mp) {
                rows.push(vec!["Free Space".to_string(), size_text(Some(free))]);
            }
        }
    }
    rows
}

fn disks(s: &Src) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for d in lsblk_json(s) {
        if val_str(&d, "type") != "disk" {
            continue;
        }
        if !rows.is_empty() {
            rows.push(vec![String::new(), String::new()]);
        }
        let parts_cnt = d
            .get("children")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|c| val_str(c, "type") == "part")
                    .count()
            })
            .unwrap_or(0);
        let model = val_str(&d, "model");
        let model = model.trim();
        let rm = match d.get("rm") {
            Some(serde_json::Value::Bool(b)) => *b,
            Some(serde_json::Value::Number(n)) => n.as_u64() == Some(1),
            Some(serde_json::Value::String(s)) => s == "1" || s.eq_ignore_ascii_case("true"),
            _ => false,
        };
        rows.push(vec!["Description".to_string(), "Disk drive".to_string()]);
        rows.push(vec![
            "Model".to_string(),
            if model.is_empty() {
                NOT_AVAILABLE.to_string()
            } else {
                model.to_string()
            },
        ]);
        rows.push(vec!["Name".to_string(), format!("/dev/{}", val_str(&d, "name"))]);
        rows.push(vec![
            "Media Type".to_string(),
            if rm {
                "Removable media"
            } else {
                "Fixed hard disk media"
            }
            .to_string(),
        ]);
        rows.push(vec!["Partitions".to_string(), parts_cnt.to_string()]);
        rows.push(vec!["Size".to_string(), size_text(val_u64(&d, "size"))]);
        rows.push(vec!["SMART".to_string(), "Needs root to read".to_string()]);
    }
    rows
}

fn problem_devices(s: &mut Src) -> Vec<Vec<String>> {
    let mut devs: Vec<Device> = s
        .hw()
        .visible()
        .into_iter()
        .filter(|d| d.problem.is_some())
        .cloned()
        .collect();
    devs.sort_by_key(|a| a.name.to_ascii_lowercase());
    devs.into_iter()
        .map(|d| {
            let pnp = match d.devpath {
                Some(dp) => format!("/sys{dp}"),
                None => d.id,
            };
            let err = d.problem.map(|(_, msg)| msg).unwrap_or_default();
            vec![d.name, pnp, err]
        })
        .collect()
}

fn usb_rows(s: &mut Src) -> Vec<Vec<String>> {
    s.hw()
        .by_categories(&["usb", "usbdevice"])
        .into_iter()
        .map(|d| {
            let pnp = match d.devpath {
                Some(ref dp) => format!("/sys{dp}"),
                None => d.id.clone(),
            };
            vec![d.name.clone(), pnp]
        })
        .collect()
}

fn printing_rows(s: &mut Src) -> Vec<Vec<String>> {
    s.hw()
        .by_categories(&["printqueue"])
        .into_iter()
        .map(|d| {
            vec![
                d.name.clone(),
                d.extra.get("Port").cloned().unwrap_or_default(),
                "OK".to_string(),
            ]
        })
        .collect()
}

// ------------------------------------------------------------------ Software Environment

fn modules_rows(s: &Src) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for ln in s.read("/proc/modules", 1 << 20).unwrap_or_default().lines() {
        let p: Vec<&str> = ln.split_whitespace().collect();
        if p.len() >= 5 {
            let used = p[3].trim_matches(|c| c == ',' || c == '-');
            let sz = p[1]
                .parse::<u64>()
                .map(|n| size_text(Some(n)))
                .unwrap_or_else(|_| p[1].to_string());
            let state = match p[4] {
                "Live" => "Running",
                "Loading" => "Starting",
                "Unloading" => "Stopping",
                other => other,
            };
            rows.push(vec![
                p[0].to_string(),
                sz,
                state.to_string(),
                used.replace(',', ", "),
                "Kernel Driver".to_string(),
                "OK".to_string(),
            ]);
        }
    }
    rows.sort_by(|a, b| a[0].cmp(&b[0]));
    rows
}

fn environment_rows(s: &mut Src) -> Vec<Vec<String>> {
    let user = uid_name(unsafe { libc::getuid() });
    let env_map = s.environ();
    let hidden = secrets::hide_secrets(&env_map);
    let mut rows = Vec::new();
    for (k, v) in hidden {
        if !secrets::session_var(&k) {
            rows.push(vec![k, v, format!("<{user}>")]);
        }
    }
    rows
}

fn print_jobs(s: &Src) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for ln in s.cmd("lpstat-jobs", &["lpstat", "-o"]).lines() {
        let p: Vec<&str> = ln.splitn(4, char::is_whitespace).collect();
        // Normalize multiple spaces like Python's split(None, 3)
        let mut parts: Vec<String> = Vec::new();
        let mut rest = ln.trim_start();
        for _ in 0..3 {
            if rest.is_empty() {
                break;
            }
            if let Some(ws) = rest.find(char::is_whitespace) {
                parts.push(rest[..ws].to_string());
                rest = rest[ws..].trim_start();
            } else {
                parts.push(rest.to_string());
                rest = "";
                break;
            }
        }
        if !rest.is_empty() {
            parts.push(rest.to_string());
        }
        let _ = p;
        if parts.len() >= 2 {
            rows.push(vec![
                parts[0].clone(),
                parts[1].clone(),
                parts.get(2).cloned().unwrap_or_default(),
                parts.get(3).cloned().unwrap_or_default(),
            ]);
        }
    }
    rows
}

fn tcp_state(hex_code: &str) -> &str {
    match hex_code {
        "01" => "Established",
        "02" => "SYN sent",
        "03" => "SYN received",
        "04" => "FIN wait 1",
        "05" => "FIN wait 2",
        "06" => "Time wait",
        "07" => "Close",
        "08" => "Close wait",
        "09" => "Last ACK",
        "0A" | "0a" => "Listening",
        "0B" | "0b" => "Closing",
        other => other,
    }
}

fn decode_hex_addr(hexa: &str) -> String {
    let Some((ip, port_hex)) = hexa.split_once(':') else {
        return hexa.to_string();
    };
    let port = u16::from_str_radix(port_hex, 16).unwrap_or(0);
    if ip.len() == 8 {
        if let Ok(v) = u32::from_str_radix(ip, 16) {
            let b = v.to_be_bytes();
            return format!("{}.{}.{}.{}:{port}", b[3], b[2], b[1], b[0]);
        }
    } else if ip.len() == 32 && ip.is_ascii() {
        let mut bytes = [0u8; 16];
        let mut ok = true;
        for chunk in 0..4 {
            let slice = &ip[chunk * 8..(chunk + 1) * 8];
            if let Ok(v) = u32::from_str_radix(slice, 16) {
                // /proc/net/tcp6 stores four 32-bit host-endian words -> reverse each 4 bytes
                let be = v.to_be_bytes();
                bytes[chunk * 4] = be[3];
                bytes[chunk * 4 + 1] = be[2];
                bytes[chunk * 4 + 2] = be[1];
                bytes[chunk * 4 + 3] = be[0];
            } else {
                ok = false;
                break;
            }
        }
        if ok {
            let addr = std::net::Ipv6Addr::from(bytes);
            return format!("[{addr}]:{port}");
        }
    }
    format!("{ip}:{port}")
}

fn connections(s: &Src) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
    for proto in ["tcp", "tcp6", "udp", "udp6"] {
        let text = s
            .read(&format!("/proc/net/{proto}"), 2 << 20)
            .unwrap_or_default();
        for ln in text.lines().skip(1) {
            let p: Vec<&str> = ln.split_whitespace().collect();
            if p.len() < 4 {
                continue;
            }
            let st = if proto.starts_with("tcp") {
                tcp_state(p[3]).to_string()
            } else if p[2].ends_with(":0000") {
                "Listening".to_string()
            } else {
                "Connected".to_string()
            };
            let up = proto.to_ascii_uppercase();
            *counts.entry((up.clone(), st.clone())).or_insert(0) += 1;
            if st == "Listening" {
                rows.push(vec![up, decode_hex_addr(p[1]), String::new(), st]);
            }
        }
    }
    let unix_lines = s
        .read("/proc/net/unix", 2 << 20)
        .unwrap_or_default()
        .lines()
        .count()
        .saturating_sub(1);
    let mut summary_rows: Vec<Vec<String>> = counts
        .into_iter()
        .map(|((pr, st), n)| vec![pr, format!("{n} connection(s)"), String::new(), st])
        .collect();
    summary_rows.push(vec![
        "UNIX".to_string(),
        format!("{unix_lines} socket(s)"),
        String::new(),
        "All".to_string(),
    ]);
    rows.sort();
    summary_rows.push(vec![
        String::new(),
        String::new(),
        String::new(),
        String::new(),
    ]);
    summary_rows.extend(rows);
    summary_rows
}

fn processes(s: &Src) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let me = unsafe { libc::getuid() };
    let clk = {
        let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if v > 0 { v as f64 } else { 100.0 }
    };
    let mut boot: Option<i64> = None;
    for ln in s.read("/proc/stat", 65536).unwrap_or_default().lines() {
        if let Some(rest) = ln.strip_prefix("btime ") {
            boot = rest.trim().parse::<i64>().ok();
            break;
        }
    }
    for pid in s.listdir("/proc") {
        if !pid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let base = format!("/proc/{pid}/");
        let Some(st) = s.read(&format!("{base}stat"), 4096) else {
            continue;
        };
        let Some(status_text) = s.read(&format!("{base}status"), 8192) else {
            continue;
        };
        let status = kv(&status_text, ':');
        let (nice, start_sec) = if let Some(rp) = st.rfind(')') {
            let f: Vec<&str> = st[rp + 1..].split_whitespace().collect();
            let nice = f.get(16).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
            let start = f
                .get(19)
                .and_then(|x| x.parse::<u64>().ok())
                .map(|ticks| (ticks as f64) / clk);
            (nice, start)
        } else {
            (0, None)
        };
        let uid = status
            .get("Uid")
            .and_then(|u| u.split_whitespace().next())
            .and_then(|u| u.parse::<u32>().ok())
            .unwrap_or(0);
        let uname = uid_name(uid);
        let exe = if uid == me || s.fake {
            s.readlink(&format!("{base}exe"))
        } else {
            String::new()
        };
        let exe_shown = if exe.is_empty() && uid != me && !s.fake {
            "(not readable)".to_string()
        } else {
            exe
        };
        let rss = status.get("VmRSS").cloned().unwrap_or_default();
        let threads = status.get("Threads").cloned().unwrap_or_default();
        let started = match (boot, start_sec) {
            (Some(b), Some(st_s)) => format_local_datetime(b + st_s as i64),
            _ => String::new(),
        };
        rows.push(vec![
            status.get("Name").cloned().unwrap_or_else(|| "?".to_string()),
            exe_shown,
            pid,
            nice.to_string(),
            rss,
            threads,
            uname,
            started,
        ]);
    }
    rows.sort_by(|a, b| {
        a[0].to_ascii_lowercase()
            .cmp(&b[0].to_ascii_lowercase())
            .then_with(|| {
                a[2].parse::<u64>()
                    .unwrap_or(0)
                    .cmp(&b[2].parse::<u64>().unwrap_or(0))
            })
    });
    rows
}

pub fn loaded_modules(s: &mut Src, pid: Option<&str>) -> Vec<Vec<String>> {
    let Some(pid) = pid else {
        return Vec::new();
    };
    let mut seen: Vec<String> = Vec::new();
    let maps = s
        .read(&format!("/proc/{pid}/maps"), 4 << 20)
        .unwrap_or_default();
    for ln in maps.lines() {
        // split(None, 5) equivalent
        let mut rest = ln.trim_start();
        let mut count = 0;
        for _ in 0..5 {
            if let Some(ws) = rest.find(char::is_whitespace) {
                rest = rest[ws..].trim_start();
                count += 1;
            } else {
                rest = "";
                break;
            }
        }
        if count == 5 && rest.starts_with('/') && rest.contains(".so") && !seen.iter().any(|x| x == rest) {
            seen.push(rest.to_string());
        }
    }
    let parts = s.parts();
    seen.into_iter()
        .map(|path| {
            let sz = fs::metadata(s.path(&path))
                .ok()
                .map(|m| size_text(Some(m.len())))
                .unwrap_or_else(|| NOT_AVAILABLE.to_string());
            let base = Path::new(&path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.clone());
            vec![
                secrets::scrub(&base, &parts),
                secrets::scrub(&path, &parts),
                secrets::scrub(&sz, &parts),
            ]
        })
        .collect()
}

fn units(s: &Src, user: bool) -> Vec<Vec<String>> {
    let (name, fname) = if user {
        ("units-user", "unitfiles-user")
    } else {
        ("units-system", "unitfiles-system")
    };
    let files_cmd: Vec<&str> = if user {
        vec![
            "systemctl",
            "--user",
            "list-unit-files",
            "--type=service",
            "--no-legend",
            "--plain",
            "--no-pager",
        ]
    } else {
        vec![
            "systemctl",
            "list-unit-files",
            "--type=service",
            "--no-legend",
            "--plain",
            "--no-pager",
        ]
    };
    let mut files: HashMap<String, String> = HashMap::new();
    for ln in s.cmd(fname, &files_cmd).lines() {
        let p: Vec<&str> = ln.split_whitespace().collect();
        if p.len() >= 2 {
            files.insert(p[0].to_string(), p[1].to_string());
        }
    }

    let units_cmd: Vec<&str> = if user {
        vec![
            "systemctl",
            "--user",
            "list-units",
            "--type=service",
            "--all",
            "--no-legend",
            "--plain",
            "--no-pager",
        ]
    } else {
        vec![
            "systemctl",
            "list-units",
            "--type=service",
            "--all",
            "--no-legend",
            "--plain",
            "--no-pager",
        ]
    };
    let mut rows = Vec::new();
    for ln in s.cmd(name, &units_cmd).lines() {
        let mut cols: Vec<String> = Vec::new();
        let mut rest = ln.trim_start();
        for _ in 0..4 {
            if rest.is_empty() {
                break;
            }
            if let Some(ws) = rest.find(char::is_whitespace) {
                cols.push(rest[..ws].to_string());
                rest = rest[ws..].trim_start();
            } else {
                cols.push(rest.to_string());
                rest = "";
                break;
            }
        }
        if !rest.is_empty() {
            cols.push(rest.to_string());
        }
        if cols.len() >= 4 {
            let desc = cols.get(4).cloned().unwrap_or_else(|| cols[0].clone());
            let start_mode = files
                .get(&cols[0])
                .map(|v| capitalize_first(v))
                .unwrap_or_else(|| "Static".to_string());
            rows.push(vec![
                desc,
                cols[0].clone(),
                capitalize_first(&cols[3]),
                capitalize_first(&cols[2]),
                start_mode,
                if user { "User" } else { "System" }.to_string(),
            ]);
        }
    }
    rows
}

fn services(s: &Src) -> Vec<Vec<String>> {
    let mut rows = units(s, false);
    rows.extend(units(s, true));
    rows.sort_by(|a, b| a[0].to_ascii_lowercase().cmp(&b[0].to_ascii_lowercase()));
    rows
}

fn desktop_files(s: &Src, dir: &str) -> Vec<(String, HashMap<String, String>)> {
    let mut out = Vec::new();
    for n in s.listdir(dir) {
        if n.ends_with(".desktop") {
            let t = s.read(&format!("{dir}/{n}"), 65536).unwrap_or_default();
            let after = t.split_once("[Desktop Entry]").map(|(_, r)| r).unwrap_or(&t);
            let sec = after.split_once("\n[").map(|(l, _)| l).unwrap_or(after);
            out.push((n, kv(sec, '=')));
        }
    }
    out
}

fn program_groups(s: &Src) -> Vec<Vec<String>> {
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let local_dir = if s.fake {
        "/home/user/.local/share/applications".to_string()
    } else {
        format!("{}/.local/share/applications", current_user_home())
    };
    const MAIN_CATS: &[&str] = &[
        "AudioVideo",
        "Development",
        "Education",
        "Game",
        "Graphics",
        "Network",
        "Office",
        "Science",
        "Settings",
        "System",
        "Utility",
    ];
    for dir in ["/usr/share/applications", local_dir.as_str()] {
        for (n, e) in desktop_files(s, dir) {
            if e.get("NoDisplay")
                .map(|v| v.eq_ignore_ascii_case("true"))
                .unwrap_or(false)
            {
                continue;
            }
            if e.get("Type").map(String::as_str).unwrap_or("Application") != "Application" {
                continue;
            }
            let cats: Vec<&str> = e
                .get("Categories")
                .map(|c| c.split(';').filter(|x| !x.is_empty()).collect())
                .unwrap_or_default();
            let main = cats
                .iter()
                .copied()
                .find(|c| MAIN_CATS.contains(c))
                .or_else(|| cats.first().copied())
                .unwrap_or("Other");
            let name = e.get("Name").cloned().unwrap_or(n);
            groups.entry(main.to_string()).or_default().push(name);
        }
    }
    groups
        .into_iter()
        .map(|(g, mut v)| {
            v.sort();
            let cnt = v.len();
            let mut preview = v.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
            if cnt > 8 {
                preview.push_str(" ...");
            }
            vec![g, format!("{cnt} program(s)"), preview]
        })
        .collect()
}

fn startup(s: &Src) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let home = if s.fake {
        "/home/user".to_string()
    } else {
        current_user_home()
    };
    let user = uid_name(unsafe { libc::getuid() });
    let user_dir = format!("{home}/.config/autostart");
    let mut own: HashMap<String, HashMap<String, String>> = HashMap::new();
    for (n, e) in desktop_files(s, &user_dir) {
        own.insert(n, e);
    }
    for (d, who) in [("/etc/xdg/autostart", "Public"), (user_dir.as_str(), user.as_str())] {
        for (n, e) in desktop_files(s, d) {
            if who == "Public" && own.contains_key(&n) {
                continue;
            }
            if e.get("Hidden")
                .map(|v| v.eq_ignore_ascii_case("true"))
                .unwrap_or(false)
                || e.get("X-GNOME-Autostart-enabled")
                    .map(|v| v.eq_ignore_ascii_case("false"))
                    .unwrap_or(false)
            {
                continue;
            }
            if let Some(only) = e.get("OnlyShowIn") {
                if !only.is_empty() && !only.to_ascii_uppercase().contains("XFCE") {
                    continue;
                }
            }
            if let Some(not_in) = e.get("NotShowIn") {
                if not_in.to_ascii_uppercase().contains("XFCE") {
                    continue;
                }
            }
            rows.push(vec![
                e.get("Name").cloned().unwrap_or_else(|| n.clone()),
                e.get("Exec").cloned().unwrap_or_default(),
                who.to_string(),
                format!("{d}/{n}"),
            ]);
        }
    }
    for ln in s
        .cmd(
            "unitfiles-user-enabled",
            &[
                "systemctl",
                "--user",
                "list-unit-files",
                "--state=enabled",
                "--no-legend",
                "--plain",
                "--no-pager",
            ],
        )
        .lines()
    {
        if let Some(unit) = ln.split_whitespace().next() {
            if !unit.ends_with(".target") && !unit.ends_with(".socket") {
                rows.push(vec![
                    unit.to_string(),
                    "systemd user unit".to_string(),
                    user.clone(),
                    "systemctl --user".to_string(),
                ]);
            }
        }
    }
    rows.sort_by(|a, b| a[0].to_ascii_lowercase().cmp(&b[0].to_ascii_lowercase()));
    rows
}

fn crashes(s: &Src) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for ln in s
        .cmd(
            "coredumpctl",
            &[
                "coredumpctl",
                "list",
                "--no-pager",
                "--no-legend",
                "-r",
                "--since=-30d",
            ],
        )
        .lines()
    {
        let p: Vec<&str> = ln.split_whitespace().collect();
        if p.len() >= 10 {
            rows.push(vec![
                format!("{} {}", p[1], p[2]),
                format!("Application crash ({})", p[7]),
                p[9].to_string(),
                format!("PID {}, {}", p[4], p[8]),
            ]);
            if rows.len() >= 200 {
                break;
            }
        }
    }
    rows
}

// ------------------------------------------------------------------ Dispatch & export

pub fn rows_of(s: &mut Src, id: PageId) -> Vec<Vec<String>> {
    let raw = match id {
        PageId::SystemSummary => summary(s),
        PageId::HardwareResources
        | PageId::Components
        | PageId::Multimedia
        | PageId::Input
        | PageId::Network
        | PageId::Ports
        | PageId::Storage
        | PageId::SoftwareEnvironment
        | PageId::ForcedHardware
        | PageId::Infrared
        | PageId::LoadedModules => Vec::new(),
        PageId::ConflictsSharing => sharing(s),
        PageId::Dma => dma(s),
        PageId::Io => ranges_rows(s.read("/proc/ioports", 2 << 20)),
        PageId::Irqs => irqs(s),
        PageId::Memory => ranges_rows(s.read("/proc/iomem", 4 << 20)),
        PageId::AudioCodecs => audio_codecs(s),
        PageId::SoundDevice => sound_rows(s),
        PageId::Display => display_rows(s),
        PageId::Keyboard => {
            let devs: Vec<Device> = s.hw().by_categories(&["keyboard"]).into_iter().cloned().collect();
            device_blocks(&devs)
        }
        PageId::PointingDevice => {
            let devs: Vec<Device> = s.hw().by_categories(&["mouse"]).into_iter().cloned().collect();
            device_blocks(&devs)
        }
        PageId::NetAdapter => net_adapters(s),
        PageId::NetProtocol => protocols(s),
        PageId::PortsSerial => {
            let devs: Vec<Device> = s.hw().by_categories(&["ports"]).into_iter().cloned().collect();
            device_blocks(&devs)
        }
        PageId::StorageDrives => drives(s),
        PageId::StorageDisks => disks(s),
        PageId::Printing => printing_rows(s),
        PageId::ProblemDevices => problem_devices(s),
        PageId::Usb => usb_rows(s),
        PageId::SystemDrivers => modules_rows(s),
        PageId::EnvironmentVariables => environment_rows(s),
        PageId::PrintJobs => print_jobs(s),
        PageId::NetworkConnections => connections(s),
        PageId::RunningTasks => processes(s),
        PageId::Services => services(s),
        PageId::ProgramGroups => program_groups(s),
        PageId::StartupPrograms => startup(s),
        PageId::ErrorReporting => crashes(s),
    };
    let parts = s.parts();
    raw.into_iter()
        .map(|row| row.into_iter().map(|v| secrets::scrub(&v, &parts)).collect())
        .collect()
}

/// Classic File > Export plain text format (1:1 with `info.export_text`).
pub fn export_text(s: &mut Src, start_path: Option<&[&str]>) -> String {
    let host = if s.fake {
        s.line("/etc/hostname")
    } else {
        uname_fields().0
    };
    let mut out = vec![
        format!("System Information report written at: {}", now_local_datetime()),
        format!("System Name: {host}"),
        String::new(),
    ];
    for fp in walk_tree(&tree()) {
        if let Some(sp) = start_path {
            if fp.path.len() < sp.len() || &fp.path[..sp.len()] != sp {
                continue;
            }
        }
        out.push(format!("[{}]", fp.name));
        out.push(String::new());
        if !fp.columns.is_empty() {
            let rows = rows_of(s, fp.id);
            out.push(fp.columns.join("\t"));
            out.push(String::new());
            for r in rows {
                out.push(r.join("\t"));
            }
            if !fp.note.is_empty() {
                out.push(String::new());
                out.push(fp.note.to_string());
            }
        }
        out.push(String::new());
    }
    let mut text = out.join("\n");
    text.push('\n');
    text
}

#[derive(Serialize)]
struct JsonCategory<'a> {
    name: &'a str,
    path: String,
    columns: &'a [&'a str],
    rows: Vec<Vec<String>>,
    #[serde(skip_serializing_if = "str::is_empty")]
    note: &'a str,
}

#[derive(Serialize)]
struct JsonReport<'a> {
    written_at: String,
    system_name: String,
    categories: Vec<JsonCategory<'a>>,
}

/// Machine-readable JSON report (`--json` or `--export FILE --json`).
pub fn export_json(s: &mut Src, start_path: Option<&[&str]>) -> String {
    let host = if s.fake {
        s.line("/etc/hostname")
    } else {
        uname_fields().0
    };
    let flat = walk_tree(&tree());
    let mut cats = Vec::new();
    for fp in &flat {
        if let Some(sp) = start_path {
            if fp.path.len() < sp.len() || &fp.path[..sp.len()] != sp {
                continue;
            }
        }
        let rows = if fp.columns.is_empty() {
            Vec::new()
        } else {
            rows_of(s, fp.id)
        };
        cats.push(JsonCategory {
            name: fp.name,
            path: fp.path.join(" > "),
            columns: fp.columns,
            rows,
            note: fp.note,
        });
    }
    let report = JsonReport {
        written_at: now_local_datetime(),
        system_name: host,
        categories: cats,
    };
    serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string()) + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_hex_addr_rejects_non_ascii_without_panicking() {
        assert_eq!(decode_hex_addr("0100007F:0016"), "127.0.0.1:22");
        // 32 bytes but multibyte: chunk slicing at 8-byte steps used to panic mid-char.
        let hostile = format!("0{}0:0050", "\u{456}".repeat(15));
        assert_eq!(hostile.split(':').next().unwrap().len(), 32);
        let out = decode_hex_addr(&hostile);
        assert!(out.ends_with(":80"));
        assert_eq!(decode_hex_addr("nocolon"), "nocolon");
        assert_eq!(decode_hex_addr(":"), ":0");
        let v6 = decode_hex_addr("00000000000000000000000001000000:0035");
        assert!(v6.contains("53"), "{v6}");
    }

    #[test]
    fn test_format_os_manufacturer_nfua_os() {
        assert_eq!(format_os_manufacturer("nfuaos"), "NFUA OS");
        assert_eq!(format_os_manufacturer("nfua-os"), "NFUA OS");
        assert_eq!(format_os_manufacturer("nfua"), "NFUA OS");
        assert_eq!(format_os_manufacturer("ubuntu"), "Ubuntu");
        assert_eq!(format_os_manufacturer(""), NOT_AVAILABLE);
    }
}
