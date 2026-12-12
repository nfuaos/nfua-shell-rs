//! Distro defaults installer mode (`--distro --target ROOT ...`).
//! 1:1 with `nfua_hwsetup/distro.py`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::automation::{self, realpath, EnvMap};
use crate::detect;
use crate::plan::{self, GrubState, PlannedFile};
use crate::{regdom, sha256};

pub const MARK: &str = "# Written by nfua-hwsetup install.py --distro (NFUA OS distro default).";
pub const MEMORY: &str = "/etc/sysctl.d/60-nfua-memory.conf";
pub const MM_TMPFILES: &str = "/etc/tmpfiles.d/60-nfua-mm.conf";
pub const ZRAM: &str = "/etc/systemd/zram-generator.conf";
pub const IO_SCHED_RULES: &str = "/etc/udev/rules.d/60-nfua-io-scheduler.rules";
pub const HID_PM_RULES: &str = "/etc/udev/rules.d/90-nfua-hid-no-autosuspend.rules";
pub const COREDUMP: &str = "/etc/systemd/coredump.conf.d/60-nfua-coredump.conf";
pub const NV_DROPIN: &str = "60-nfua-needs-driver.conf";
pub const NV_WAIT: &str = "61-nfua-wait-for-devices.conf";
pub const NV_CONDITION: &str = "/proc/driver/nvidia/gpus";
pub const NV_UNITS: &[&str] = &[
    "nvidia-persistenced.service",
    "nvidia-powerd.service",
    "nvidia-hibernate.service",
    "nvidia-suspend.service",
    "nvidia-resume.service",
    "nvidia-suspend-then-hibernate.service",
    "gpu-power-limit.service",
];
pub const UNIT_DIRS: &[&str] = &[
    "etc/systemd/system",
    "usr/lib/systemd/system",
    "lib/systemd/system",
];
pub const FIRSTBOOT_UNIT: &str = "/etc/systemd/system/nfua-gpu-firstboot.service";
pub const FIRSTBOOT_SCRIPT: &str = "/usr/local/libexec/nfua-hwsetup/nfua-gpu-firstboot";
pub const FIRSTBOOT_PACKAGED: &str = plan::PACKAGED_FIRSTBOOT;
pub const FIRSTBOOT_LINK: &str =
    "/etc/systemd/system/display-manager.service.wants/nfua-gpu-firstboot.service";
pub const GPU_MANAGER: &str = "/usr/bin/gpu-manager";
pub const REGDOM: &str = regdom::MODPROBE;
pub const RECORD: &str = "/var/lib/nfua-hwsetup/distro-record.json";
pub const BACKUP_DIR: &str = "/var/backups/nfua-hwsetup";
pub const KIB: u64 = 1024;
pub const MIB: u64 = 1024 * 1024;
pub const GIB: u64 = 1024 * 1024 * 1024;
pub const MIN_FREE_FLOOR: u64 = 65536;
pub const MIN_FREE_CAP: u64 = 1048576;
pub const DIRTY_FLOOR: u64 = 128 * MIB;
pub const DIRTY_CAP_32G: u64 = 512 * MIB;
pub const DIRTY_CAP_HIGH: u64 = GIB;
pub const COREDUMP_MAX: &str = "150M";
pub const UNDO: &str = "install.py --distro --target <this root> --undo";

pub fn at(root: &str, path: &str) -> PathBuf {
    Path::new(root).join(path.trim_start_matches('/'))
}

pub fn read_text(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok()
}

pub fn read_bytes(p: &Path) -> Option<Vec<u8>> {
    fs::read(p).ok()
}

pub fn fenced(real: &Path, env: &EnvMap) -> bool {
    let fence = env
        .get("NFUA_COMMON_INSTALL_FENCE")
        .map(String::as_str)
        .unwrap_or("");
    if fence.is_empty() || !automation::has_harness_key(env) {
        return false;
    }
    let f = realpath(Path::new(fence));
    if f == Path::new("/") {
        return false;
    }
    let fs_str = format!("{}/", f.to_string_lossy().trim_end_matches('/'));
    real.to_string_lossy().starts_with(&fs_str)
}

pub fn target_problem(target: Option<&str>, env: &EnvMap) -> Option<String> {
    let Some(t) = target.filter(|s| !s.is_empty()) else {
        return Some(
            "--target ROOT is required (the installed system's root, mounted by the installer)"
                .to_string(),
        );
    };
    if !Path::new(t).is_absolute() {
        return Some(format!("--target {t}: an absolute path is needed"));
    }
    let real = realpath(Path::new(t));
    let st = match fs::metadata(&real) {
        Ok(m) => m,
        Err(e) => return Some(format!("--target {t}: {e}")),
    };
    let rs = match fs::metadata("/") {
        Ok(m) => m,
        Err(e) => return Some(format!("--target {t}: {e}")),
    };
    if real == Path::new("/") || (st.dev(), st.ino()) == (rs.dev(), rs.ino()) {
        return Some(format!(
            "--target {t} is the running system's own root: the distro defaults go only into an installed \
             system's root (the installer's target), never into this one"
        ));
    }
    if st.dev() == rs.dev() && !fenced(&real, env) {
        return Some(format!(
            "--target {t} is on the running system's own file system: an installer's target is a separately \
             mounted file system; this refuses anything else"
        ));
    }
    if !real.is_dir() {
        return Some(format!("--target {t} is not a folder"));
    }
    if !real.join("etc").is_dir() {
        return Some(format!(
            "--target {t} has no etc folder: not an installed system's root"
        ));
    }
    None
}

pub fn write_problem(target: &str, env: &EnvMap) -> Option<String> {
    if automation::in_environ(env) {
        let lab = automation::label();
        return Some(format!(
            "install.py --distro: started from an {lab}: an {lab} only plans (--dry-run); \
             the installer runs this"
        ));
    }
    if let Some(why) = automation::session_problem(env, None, Path::new("/proc"), None) {
        return Some(format!("install.py --distro: {why}"));
    }
    if automation::has_harness_key(env) && !fenced(&realpath(Path::new(target)), env) {
        return Some(
            "install.py --distro: inside a test harness the target must be below the test's own folder \
             ($NFUA_COMMON_INSTALL_FENCE)"
                .to_string(),
        );
    }
    None
}

pub fn meminfo_bytes(env: &EnvMap) -> Option<u64> {
    let text = read_text(&detect::sp(env, "proc/meminfo"))?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let mut it = rest.split_whitespace();
            let kib: u64 = it.next()?.parse().ok()?;
            return Some(kib.saturating_mul(KIB));
        }
    }
    None
}

pub fn min_free_kib(ram_bytes: u64) -> u64 {
    let raw = ((ram_bytes as f64) / (KIB as f64) / 100.0).round() as u64;
    raw.clamp(MIN_FREE_FLOOR, MIN_FREE_CAP)
}

