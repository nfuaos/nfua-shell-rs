//! Tab 4: Storage, Memory & Packages + 3-tier RAM Diagnostics (MCE/EDAC/Dual-channel/XMP, Live mmap Test, Boot memtest86+).

use crate::{safety, sysroot};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::CString;
use std::path::Path;
use std::process::Command;

fn which_exists(bin: &str) -> bool {
    let path_env = env::var("PATH").unwrap_or_default();
    for dir in path_env.split(':') {
        if !dir.is_empty() && Path::new(dir).join(bin).is_file() {
            return true;
        }
    }
    false
}

fn shlex_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DiskSpace {
    pub mount: String,
    pub total_gb: f64,
    pub free_gb: f64,
    pub free_mb: u64,
    pub used_pct: f64,
}

pub fn disk_space(mount_point: &str) -> Option<DiskSpace> {
    let p = sysroot::path(mount_point);
    if !p.exists() {
        return None;
    }
    let cpath = CString::new(p.to_string_lossy().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    let frsize = st.f_frsize as u128;
    let total = (st.f_blocks as u128).saturating_mul(frsize);
    let avail = (st.f_bavail as u128).saturating_mul(frsize);
    let used = total.saturating_sub(avail);
    let pct = if total > 0 {
        ((used as f64 / total as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    };
    let gb = (1024.0_f64).powi(3);
    Some(DiskSpace {
        mount: mount_point.to_string(),
        total_gb: ((total as f64 / gb) * 100.0).round() / 100.0,
        free_gb: ((avail as f64 / gb) * 100.0).round() / 100.0,
        free_mb: (avail / (1024 * 1024)) as u64,
        used_pct: pct,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct NtfsRoMount {
    pub device: String,
    pub mount: String,
    pub fs: String,
}

fn read_ntfs_ro() -> Vec<NtfsRoMount> {
    let raw = sysroot::read_text("/proc/mounts").unwrap_or_default();
    let mut out = Vec::new();
    for line in raw.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 4 && matches!(cols[2], "ntfs" | "ntfs3" | "fuseblk") {
            if cols[3].split(',').any(|o| o == "ro") {
                out.push(NtfsRoMount {
                    device: cols[0].to_string(),
                    mount: cols[1].to_string(),
                    fs: cols[2].to_string(),
                });
            }
        }
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct NvmeDevice {
    pub name: String,
    pub model: String,
    pub firmware: String,
    pub state: String,
}

fn nvme_sysfs() -> Vec<NvmeDevice> {
    let mut out = Vec::new();
    for name in sysroot::listdir("/sys/class/nvme") {
        let base = format!("/sys/class/nvme/{name}");
        let model = sysroot::read_text(&format!("{base}/model")).unwrap_or_else(|| name.clone());
        let fw = sysroot::read_text(&format!("{base}/firmware_rev")).unwrap_or_default();
        let state = sysroot::read_text(&format!("{base}/state")).unwrap_or_else(|| "unknown".into());
        out.push(NvmeDevice {
            name,
            model,
            firmware: fw,
            state,
        });
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct SmartItem {
    pub device: String,
    pub healthy: bool,
    pub wear: String,
}

fn smart_summary(run_smart: bool) -> Vec<SmartItem> {
    if !run_smart || sysroot::is_mocked() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if which_exists("udisksctl") {
        if let Ok(res) = Command::new("udisksctl").arg("dump").output() {
            if res.status.success() {
                let text = String::from_utf8_lossy(&res.stdout);
                let mut cur_model = String::new();
                let mut cur_dev = String::new();
                let mut cur_smart: Option<bool> = None;
                for line in text.lines() {
                    let s = line.trim();
                    if s.starts_with("/org/freedesktop/UDisks2/drives/") {
                        if !cur_dev.is_empty() {
                            if let Some(healthy) = cur_smart {
                                out.push(SmartItem {
                                    device: cur_dev.clone(),
                                    healthy,
                                    wear: "—".into(),
                                });
                            }
                        }
                        cur_model.clear();
                        cur_dev.clear();
                        cur_smart = None;
                    } else if let Some(rhs) = s.strip_prefix("Model:") {
                        cur_model = rhs.trim().to_string();
                    } else if let Some(rhs) = s.strip_prefix("Id:") {
                        cur_dev = if !cur_model.is_empty() {
                            cur_model.clone()
                        } else {
                            rhs.trim().to_string()
                        };
                    } else if let Some(rhs) = s.strip_prefix("SmartFailing:") {
                        cur_smart = Some(rhs.trim().eq_ignore_ascii_case("false"));
                    } else if let Some(rhs) = s.strip_prefix("SmartEnabled:") {
                        if cur_smart.is_none() && rhs.trim().eq_ignore_ascii_case("true") {
                            cur_smart = Some(true);
                        }
                    }
                }
                if !cur_dev.is_empty() {
                    if let Some(healthy) = cur_smart {
                        out.push(SmartItem {
                            device: cur_dev,
                            healthy,
                            wear: "—".into(),
                        });
                    }
                }
            }
        }
    }
    if out.is_empty() {
        for nv in nvme_sysfs() {
            out.push(SmartItem {
                device: if nv.model.is_empty() { nv.name } else { nv.model },
                healthy: nv.state == "live",
                wear: "Requires admin tool (unprivileged sysfs)".into(),
            });
        }
    }
    out
}

#[derive(Debug, Clone, Serialize)]
pub struct StorageScan {
    pub root: Option<DiskSpace>,
    pub efi: Option<DiskSpace>,
    pub trim_timer: String,
    pub ntfs_ro: Vec<NtfsRoMount>,
    pub nvme: Vec<NvmeDevice>,
    pub smart: Vec<SmartItem>,
    pub issues: Vec<String>,
    pub ok: bool,
}

pub fn scan_storage(run_smart: bool) -> StorageScan {
    let root_fs = disk_space("/");
    let efi_fs = disk_space("/boot/efi");
    let mut trim_timer = "unknown".to_string();
    if !sysroot::is_mocked() && which_exists("systemctl") {
        if let Ok(o) = Command::new("systemctl")
            .args(["is-enabled", "fstrim.timer"])
            .output()
        {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            trim_timer = if s.is_empty() { "disabled".into() } else { s };
        }
    }
    let ntfs_ro = read_ntfs_ro();
    let nvme = nvme_sysfs();
    let smart = smart_summary(run_smart);

    let mut issues = Vec::new();
    if let Some(ref rf) = root_fs {
        if rf.used_pct >= 92.0 || rf.free_mb < 1024 {
            issues.push(format!(
                "Root filesystem (/) is low on space ({:.1}% used, {} MB free).",
                rf.used_pct, rf.free_mb
            ));
        }
    }
    if let Some(ref ef) = efi_fs {
        if ef.used_pct >= 90.0 || ef.free_mb < 25 {
            issues.push(format!(
                "/boot/efi is critically low on space ({} MB free).",
                ef.free_mb
            ));
        }
    }
    if !matches!(trim_timer.as_str(), "enabled" | "static" | "unknown") {
        issues.push(format!("SSD TRIM timer (fstrim.timer) is {trim_timer}."));
    }
    if !ntfs_ro.is_empty() {
        let mps: Vec<&str> = ntfs_ro.iter().map(|m| m.mount.as_str()).collect();
        issues.push(format!(
            "Read-only NTFS drive(s) detected ({}): dual-boot OS Fast Startup / hibernation leaves NTFS partitions locked read-only. Shut down the other OS fully (disable Fast Startup) to write safely.",
            mps.join(", ")
        ));
    }

    let ok = issues.is_empty();
    StorageScan {
        root: root_fs,
        efi: efi_fs,
        trim_timer,
        ntfs_ro,
        nvme,
        smart,
        issues,
        ok,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PackageScan {
    pub audit: Vec<String>,
    pub apt_ok: bool,
    pub issues: Vec<String>,
    pub ok: bool,
}

pub fn scan_packages() -> PackageScan {
    if sysroot::is_mocked() {
        return PackageScan {
            audit: Vec::new(),
            apt_ok: true,
            issues: Vec::new(),
            ok: true,
        };
    }
    let mut issues = Vec::new();
    let mut audit = Vec::new();
    if which_exists("dpkg") {
        if let Ok(o) = Command::new("dpkg").arg("--audit").output() {
            let txt = String::from_utf8_lossy(&o.stdout);
            if !txt.trim().is_empty() {
                audit = txt.trim().lines().take(20).map(str::to_string).collect();
                issues.push("dpkg --audit reported unconfigured/broken packages.".into());
            }
        }
    }
    let mut apt_ok = true;
    if which_exists("apt-get") {
        if let Ok(o) = Command::new("apt-get").args(["-s", "check"]).output() {
            if !o.status.success() {
                apt_ok = false;
                issues.push("apt-get check reported broken dependencies.".into());
            }
        }
    }
    let ok = issues.is_empty();
    PackageScan {
        audit,
        apt_ok,
        issues,
        ok,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandInstructionResult {
    pub ok: bool,
    pub refused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub message: String,
}

pub fn repair_packages() -> CommandInstructionResult {
    if let Some(why) = safety::gate(true) {
        return CommandInstructionResult {
            ok: false,
            refused: true,
            entry: None,
            command: None,
            message: why,
        };
    }
    let cmd = "sudo dpkg --configure -a && sudo apt-get install -f".to_string();
    CommandInstructionResult {
        ok: false,
        refused: false,
        entry: None,
        command: Some(cmd.clone()),
        message: format!("Direct pkexec elevation is disabled. Run in Terminal: {cmd}"),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DmiSlot {
    pub locator: String,
    pub size: String,
    pub speed: Option<u32>,
    pub configured: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DmiMemory {
    pub populated_slots: Vec<DmiSlot>,
    pub channel_mode: String,
    pub below_rated: Vec<(String, u32, u32)>,
}

fn first_digits_u32(s: &str) -> Option<u32> {
    let start = s.find(|c: char| c.is_ascii_digit())?;
    let digits: String = s[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u32>().ok()
}

pub fn parse_dmi_memory(text: &str) -> DmiMemory {
    let mut slots: Vec<BTreeMap<String, String>> = Vec::new();
    let mut cur: BTreeMap<String, String> = BTreeMap::new();
    for line in text.lines() {
        let s = line.trim();
        if s == "Memory Device" {
            if !cur.is_empty() {
                slots.push(cur);
                cur = BTreeMap::new();
            }
        } else if let Some((k, v)) = s.split_once(':') {
            cur.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    if !cur.is_empty() {
        slots.push(cur);
    }

    let mut populated = Vec::new();
    let mut channels = BTreeSet::new();
    let mut below_rated = Vec::new();
    for sl in slots {
        let sz = sl.get("Size").cloned().unwrap_or_default();
        if sz.is_empty() || sz.contains("No Module Installed") {
            continue;
        }
        let loc = sl
            .get("Bank Locator")
            .filter(|v| !v.is_empty())
            .or_else(|| sl.get("Locator"))
            .cloned()
            .unwrap_or_default();
        if let Some(first) = loc.split_whitespace().next() {
            channels.insert(first.to_string());
        }
        let rated = sl.get("Speed").and_then(|s| first_digits_u32(s));
        let conf = sl
            .get("Configured Memory Speed")
            .and_then(|s| first_digits_u32(s));
        let slot_loc = sl
            .get("Locator")
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| "DIMM".into());
        if let (Some(r), Some(c)) = (rated, conf) {
            if c < r {
                below_rated.push((slot_loc.clone(), c, r));
            }
        }
        populated.push(DmiSlot {
            locator: slot_loc,
            size: sz,
            speed: rated,
            configured: conf,
        });
    }

    let channel_mode = if populated.len() == 1 || (!populated.is_empty() && channels.len() == 1 && populated.len() < 2) {
        "Single-channel"
    } else if populated.len() >= 2 {
        "Dual/Multi-channel"
    } else {
        "Unknown"
    }
    .to_string();

    DmiMemory {
        populated_slots: populated,
        channel_mode,
        below_rated,
    }
}

/// Find open-source `memtest86+` GRUB entry in `/boot/grub/grub.cfg` (honors `$NFUA_SYSROOT`).
pub fn find_memtest_grub_entry() -> Option<String> {
    let cfg = sysroot::read_text("/boot/grub/grub.cfg")?;
    for line in cfg.lines() {
        let low = line.to_ascii_lowercase();
        let Some(pos) = low.find("menuentry") else {
            continue;
        };
        let rest = &line[pos + 9..];
        let mut chars = rest.char_indices();
        let mut quote_ch = None;
        let mut start = 0usize;
        for (i, ch) in &mut chars {
            if ch == '\'' || ch == '"' {
                quote_ch = Some(ch);
                start = i + ch.len_utf8();
                break;
            }
        }
        let Some(q) = quote_ch else {
            continue;
        };
        if let Some(end_rel) = rest[start..].find(q) {
            let title = &rest[start..start + end_rel];
            if title.to_ascii_lowercase().contains("memtest86") {
                return Some(title.to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone, Serialize)]
pub struct RamHealth {
    pub total_mb: u64,
    pub available_mb: Option<u64>,
    pub edac_ce: u64,
    pub edac_ue: u64,
    pub oom_kills: u64,
    pub mce_errors: Vec<String>,
    pub dmi: DmiMemory,
    pub memtest_entry: Option<String>,
    pub issues: Vec<String>,
    pub ok: bool,
}

pub fn scan_ram_health() -> RamHealth {
    let mut edac_ce = 0u64;
    let mut edac_ue = 0u64;
    for mc in sysroot::listdir("/sys/devices/system/edac/mc") {
        if !mc.starts_with("mc") {
            continue;
        }
        if let Some(ce) = sysroot::read_text(&format!("/sys/devices/system/edac/mc/{mc}/ce_count"))
            .and_then(|s| s.parse::<u64>().ok())
        {
            edac_ce += ce;
        }
        if let Some(ue) = sysroot::read_text(&format!("/sys/devices/system/edac/mc/{mc}/ue_count"))
            .and_then(|s| s.parse::<u64>().ok())
        {
            edac_ue += ue;
        }
    }

    let mut oom_kills = 0u64;
    if let Some(vmstat) = sysroot::read_text("/proc/vmstat") {
        for line in vmstat.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 && parts[0] == "oom_kill" {
                if let Ok(v) = parts[1].parse::<u64>() {
                    oom_kills = v;
                }
            }
        }
    }

    let mut mem_total_mb: Option<u64> = None;
    let mut mem_avail_mb: Option<u64> = None;
    if let Some(meminfo) = sysroot::read_text("/proc/meminfo") {
        for line in meminfo.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                if let Ok(kb) = parts[1].parse::<u64>() {
                    if parts[0] == "MemTotal:" {
                        mem_total_mb = Some(kb / 1024);
                    } else if parts[0] == "MemAvailable:" {
                        mem_avail_mb = Some(kb / 1024);
                    }
                }
            }
        }
    }

    let mce_errors: Vec<String> = sysroot::read_text("/var/log/mce_errors.log")
        .map(|t| {
            t.lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(10)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let dmi = match sysroot::read_text("/sys/firmware/dmi/memory_text") {
        Some(txt) if !txt.is_empty() => parse_dmi_memory(&txt),
        _ => DmiMemory {
            populated_slots: Vec::new(),
            channel_mode: "Unprivileged DMI restricted (requires root)".into(),
            below_rated: Vec::new(),
        },
    };

    let mut issues = Vec::new();
    if edac_ue > 0 {
        issues.push(format!(
            "EDAC reported {edac_ue} uncorrectable hardware memory error(s)!"
        ));
    }
    if edac_ce > 0 {
        issues.push(format!(
            "EDAC reported {edac_ce} correctable memory ECC error(s)."
        ));
    }
    if !mce_errors.is_empty() {
        issues.push("Machine Check Exception (MCE) memory hardware errors logged.".into());
    }
    if oom_kills > 0 {
        issues.push(format!(
            "Kernel recorded {oom_kills} out-of-memory (OOM) process kill(s) this boot."
        ));
    }
    if dmi.channel_mode == "Single-channel" {
        issues.push(
            "RAM appears to be running in Single-channel mode (reduced memory bandwidth).".into(),
        );
    }
    for (loc, conf, rated) in &dmi.below_rated {
        issues.push(format!(
            "{loc} running at {conf} MT/s below rated {rated} MT/s (check XMP/EXPO in BIOS)."
        ));
    }

    let ok = edac_ue == 0 && mce_errors.is_empty();
    RamHealth {
        total_mb: mem_total_mb.unwrap_or(0),
        available_mb: mem_avail_mb,
        edac_ce,
        edac_ue,
        oom_kills,
        mce_errors,
        dmi,
        memtest_entry: find_memtest_grub_entry(),
        issues,
        ok,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct QuickRamTestResult {
    pub ran: bool,
    pub ok: bool,
    pub cancelled: bool,
    pub tested_mb: u64,
    pub errors: u64,
    pub message: String,
}

/// Tier 2 safe on-demand Quick Live RAM Test (`mmap` walking-bit/checkerboard over free-RAM chunk).
pub fn run_quick_ram_test<F, C>(
    target_mb: u64,
    mut progress_cb: F,
    mut cancel_flag: C,
) -> QuickRamTestResult
where
    F: FnMut(usize, usize),
    C: FnMut() -> bool,
{
    let info = scan_ram_health();
    let Some(avail_mb) = info.available_mb else {
        return QuickRamTestResult {
            ran: false,
            ok: true,
            cancelled: false,
            tested_mb: 0,
            errors: 0,
            message: "Skipped: available RAM is unknown or 0 MB (None).".into(),
        };
    };
    if avail_mb == 0 || target_mb == 0 {
        return QuickRamTestResult {
            ran: false,
            ok: true,
            cancelled: false,
            tested_mb: 0,
            errors: 0,
            message: format!("Skipped: available RAM is unknown or 0 MB ({avail_mb})."),
        };
    }
    let headroom_mb = 1024u64;
    let usable_mb = avail_mb.saturating_sub(headroom_mb);
    let safe_mb = target_mb.min((usable_mb / 10).max(4));
    if usable_mb < 64 || safe_mb == 0 {
        return QuickRamTestResult {
            ran: false,
            ok: true,
            cancelled: false,
            tested_mb: 0,
            errors: 0,
            message: format!("Skipped: available RAM ({avail_mb} MB) is below safe headroom."),
        };
    }

    let size_bytes = (safe_mb as usize) * 1024 * 1024;
    let word_count = size_bytes / 8;
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size_bytes,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if ptr == libc::MAP_FAILED || ptr.is_null() {
        return QuickRamTestResult {
            ran: false,
            ok: true,
            cancelled: false,
            tested_mb: 0,
            errors: 0,
            message: "Skipped: mmap allocation failed.".into(),
        };
    }

    const PATTERNS: [u64; 5] = [
        0xAAAA_AAAA_AAAA_AAAA,
        0x5555_5555_5555_5555,
        0xFFFF_FFFF_FFFF_FFFF,
        0x0000_0000_0000_0000,
        0x0123_4567_89AB_CDEF,
    ];
    let mut errors = 0u64;
    let mut cancelled = false;
    let stride = 64usize; // every 512 bytes exercises every 4K page 8 times
    let words = unsafe { std::slice::from_raw_parts_mut(ptr.cast::<u64>(), word_count) };
    let total_steps = PATTERNS.len();

    for (step, &pat) in PATTERNS.iter().enumerate() {
        if cancel_flag() {
            cancelled = true;
            break;
        }
        let mut i = 0usize;
        while i < word_count {
            unsafe {
                std::ptr::write_volatile(&mut words[i], pat);
            }
            i += stride;
        }
        let mut j = 0usize;
        while j < word_count {
            let v = unsafe { std::ptr::read_volatile(&words[j]) };
            if v != pat {
                errors += 1;
            }
            j += stride;
        }
        progress_cb(step + 1, total_steps);
    }

    unsafe {
        libc::munmap(ptr, size_bytes);
    }

    if cancelled {
        return QuickRamTestResult {
            ran: true,
            ok: errors == 0,
            cancelled: true,
            tested_mb: safe_mb,
            errors,
            message: "Quick RAM test cancelled.".into(),
        };
    }
    QuickRamTestResult {
        ran: true,
        ok: errors == 0,
        cancelled: false,
        tested_mb: safe_mb,
        errors,
        message: if errors == 0 {
            format!("Passed ({safe_mb} MB tested, 0 bit errors).")
        } else {
            format!("FAILED: {errors} bit mismatch(es) in {safe_mb} MB live test!")
        },
    }
}

pub fn trigger_boot_memtest(reboot_now: bool) -> CommandInstructionResult {
    if let Some(why) = safety::gate(true) {
        return CommandInstructionResult {
            ok: false,
            refused: true,
            entry: None,
            command: None,
            message: why,
        };
    }
    let Some(entry) = find_memtest_grub_entry() else {
        return CommandInstructionResult {
            ok: false,
            refused: false,
            entry: None,
            command: None,
            message: "No memtest86+ boot entry found in /boot/grub/grub.cfg (install package memtest86+)."
                .into(),
        };
    };
    let mut cmd = format!("sudo grub-reboot {}", shlex_quote(&entry));
    if reboot_now {
        cmd.push_str(" && sudo systemctl reboot");
    }
    CommandInstructionResult {
        ok: false,
        refused: false,
        entry: Some(entry.clone()),
        command: Some(cmd.clone()),
        message: format!(
            "Direct pkexec elevation is disabled. To boot '{entry}' once, run in Terminal: {cmd}"
        ),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StorageMemScan {
    pub storage: StorageScan,
    pub ram: RamHealth,
    pub packages: PackageScan,
}

pub fn scan(run_smart: bool) -> StorageMemScan {
    StorageMemScan {
        storage: scan_storage(run_smart),
        ram: scan_ram_health(),
        packages: scan_packages(),
    }
}