/// RAM-tiered memory, hugepage, and zram parameters computed from `MemTotal`.
///
/// Nominal tier boundaries account for firmware/iGPU memory reservations (e.g. a 32 GiB
/// system reporting ~31 GiB or a 64 GiB system reporting ~62.7 GiB in `/proc/meminfo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RamTuning {
    pub min_free_kbytes: u64,
    pub watermark_scale_factor: u64,
    pub watermark_boost_factor: u64,
    pub swappiness_zram: u64,
    pub swappiness_disk: u64,
    pub dirty_bytes: u64,
    pub dirty_background_bytes: u64,
    pub vfs_cache_pressure: u64,
    pub compaction_proactiveness: u64,
    pub max_map_count: u64,
    pub thp_enabled: &'static str,
    pub zram_size: &'static str,
}

pub fn ram_tuning(ram_bytes: u64) -> RamTuning {
    let is_le_8g = ram_bytes <= 8 * GIB;
    let is_lt_32g = ram_bytes < 28 * GIB;
    let is_lt_64g = ram_bytes < 56 * GIB;

    let min_free_kbytes = min_free_kib(ram_bytes);
    let watermark_scale_factor = if is_le_8g {
        125
    } else if is_lt_32g {
        150
    } else {
        200
    };
    let swappiness_zram = if is_lt_32g {
        150
    } else if is_lt_64g {
        120
    } else {
        100
    };
    let swappiness_disk = if is_lt_64g { 100 } else { 60 };
    let dirty_cap = if ram_bytes <= 32 * GIB {
        DIRTY_CAP_32G
    } else {
        DIRTY_CAP_HIGH
    };
    let dirty_bytes = (ram_bytes / 64).clamp(DIRTY_FLOOR, dirty_cap);
    let dirty_background_bytes = dirty_bytes / 4;
    let vfs_cache_pressure = if is_le_8g {
        100
    } else if is_lt_32g {
        75
    } else {
        50
    };
    let max_map_count = if is_le_8g { 1_048_576 } else { 2_147_483_642 };
    let thp_enabled = if is_lt_32g { "madvise" } else { "always" };
    let zram_size = if is_lt_32g {
        "min(ram, 8192)"
    } else if is_lt_64g {
        "min(ram, 24576)"
    } else {
        "min(ram, 32768)"
    };

    RamTuning {
        min_free_kbytes,
        watermark_scale_factor,
        watermark_boost_factor: 0,
        swappiness_zram,
        swappiness_disk,
        dirty_bytes,
        dirty_background_bytes,
        vfs_cache_pressure,
        compaction_proactiveness: 0,
        max_map_count,
        thp_enabled,
        zram_size,
    }
}

pub fn has_disk_swap(root: &str) -> bool {
    if let Some(fstab) = read_text(&at(root, "/etc/fstab")) {
        for line in fstab.lines() {
            let s = line.trim();
            if s.is_empty() || s.starts_with('#') {
                continue;
            }
            let fields: Vec<&str> = s.split_whitespace().collect();
            if fields.len() >= 3 && fields[2] == "swap" && !fields[0].contains("zram") {
                return true;
            }
        }
    }
    if let Ok(rd) = fs::read_dir(at(root, "/etc/systemd/system")) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".swap") && !name.contains("zram") {
                return true;
            }
        }
    }
    false
}

pub fn gib(n: u64) -> String {
    format!("{:.1} GiB", (n as f64) / ((1u64 << 30) as f64))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DistroValues {
    pub ram_bytes: Option<u64>,
    pub ram_from: String,
    pub locale: Option<String>,
    pub locale_from: String,
    pub timezone: Option<String>,
    pub timezone_from: String,
    pub country: Option<String>,
    pub country_from: String,
}

pub fn values(
    root: &str,
    ram_bytes: Option<u64>,
    locale: Option<&str>,
    timezone: Option<&str>,
    env: &EnvMap,
) -> DistroValues {
    let (ram, ram_src) = match ram_bytes {
        Some(r) => (Some(r), "--ram-bytes"),
        None => (meminfo_bytes(env), "/proc/meminfo (MemTotal)"),
    };
    let d = regdom::derive(root, locale, timezone, &detect::sysroot(env));
    let loc_val = locale
        .map(str::to_string)
        .or_else(|| d.locale.get("LANG").cloned());
    let locale_from = if locale.is_some() {
        "--locale"
    } else if !d.locale.is_empty() {
        "etc/default/locale"
    } else {
        "not set"
    };
    let timezone_from = if timezone.is_some() {
        "--timezone"
    } else if d.timezone.is_some() {
        "etc/timezone / etc/localtime"
    } else {
        "not set"
    };
    DistroValues {
        ram_bytes: ram,
        ram_from: if ram.is_some() {
            ram_src.to_string()
        } else {
            "unknown (no --ram-bytes and no /proc/meminfo)".to_string()
        },
        locale: loc_val,
        locale_from: locale_from.to_string(),
        timezone: d.timezone,
        timezone_from: timezone_from.to_string(),
        country: d.country,
        country_from: d.source,
    }
}

pub fn conf_files(root: &str, single: Option<&str>, folder: &str) -> Vec<String> {
    files_with_ext(root, single, folder, ".conf")
}

pub fn rules_files(root: &str, folder: &str) -> Vec<String> {
    files_with_ext(root, None, folder, ".rules")
}

fn files_with_ext(root: &str, single: Option<&str>, folder: &str, ext: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(s) = single {
        out.push(s.to_string());
    }
    let mut names: Vec<String> = fs::read_dir(at(root, folder))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(ext))
        .collect();
    names.sort();
    for n in names {
        out.push(format!("{folder}/{n}"));
    }
    out
}

pub fn own_setting_match<F>(
    root: &str,
    files: &[String],
    skip: &[&str],
    mut matcher: F,
) -> Option<(String, String)>
where
    F: FnMut(&str) -> bool,
{
    for rel in files {
        if skip.contains(&rel.as_str()) {
            continue;
        }
        let Some(text) = read_text(&at(root, rel)) else {
            continue;
        };
        if text.contains(MARK) {
            continue;
        }
        for line in text.lines() {
            if matcher(line) {
                return Some((rel.clone(), line.trim().to_string()));
            }
        }
    }
    None
}

pub fn sysctl_line_matches(line: &str, key: &str) -> bool {
    let s = line.trim_start();
    if s.starts_with('#') || s.starts_with(';') {
        return false;
    }
    let Some((lhs, _)) = s.split_once('=') else {
        return false;
    };
    let lhs = lhs.trim();
    lhs == key || lhs == key.replace('.', "/")
}

pub fn sysctl_own(root: &str, key: &str) -> Option<(String, String)> {
    let files = conf_files(root, Some("/etc/sysctl.conf"), "/etc/sysctl.d");
    own_setting_match(root, &files, &[], |line| sysctl_line_matches(line, key))
}

pub fn has_zram_generator(root: &str) -> bool {
    [
        "usr/lib/systemd/system-generators/zram-generator",
        "lib/systemd/system-generators/zram-generator",
    ]
    .iter()
    .any(|p| at(root, p).exists())
}

pub fn zstd_in_kernel(root: &str) -> Option<bool> {
    let mut configs: Vec<String> = fs::read_dir(at(root, "boot"))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("config-"))
        .collect();
    configs.sort();
    let mut verdict: Option<bool> = None;
    for n in configs {
        let text = read_text(&at(root, &format!("boot/{n}"))).unwrap_or_default();
        let ok = if text.contains("CONFIG_ZRAM_BACKEND_") {
            text.lines()
                .any(|l| l.starts_with("CONFIG_ZRAM_BACKEND_ZSTD=y"))
        } else {
            text.lines()
                .any(|l| l == "CONFIG_CRYPTO_ZSTD=y" || l == "CONFIG_CRYPTO_ZSTD=m")
        };
        verdict = Some(verdict.map_or(ok, |v| v && ok));
    }
    if verdict.is_some() {
        return verdict;
    }
    for base in ["usr/lib/modules", "lib/modules"] {
        if let Ok(rd) = fs::read_dir(at(root, base)) {
            for entry in rd.flatten() {
                let d = entry.path().join("kernel/crypto");
                if let Ok(crd) = fs::read_dir(&d) {
                    if crd
                        .flatten()
                        .any(|e| e.file_name().to_string_lossy().starts_with("zstd.ko"))
                    {
                        return Some(true);
                    }
                }
            }
        }
    }
    None
}

pub fn unit_file(root: &str, unit: &str) -> Option<String> {
    for d in UNIT_DIRS {
        let rel = format!("/{d}/{unit}");
        if at(root, &rel).is_file() {
            return Some(rel);
        }
    }
    None
}

pub fn dropins(root: &str, unit: &str) -> Vec<String> {
    conf_files(root, None, &format!("/etc/systemd/system/{unit}.d"))
}

pub fn stock_gpu_manager(root: &str) -> &'static str {
    let any_unit = UNIT_DIRS
        .iter()
        .any(|d| fs::symlink_metadata(at(root, &format!("/{d}/gpu-manager.service"))).is_ok());
    if !any_unit {
        return "missing";
    }
    if let Ok(target) = fs::read_link(at(root, "/etc/systemd/system/gpu-manager.service")) {
        if target == Path::new("/dev/null") {
            return "masked";
        }
    }
    for base in ["etc/systemd/system", "usr/lib/systemd/system"] {
        if let Ok(rd) = fs::read_dir(at(root, base)) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(".wants")
                    && fs::symlink_metadata(entry.path().join("gpu-manager.service")).is_ok()
                {
                    return "enabled";
                }
            }
        }
    }
    "disabled"
}

#[derive(Debug, Clone)]
pub struct DistroPart {
    pub id: String,
    pub title: String,
    pub install: bool,
    pub why: String,
    pub notes: Vec<String>,
    pub files: Vec<PlannedFile>,
    pub links: Vec<(String, String)>,
}

impl DistroPart {
    fn empty(id: &str, title: String) -> Self {
        Self {
            id: id.to_string(),
            title,
            install: false,
            why: String::new(),
            notes: Vec::new(),
            files: Vec::new(),
            links: Vec::new(),
        }
    }
}

pub fn memory_text(
    ram: u64,
    entries: &[(&str, String)],
    zram: &str,
    disk_swap: bool,
) -> Vec<u8> {
    let t = ram_tuning(ram);
    let raw_pct = ((ram as f64) / (KIB as f64) / 100.0).round() as u64;
    let swap_kind = if disk_swap {
        "disk swap present"
    } else {
        zram
    };
    let mut lines = vec![
        MARK.to_string(),
        format!(
            "# Memory, kernel, and network defaults scaled to RAM: MemTotal {} = {} KiB.",
            gib(ram),
            ram / KIB
        ),
        format!(
            "# vm.min_free_kbytes = 1 % of RAM in KiB ({} / 100 = {raw_pct}), clamped [{MIN_FREE_FLOOR}, {MIN_FREE_CAP}].",
            ram / KIB
        ),
        format!(
            "# Dirty writeback cap: {} MiB ({} MiB background); swappiness source: {swap_kind}.",
            t.dirty_bytes / MIB,
            t.dirty_background_bytes / MIB,
        ),
        format!("# Remove: {UNDO}"),
    ];
    for (k, v) in entries {
        lines.push(format!("{k} = {v}"));
    }
    format!("{}\n", lines.join("\n")).into_bytes()
}

pub fn mm_tmpfiles_entries(ram: Option<u64>) -> Vec<(&'static str, &'static str)> {
    let thp_enabled = ram.map(|r| ram_tuning(r).thp_enabled).unwrap_or("madvise");
    vec![
        (
            "/sys/kernel/mm/transparent_hugepage/defrag",
            "defer+madvise",
        ),
        ("/sys/kernel/mm/transparent_hugepage/enabled", thp_enabled),
        (
            "/sys/kernel/mm/transparent_hugepage/hugepages-64kB/enabled",
            "always",
        ),
        (
            "/sys/kernel/mm/transparent_hugepage/hugepages-16kB/enabled",
            "inherit",
        ),
        (
            "/sys/kernel/mm/transparent_hugepage/khugepaged/max_ptes_none",
            "0",
        ),
        ("/sys/kernel/mm/lru_gen/min_ttl_ms", "1000"),
    ]
}

pub fn mm_tmpfiles_text(ram: Option<u64>, entries: &[(&str, &str)]) -> Vec<u8> {
    let ram_desc = ram
        .map(gib)
        .unwrap_or_else(|| "unknown (defaulting THP to madvise)".to_string());
    let mut lines = vec![
        MARK.to_string(),
        format!("# Linux 6.17-7.0 THP, mTHP, and MGLRU defaults for RAM: {ram_desc}."),
        "# Uses w! so absent sysfs nodes on older kernels are ignored cleanly.".to_string(),
        format!("# Remove: {UNDO}"),
    ];
    for (path, val) in entries {
        lines.push(format!("w! {path} - - - - {val}"));
    }
    format!("{}\n", lines.join("\n")).into_bytes()
}

pub fn io_scheduler_rules_text() -> Vec<u8> {
    format!(
        "{MARK}\n\
         # Block I/O schedulers: NVMe = none, SATA SSD (non-rotational) = mq-deadline, HDD (rotational) = bfq.\n\
         # Remove: {UNDO}\n\
         ACTION==\"add|change\", SUBSYSTEM==\"block\", KERNEL==\"nvme[0-9]*n[0-9]*\", TEST==\"queue/scheduler\", ATTR{{queue/scheduler}}=\"none\"\n\
         ACTION==\"add|change\", SUBSYSTEM==\"block\", KERNEL==\"sd[a-z]*\", ATTR{{queue/rotational}}==\"0\", TEST==\"queue/scheduler\", ATTR{{queue/scheduler}}=\"mq-deadline\"\n\
         ACTION==\"add|change\", SUBSYSTEM==\"block\", KERNEL==\"sd[a-z]*\", ATTR{{queue/rotational}}==\"1\", TEST==\"queue/scheduler\", ATTR{{queue/scheduler}}=\"bfq\"\n"
    )
    .into_bytes()
}

pub fn hid_pm_rules_text() -> Vec<u8> {
    format!(
        "{MARK}\n\
         # Disable USB autosuspend strictly for USB HID input devices (class 03) so high-polling mice and\n\
         # keyboards never stall on resume, while keeping autosuspend active for non-HID USB devices.\n\
         # Remove: {UNDO}\n\
         ACTION==\"add|change\", SUBSYSTEM==\"usb\", ATTR{{bInterfaceClass}}==\"03\", TEST==\"../power/control\", ATTR{{../power/control}}=\"on\"\n"
    )
    .into_bytes()
}

pub fn zram_text(zstd: Option<bool>, ram: Option<u64>) -> Vec<u8> {
    let zram_size = ram
        .map(|r| ram_tuning(r).zram_size)
        .unwrap_or("min(ram, 8192)");
    let mut lines = vec![
        MARK.to_string(),
        format!(
            "# Compressed swap in RAM: zram-size = {zram_size} caps zram metadata overhead on large-RAM"
        ),
        "# systems while giving ample compressed swap. Read by systemd's zram generator at start."
            .to_string(),
    ];
    if zstd == Some(true) {
        lines.push(
            "# compression-algorithm = zstd: the target's kernel has it (better ratio than the default)."
                .to_string(),
        );
    } else {
        lines.push(
            "# The kernel's default compression is used (zstd was not found in the target's kernel)."
                .to_string(),
        );
    }
    lines.push(format!("# Remove: {UNDO}"));
    lines.push("[zram0]".to_string());
    lines.push(format!("zram-size = {zram_size}"));
    if zstd == Some(true) {
        lines.push("compression-algorithm = zstd".to_string());
    }
    format!("{}\n", lines.join("\n")).into_bytes()
}

pub fn coredump_text() -> Vec<u8> {
    format!(
        "{MARK}\n\
         # Crash dumps of programs take at most {COREDUMP_MAX} on disk (systemd-coredump removes the oldest first), so\n\
         # a program that crashes over and over cannot fill the disk.\n\
         # Remove: {UNDO}\n\
         [Coredump]\n\
         MaxUse={COREDUMP_MAX}\n"
    )
    .into_bytes()
}

pub fn nv_condition_text(unit: &str) -> Vec<u8> {
    format!(
        "{MARK}\n\
         # {unit} starts only where NVIDIA's driver drives a graphics card ({NV_CONDITION} has an entry): on a\n\
         # computer without one (or with the driver not loaded) it is skipped instead of failing.\n\
         # Remove: {UNDO}\n\
         [Unit]\n\
         ConditionPathExists={NV_CONDITION}\n"
    )
    .into_bytes()
}

pub fn nv_wait_text() -> Vec<u8> {
    format!(
        "{MARK}\n\
         # At boot the persistence daemon can start before the driver's device files (/dev/nvidiactl,\n\
         # /dev/nvidiaN) exist and fail once (\"Failed to query NVIDIA devices\"). Wait for them up to 10 s;\n\
         # after that it starts as before.\n\
         # Remove: {UNDO}\n\
         [Service]\n\
         ExecStartPre=/bin/sh -c 'i=0; until [ -e /dev/nvidiactl ] && ls /dev/nvidia[0-9]* >/dev/null 2>&1; do [ $$i -ge 50 ] && exit 0; sleep 0.2; i=$$((i+1)); done; exit 0'\n"
    )
    .into_bytes()
}

pub fn firstboot_script_path(root: &str) -> &'static str {
    if at(root, FIRSTBOOT_PACKAGED).is_file() {
        FIRSTBOOT_PACKAGED
    } else {
        FIRSTBOOT_SCRIPT
    }
}

pub fn firstboot_unit_text(script: &str, mark: Option<&str>, undo: Option<&str>) -> Vec<u8> {
    let mut head = vec![
        mark.unwrap_or(MARK).to_string(),
        "# gpu-manager once at the first start and again when the graphics cards change, before the display".to_string(),
        "# manager. It never holds up or fails the start: the script gives gpu-manager at most 60 s and always".to_string(),
        "# exits 0, the unit itself is stopped after 90 s, and the display manager only wants it.".to_string(),
    ];
    if let Some(u) = undo {
        head.push(format!("# Remove: {u}"));
    }
    format!(
        "{}\n\
         [Unit]\n\
         Description=Graphics detection at the first start and after a graphics card change\n\
         Before=display-manager.service\n\
         ConditionPathExists={GPU_MANAGER}\n\n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart=-/bin/sh {script}\n\
         TimeoutStartSec=90\n\
         StandardOutput=journal\n\n\
         [Install]\n\
         WantedBy=display-manager.service\n",
        head.join("\n")
    )
    .into_bytes()
}

fn zram_plan(root: &str, ram: Option<u64>) -> (DistroPart, bool, String) {
    let mut p = DistroPart::empty("zram", format!("Compressed swap in RAM ({ZRAM})"));
    let own = at(root, ZRAM).exists()
        && !read_text(&at(root, ZRAM))
            .unwrap_or_default()
            .contains(MARK);
    let extra = conf_files(root, None, "/etc/systemd/zram-generator.conf.d");
    if own || !extra.is_empty() {
        let which = if own { ZRAM } else { extra[0].as_str() };
        p.why = format!("the target has its own zram configuration ({which}): left alone");
        let why = p.why.clone();
        return (p, true, why);
    }
    if !has_zram_generator(root) {
        p.why = "systemd's zram generator is not installed in the target: nothing to configure"
            .to_string();
        return (p, false, "the zram generator is not installed".to_string());
    }
    let zstd = zstd_in_kernel(root);
    let zram_size = ram
        .map(|r| ram_tuning(r).zram_size)
        .unwrap_or("min(ram, 8192)");
    p.install = true;
    p.why = match zstd {
        Some(true) => format!("zram-size = {zram_size}, compression zstd"),
        Some(false) => format!(
            "zram-size = {zram_size} (kernel default compression: zstd not in the target's kernel)"
        ),
        None => format!("zram-size = {zram_size} (kernel default compression: zstd not found)"),
    };
    p.files.push(PlannedFile {
        dest: ZRAM.to_string(),
        data: zram_text(zstd, ram),
        mode: 0o644,
    });
    (p, true, "configured here".to_string())
}

fn memory_plans(root: &str, v: &DistroValues, zram_configured: bool, zram_src: &str) -> DistroPart {
    let mut p = DistroPart::empty(
        "memory",
        format!("Memory, kernel, and network defaults scaled to RAM ({MEMORY})"),
    );
    let Some(ram) = v.ram_bytes else {
        p.why = "the RAM size is not known (no --ram-bytes, no /proc/meminfo): not written"
            .to_string();
        return p;
    };
    let t = ram_tuning(ram);
    let disk_swap = has_disk_swap(root);
    let swappiness = if disk_swap {
        t.swappiness_disk
    } else {
        t.swappiness_zram
    };

    let mut desired: Vec<(&str, String)> = vec![
        ("vm.min_free_kbytes", t.min_free_kbytes.to_string()),
        (
            "vm.watermark_scale_factor",
            t.watermark_scale_factor.to_string(),
        ),
        (
            "vm.watermark_boost_factor",
            t.watermark_boost_factor.to_string(),
        ),
    ];
    if zram_configured || disk_swap {
        desired.push(("vm.swappiness", swappiness.to_string()));
    } else {
        p.notes.push(format!(
            "vm.swappiness: no zram or disk swap on the target ({zram_src}): the kernel default stays"
        ));
    }
    if zram_configured {
        desired.push(("vm.page-cluster", "0".to_string()));
    } else {
        p.notes.push(format!(
            "vm.page-cluster: no zram on the target ({zram_src}): the kernel default stays"
        ));
    }
    desired.extend([
        ("vm.dirty_bytes", t.dirty_bytes.to_string()),
        (
            "vm.dirty_background_bytes",
            t.dirty_background_bytes.to_string(),
        ),
        ("vm.vfs_cache_pressure", t.vfs_cache_pressure.to_string()),
        (
            "vm.compaction_proactiveness",
            t.compaction_proactiveness.to_string(),
        ),
        ("vm.max_map_count", t.max_map_count.to_string()),
        ("kernel.split_lock_mitigate", "0".to_string()),
        ("kernel.nmi_watchdog", "0".to_string()),
        ("net.core.default_qdisc", "fq".to_string()),
        ("net.ipv4.tcp_congestion_control", "bbr".to_string()),
    ]);

    let mut entries: Vec<(&str, String)> = Vec::new();
    for (key, val) in desired {
        if let Some((file, line)) = sysctl_own(root, key) {
            p.notes.push(format!(
                "{key}: the target sets it itself ({file}: {line}): left alone"
            ));
        } else {
            entries.push((key, val));
        }
    }
    if entries.is_empty() {
        p.why = format!("nothing to set: {}", p.notes.join("; "));
        return p;
    }
    p.install = true;
    let kib = t.min_free_kbytes;
    let tag = if kib == MIN_FREE_FLOOR {
        " (the floor)"
    } else if kib == MIN_FREE_CAP {
        " (the cap)"
    } else {
        " (1 %)"
    };
    p.why = format!(
        "RAM {} ({}): vm.min_free_kbytes = {kib} KiB{tag}, watermark_scale = {}, dirty = {} MiB",
        gib(ram),
        v.ram_from,
        t.watermark_scale_factor,
        t.dirty_bytes / MIB,
    );
    if entries.iter().any(|(k, _)| *k == "vm.swappiness") {
        let mode = if disk_swap { "disk swap" } else { "zram" };
        p.why.push_str(&format!(", vm.swappiness = {swappiness} ({mode})"));
    }
    p.files.push(PlannedFile {
        dest: MEMORY.to_string(),
        data: memory_text(ram, &entries, ZRAM, disk_swap),
        mode: 0o644,
    });
    p
}

fn tmpfiles_line_matches(line: &str, sysfs_path: &str) -> bool {
    let s = line.trim_start();
    if s.is_empty() || s.starts_with('#') || s.starts_with(';') {
        return false;
    }
    s.split_whitespace().nth(1) == Some(sysfs_path)
}

fn mm_tmpfiles_plan(root: &str, v: &DistroValues) -> DistroPart {
    let mut p = DistroPart::empty(
        "mm-tmpfiles",
        format!("THP, mTHP, and MGLRU defaults ({MM_TMPFILES})"),
    );
    let files = conf_files(root, None, "/etc/tmpfiles.d");
    let mut entries = Vec::new();
    for (path, val) in mm_tmpfiles_entries(v.ram_bytes) {
        if let Some((file, line)) =
            own_setting_match(root, &files, &[MM_TMPFILES], |ln| {
                tmpfiles_line_matches(ln, path)
            })
        {
            p.notes.push(format!(
                "{path}: the target sets it itself ({file}: {line}): left alone"
            ));
        } else {
            entries.push((path, val));
        }
    }
    if entries.is_empty() {
        p.why = format!("nothing to set: {}", p.notes.join("; "));
        return p;
    }
    let thp_mode = v
        .ram_bytes
        .map(|r| ram_tuning(r).thp_enabled)
        .unwrap_or("madvise");
    p.install = true;
    p.why = format!(
        "THP {thp_mode} (defrag defer+madvise), mTHP 64kB=always/16kB=inherit, MGLRU min_ttl_ms=1000"
    );
    p.files.push(PlannedFile {
        dest: MM_TMPFILES.to_string(),
        data: mm_tmpfiles_text(v.ram_bytes, &entries),
        mode: 0o644,
    });
    p
}

fn io_scheduler_plan(root: &str) -> DistroPart {
    let mut p = DistroPart::empty(
        "io-scheduler",
        format!("Block I/O scheduler udev rules ({IO_SCHED_RULES})"),
    );
    let files = rules_files(root, "/etc/udev/rules.d");
    if let Some((file, line)) = own_setting_match(root, &files, &[IO_SCHED_RULES], |ln| {
        let s = ln.trim_start();
        !s.starts_with('#') && s.contains("queue/scheduler")
    }) {
        p.why = format!("the target sets I/O schedulers itself ({file}: {line}): left alone");
        return p;
    }
    if at(root, IO_SCHED_RULES).exists()
        && !read_text(&at(root, IO_SCHED_RULES))
            .unwrap_or_default()
            .contains(MARK)
    {
        p.why = format!("the target has its own {IO_SCHED_RULES}: left alone");
        return p;
    }
    p.install = true;
    p.why = "NVMe = none, SATA SSD = mq-deadline, HDD = bfq".to_string();
    p.files.push(PlannedFile {
        dest: IO_SCHED_RULES.to_string(),
        data: io_scheduler_rules_text(),
        mode: 0o644,
    });
    p
}

fn hid_pm_plan(root: &str) -> DistroPart {
    let mut p = DistroPart::empty(
        "hid-pm",
        format!("USB HID no-autosuspend udev rule ({HID_PM_RULES})"),
    );
    let files = rules_files(root, "/etc/udev/rules.d");
    if let Some((file, line)) = own_setting_match(root, &files, &[HID_PM_RULES], |ln| {
        let s = ln.trim_start();
        !s.starts_with('#') && s.contains("bInterfaceClass") && s.contains("power/control")
    }) {
        p.why = format!("the target configures USB HID power itself ({file}: {line}): left alone");
        return p;
    }
    if at(root, HID_PM_RULES).exists()
        && !read_text(&at(root, HID_PM_RULES))
            .unwrap_or_default()
            .contains(MARK)
    {
        p.why = format!("the target has its own {HID_PM_RULES}: left alone");
        return p;
    }
    p.install = true;
    p.why = "USB HID (bInterfaceClass==03) power/control=on".to_string();
    p.files.push(PlannedFile {
        dest: HID_PM_RULES.to_string(),
        data: hid_pm_rules_text(),
        mode: 0o644,
    });
    p
}

fn coredump_plan(root: &str) -> DistroPart {
    let mut p = DistroPart::empty(
        "coredump",
        format!("Crash dumps take at most {COREDUMP_MAX} ({COREDUMP})"),
    );
    let files = conf_files(
        root,
        Some("/etc/systemd/coredump.conf"),
        "/etc/systemd/coredump.conf.d",
    );
    if let Some((file, line)) = own_setting_match(root, &files, &[COREDUMP], |line| {
        let s = line.trim_start();
        s.split_once('=')
            .map(|(k, _)| k.trim() == "MaxUse")
            .unwrap_or(false)
    }) {
        p.why = format!("the target sets it itself ({file}: {line}): left alone");
        return p;
    }
    p.install = true;
    p.why = format!("MaxUse={COREDUMP_MAX}");
    p.files.push(PlannedFile {
        dest: COREDUMP.to_string(),
        data: coredump_text(),
        mode: 0o644,
    });
    p
}

fn nvidia_plan(root: &str) -> DistroPart {
    let mut p = DistroPart::empty(
        "nvidia",
        format!("NVIDIA units start only with the driver (ConditionPathExists={NV_CONDITION})"),
    );
    let found: Vec<(&str, String)> = NV_UNITS
        .iter()
        .filter_map(|u| unit_file(root, u).map(|f| (*u, f)))
        .collect();
    if found.is_empty() {
        p.why = "no NVIDIA unit in the target (not the NVIDIA variant): nothing to do".to_string();
        return p;
    }
    for (unit, f) in &found {
        let d = format!("/etc/systemd/system/{unit}.d");
        let mut check_files = vec![f.clone()];
        check_files.extend(dropins(root, unit));
        let skip_cond = format!("{d}/{NV_DROPIN}");
        let own = own_setting_match(root, &check_files, &[skip_cond.as_str()], |line| {
            let s = line.trim_start();
            if let Some((k, v)) = s.split_once('=') {
                if k.trim() == "ConditionPathExists" {
                    let v = v.trim().trim_start_matches('|');
                    return v.starts_with("/proc/driver/nvidia");
                }
            }
            false
        });
        if let Some((file, _)) = own {
            p.notes
                .push(format!("{unit}: already conditional ({file}): left alone"));
        } else {
            p.files.push(PlannedFile {
                dest: skip_cond,
                data: nv_condition_text(unit),
                mode: 0o644,
            });
        }
        if *unit == "nvidia-persistenced.service" {
            let skip_wait = format!("{d}/{NV_WAIT}");
            let wait = own_setting_match(root, &check_files, &[skip_wait.as_str()], |line| {
                let s = line.trim_start();
                if let Some((k, v)) = s.split_once('=') {
                    return k.trim() == "ExecStartPre" && v.contains("/dev/nvidiactl");
                }
                false
            });
            if let Some((file, _)) = wait {
                p.notes.push(format!(
                    "{unit}: already waits for the device files ({file}): left alone"
                ));
            } else {
                p.files.push(PlannedFile {
                    dest: skip_wait,
                    data: nv_wait_text(),
                    mode: 0o644,
                });
            }
        }
    }
    if p.files.is_empty() {
        p.why = format!("every NVIDIA unit is already set up: {}", p.notes.join("; "));
        return p;
    }
    p.install = true;
    p.why = format!(
        "NVIDIA units in the target: {}",
        found.iter().map(|(u, _)| *u).collect::<Vec<_>>().join(", ")
    );
    p.notes.push(
        "Takes effect at the next start of the installed system (systemd reads drop-ins at boot)."
            .to_string(),
    );
    p
}

fn firstboot_plan(root: &str) -> DistroPart {
    let mut p = DistroPart::empty(
        "gpu-firstboot",
        "gpu-manager once at the first start and after a graphics change (nfua-gpu-firstboot.service)"
            .to_string(),
    );
    if !at(root, GPU_MANAGER).exists() {
        p.why = "gpu-manager is not installed in the target: nothing to run".to_string();
        return p;
    }
    p.install = true;
    p.why = format!("{GPU_MANAGER} is installed in the target");
    let script = firstboot_script_path(root);
    if script == FIRSTBOOT_SCRIPT {
        p.files.push(PlannedFile {
            dest: FIRSTBOOT_SCRIPT.to_string(),
            data: plan::FIRSTBOOT_WRAPPER_BYTES.to_vec(),
            mode: 0o755,
        });
    } else {
        p.notes.push(format!(
            "The unit runs the package nfua-hwsetup's script {script} (no copy is written)."
        ));
    }
    p.files.push(PlannedFile {
        dest: FIRSTBOOT_UNIT.to_string(),
        data: firstboot_unit_text(script, None, Some(UNDO)),
        mode: 0o644,
    });
    p.links
        .push((FIRSTBOOT_LINK.to_string(), FIRSTBOOT_UNIT.to_string()));
    let st = stock_gpu_manager(root);
    if st == "enabled" {
        p.notes.push(
            "The distribution's own gpu-manager.service is enabled in the target: it runs gpu-manager at \
             every start and notices card changes itself, so this one-shot never runs it a second \
             time; it only keeps the graphics card fingerprint (and runs gpu-manager itself if that \
             unit is later disabled or its own conditions keep it from running)."
                .to_string(),
        );
    } else {
        p.notes.push(format!(
            "The distribution's own gpu-manager.service is {st} in the target: this one-shot runs \
             gpu-manager at the first start and after a graphics card change."
        ));
    }
    p
}

fn regdom_plan(root: &str, v: &DistroValues) -> DistroPart {
    let mut p = DistroPart::empty("regdomain", format!("Wi-Fi country ({REGDOM})"));
    let (code, where_in) = regdom::configured(root);
    if let (Some(c), Some(w)) = (code, where_in) {
        if w != REGDOM {
            p.why = format!("the target sets the country itself ({w}: {c}): left alone");
            return p;
        }
    }
    let Some(ref country) = v.country else {
        p.why = format!("no country found: {}", v.country_from);
        return p;
    };
    p.install = true;
    p.why = format!("{country} from {}", v.country_from);
    if let Ok(text) = regdom::modprobe_text(country, &v.country_from) {
        p.files.push(PlannedFile {
            dest: REGDOM.to_string(),
            data: text.into_bytes(),
            mode: 0o644,
        });
    }
    p.notes.push(
        "A module option (cfg80211 ieee80211_regdom): read whenever the wireless core loads, with \
         every driver that follows the kernel's rules, no daemon needed. Changed later in Network \
         Settings > Wi-Fi (the Hardware setup helper)."
            .to_string(),
    );
    p
}

fn grub_state_root(root: &str) -> GrubState {
    let default = read_text(&at(root, plan::GRUB_DEFAULT));
    let mut dropins = BTreeMap::new();
    let mut names: Vec<String> = fs::read_dir(at(root, plan::GRUB_D))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".cfg"))
        .collect();
    names.sort();
    for n in names {
        let txt = read_text(&at(root, &format!("{}/{n}", plan::GRUB_D))).unwrap_or_default();
        dropins.insert(n, txt);
    }
    let has_grub = default.is_some()
        || plan::GRUB_PROGRAMS.iter().any(|x| at(root, x).exists());
    let name_now = plan::grub_name_now(default.as_deref().unwrap_or(""), &dropins);
    GrubState {
        has_grub,
        dropins,
        name_now,
    }
}

fn distributor_plan(root: &str) -> DistroPart {
    let g = grub_state_root(root);
    let dp = plan::distributor_plan(Some(&g), UNDO, false, Some(MARK));
    let mut notes = dp.notes;
    if dp.install {
        notes.push(
            "The installer's boot loader step (grub-mkconfig) writes the boot menu after this step."
                .to_string(),
        );
    }
    DistroPart {
        id: dp.id,
        title: dp.title,
        install: dp.install,
        why: dp.why,
        notes,
        files: dp.files,
        links: Vec::new(),
    }
}

pub fn plan_all(root: &str, v: &DistroValues) -> Vec<DistroPart> {
    let (zp, zram_on, zram_src) = zram_plan(root, v.ram_bytes);
    vec![
        memory_plans(root, v, zram_on, &zram_src),
        mm_tmpfiles_plan(root, v),
        zp,
        io_scheduler_plan(root),
        hid_pm_plan(root),
        coredump_plan(root),
        nvidia_plan(root),
        firstboot_plan(root),
        regdom_plan(root, v),
        distributor_plan(root),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DistroFileRec {
    pub sha: String,
    pub backup: Option<String>,
    pub part: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DistroRecord {
    #[serde(default)]
    pub files: BTreeMap<String, DistroFileRec>,
    #[serde(default)]
    pub links: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Value>,
}

pub fn read_record(root: &str) -> Option<DistroRecord> {
    let text = read_text(&at(root, RECORD))?;
    serde_json::from_str(&text).ok()
}

pub fn atomic_write(root: &str, dest: &str, data: &[u8], mode: u32) -> std::io::Result<()> {
    let p = at(root, dest);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.nfua-{}", p.display(), std::process::id()));
    let res = (|| -> std::io::Result<()> {
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(data)?;
            f.sync_all()?;
        }
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(&tmp, &p)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

pub fn copy_in_root(root: &str, src: &str, dest: &str, backup: bool) -> std::io::Result<()> {
    let d = at(root, dest);
    if let Some(parent) = d.parent() {
        fs::create_dir_all(parent)?;
        if backup {
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            let bk_top = at(root, BACKUP_DIR);
            if bk_top.is_dir() {
                let _ = fs::set_permissions(&bk_top, fs::Permissions::from_mode(0o700));
            }
        }
    }
    fs::copy(at(root, src), &d)?;
    Ok(())
}

pub fn apply(
    root: &str,
    parts: &[DistroPart],
    v: &DistroValues,
    dry: bool,
    out: &mut dyn FnMut(&str),
) -> std::io::Result<()> {
    let mut rec = read_record(root).unwrap_or_default();
    let stamp = sha256::now_stamp();
    let mut changed = false;

    for p in parts {
        if !p.install {
            continue;
        }
        out(&format!("{}:", p.id));
        for f in &p.files {
            let cur = read_bytes(&at(root, &f.dest));
            let entry = rec.files.get(&f.dest).cloned();
            if cur.as_deref() == Some(f.data.as_slice()) {
                out(&format!("  {} is current", f.dest));
                rec.files.insert(
                    f.dest.clone(),
                    DistroFileRec {
                        sha: sha256::sha256_hex(&f.data),
                        backup: entry.and_then(|e| e.backup),
                        part: p.id.clone(),
                    },
                );
                continue;
            }
            let mut backup = entry.as_ref().and_then(|e| e.backup.clone());
            let differs = match (&cur, &entry) {
                (Some(bytes), Some(e)) => sha256::sha256_hex(bytes) != e.sha,
                (Some(_), None) => true,
                (None, _) => false,
            };
            if differs {
                let bk = format!("{BACKUP_DIR}/{stamp}/{}", f.dest.trim_start_matches('/'));
                out(&format!(
                    "  {}copy {} to {bk}",
                    if dry { "would " } else { "" },
                    f.dest
                ));
                if !dry {
                    copy_in_root(root, &f.dest, &bk, true)?;
                }
                backup = Some(bk);
            }
            out(&format!(
                "  {}write {} ({:o})",
                if dry { "would " } else { "" },
                f.dest,
                f.mode
            ));
            if !dry {
                atomic_write(root, &f.dest, &f.data, f.mode)?;
                changed = true;
            }
            rec.files.insert(
                f.dest.clone(),
                DistroFileRec {
                    sha: sha256::sha256_hex(&f.data),
                    backup,
                    part: p.id.clone(),
                },
            );
        }
        for (link, target) in &p.links {
            let lp = at(root, link);
            let is_cur = fs::symlink_metadata(&lp)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
                && fs::read_link(&lp)
                    .map(|t| t == Path::new(target))
                    .unwrap_or(false);
            if is_cur {
                out(&format!("  {link} is current"));
            } else {
                out(&format!(
                    "  {}link {link} -> {target}",
                    if dry { "would " } else { "" }
                ));
                if !dry {
                    if let Some(parent) = lp.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    if fs::symlink_metadata(&lp).is_ok() {
                        fs::remove_file(&lp)?;
                    }
                    std::os::unix::fs::symlink(target, &lp)?;
                    changed = true;
                }
            }
            rec.links.insert(link.clone(), target.clone());
        }
    }

    if !dry && (changed || !rec.files.is_empty()) {
        rec.time = Some(sha256::now_ymd_hms());
        rec.values = Some(serde_json::json!({
            "ram_bytes": v.ram_bytes,
            "locale": v.locale,
            "timezone": v.timezone,
            "country": v.country,
        }));
        let json = format!(
            "{}\n",
            serde_json::to_string_pretty(&rec)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
        );
        atomic_write(root, RECORD, json.as_bytes(), 0o644)?;
    }
    Ok(())
}

pub fn undo(root: &str, dry: bool, out: &mut dyn FnMut(&str)) -> std::io::Result<i32> {
    let Some(rec) = read_record(root) else {
        out(&format!(
            "install.py --distro --undo: nothing was written into {root} by this mode (no {RECORD}); nothing changed"
        ));
        return Ok(0);
    };
    if rec.files.is_empty() && rec.links.is_empty() {
        out(&format!(
            "install.py --distro --undo: nothing was written into {root} by this mode (no {RECORD}); nothing changed"
        ));
        return Ok(0);
    }
    let mut left: BTreeMap<String, DistroFileRec> = BTreeMap::new();
    for (dest, e) in &rec.files {
        let cur = read_bytes(&at(root, dest));
        if let Some(ref bytes) = cur {
            if sha256::sha256_hex(bytes) != e.sha {
                out(&format!("  {dest} was changed since it was written: left alone"));
                left.insert(dest.clone(), e.clone());
                continue;
            }
        }
        if let Some(ref bk) = e.backup {
            if at(root, bk).exists() {
                out(&format!(
                    "  {}put back {dest} from {bk}",
                    if dry { "would " } else { "" }
                ));
                if !dry {
                    copy_in_root(root, bk, dest, false)?;
                }
                continue;
            }
        }
        if cur.is_some() {
            out(&format!(
                "  {}remove {dest}",
                if dry { "would " } else { "" }
            ));
            if !dry {
                let _ = fs::remove_file(at(root, dest));
            }
        }
    }
    for (link, target) in &rec.links {
        let lp = at(root, link);
        if fs::symlink_metadata(&lp)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
            && fs::read_link(&lp)
                .map(|t| t == Path::new(target))
                .unwrap_or(false)
        {
            out(&format!(
                "  {}remove {link}",
                if dry { "would " } else { "" }
            ));
            if !dry {
                let _ = fs::remove_file(&lp);
            }
        }
    }
    if !dry {
        if !left.is_empty() {
            let new_rec = DistroRecord {
                files: left,
                links: BTreeMap::new(),
                time: None,
                values: None,
            };
            let json = format!(
                "{}\n",
                serde_json::to_string_pretty(&new_rec)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
            );
            atomic_write(root, RECORD, json.as_bytes(), 0o644)?;
        } else {
            let _ = fs::remove_file(at(root, RECORD));
        }
    }
    out(&format!(
        "Done{}.",
        if dry { " (dry run: nothing changed)" } else { "" }
    ));
    Ok(0)
}

pub fn as_json(root: &str, v: &DistroValues, parts: &[DistroPart], refused: Option<&str>) -> Value {
    let parts_json: Vec<Value> = parts
        .iter()
        .map(|p| {
            let files: Vec<Value> = p
                .files
                .iter()
                .map(|f| {
                    serde_json::json!({
                        "path": f.dest,
                        "mode": format!("{:o}", f.mode),
                        "text": String::from_utf8_lossy(&f.data),
                    })
                })
                .collect();
            let links: Vec<Value> = p
                .links
                .iter()
                .map(|(l, t)| serde_json::json!({"path": l, "target": t}))
                .collect();
            serde_json::json!({
                "id": p.id,
                "title": p.title,
                "install": p.install,
                "why": p.why,
                "notes": p.notes,
                "files": files,
                "links": links,
            })
        })
        .collect();
    serde_json::json!({
        "target": root,
        "refused": refused,
        "values": v,
        "parts": parts_json,
    })
}

pub struct DistroOpts<'a> {
    pub target: Option<&'a str>,
    pub ram: Option<u64>,
    pub locale: Option<&'a str>,
    pub timezone: Option<&'a str>,
    pub dry: bool,
    pub js: bool,
    pub do_undo: bool,
}

pub fn main_distro(
    opts: DistroOpts<'_>,
    env: &EnvMap,
    out: &mut dyn FnMut(&str),
) -> i32 {
    let DistroOpts { target, ram, locale, timezone, dry, js, do_undo } = opts;
    if let Some(why) = target_problem(target, env) {
        if js {
            let payload = serde_json::json!({
                "target": target,
                "refused": format!("install.py --distro: {why}"),
            });
            out(&serde_json::to_string_pretty(&payload).unwrap_or_default());
        } else {
            out(&format!("install.py --distro: {why}"));
        }
        return 2;
    }
    let root = realpath(Path::new(target.unwrap()))
        .to_string_lossy()
        .into_owned();
    if do_undo {
        if !dry {
            if let Some(why) = write_problem(&root, env) {
                out(&why);
                return 2;
            }
        }
        return match undo(&root, dry, out) {
            Ok(rc) => rc,
            Err(e) => {
                out(&format!("install.py --distro --undo: {e}"));
                1
            }
        };
    }
    let v = values(&root, ram, locale, timezone, env);
    let parts = plan_all(&root, &v);
    if js {
        let payload = as_json(&root, &v, &parts, None);
        out(&serde_json::to_string_pretty(&payload).unwrap_or_default());
        return 0;
    }
    out(&format!("Target: {root}"));
    out(&format!(
        "RAM: {} ({})",
        v.ram_bytes.map(gib).unwrap_or_else(|| "unknown".to_string()),
        v.ram_from
    ));
    out(&format!(
        "Locale: {} ({}); time zone: {} ({})",
        v.locale.as_deref().unwrap_or("not set"),
        v.locale_from,
        v.timezone.as_deref().unwrap_or("not set"),
        v.timezone_from
    ));
    out(&format!(
        "Wi-Fi country: {} ({})",
        v.country.as_deref().unwrap_or("world rules"),
        v.country_from
    ));
    for p in &parts {
        out(&format!(
            "[{}] {}",
            if p.install { "install" } else { "skip" },
            p.title
        ));
        out(&format!("    why: {}", p.why));
        for t in &p.notes {
            out(&format!("    note: {t}"));
        }
    }
    if !parts.iter().any(|p| p.install) {
        out(&format!("\nNothing to write into {root}."));
        return 0;
    }
    if !dry {
        if let Some(why) = write_problem(&root, env) {
            out(&why);
            return 2;
        }
    }
    out(&format!(
        "\nWriting{} into {root}:",
        if dry { " (dry run: nothing changes)" } else { "" }
    ));
    if let Err(e) = apply(&root, &parts, &v, dry, out) {
        out(&format!(
            "install.py --distro: could not write into {root}: {e}; stopped"
        ));
        return 1;
    }
    out(&format!(
        "Done{}. Undo: install.py --distro --target {root} --undo",
        if dry { " (dry run: nothing changed)" } else { "" }
    ));
    0
}
