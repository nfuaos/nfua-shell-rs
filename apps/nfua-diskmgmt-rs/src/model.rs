//! Disk Management data model, fast native block-device reader (`/sys/block` +
//! `/run/udev/data` + `/proc/self/mountinfo` + `statvfs` with `lsblk -J` fallback
//! and stand-in env overrides), SMART plausibility engine, and 3-tier safety rules.
//!
//! Three safety tiers (protection rules ONLY add protection; config can never lift Tier A):
//! - **Tier A (Refused):** running system disk, active system mounts, active swap, LVM/RAID/ZFS.
//! - **Tier B (Red danger warning + typed disk/volume name):** other bootable OS disks,
//!   EFI System Partitions, volumes holding an installed OS or kept backups, `protected.json`.
//! - **Tier C (Normal warning):** data volumes and free space on non-Tier-A disks.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::env;
use std::ffi::CString;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const MIB: u64 = 1024 * 1024;
pub const GIB: u64 = 1024 * 1024 * 1024;
pub const GAP_MIN: u64 = 2 * MIB;

pub const EFI_TYPE: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
pub const MSR_TYPE: &str = "e3c9e316-0b5c-4db8-817d-f92df00215ae";
pub const RECOVERY_TYPE: &str = "de94bba4-06d1-4d40-a16a-bfd50179d6ac";
pub const BASIC_DATA: &str = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";
pub const LINUX_FS: &str = "0fc63daf-8483-4772-8e79-3d69d8477de4";
pub const LINUX_SWAP: &str = "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f";
pub const MBR_EFI: &str = "0xef";
pub const MBR_EXTENDED: &[&str] = &["0x5", "0xf", "0x85"];

pub const SYSTEM_MOUNTS: &[&str] = &[
    "/",
    "/boot",
    "/boot/efi",
    "/efi",
    "/usr",
    "/var",
    "/home",
    "/opt",
    "/srv",
    "/tmp",
    "/root",
    "/snap",
    "/nix",
];

pub const MOUNTABLE_FS: &[&str] = &[
    "ntfs", "ntfs3", "vfat", "exfat", "ext2", "ext3", "ext4", "btrfs", "xfs", "f2fs", "hfsplus",
    "iso9660", "udf",
];

pub const LINUX_ROOT_FS: &[&str] = &["ext2", "ext3", "ext4", "btrfs", "xfs", "f2fs"];
pub const STEAM_DIRS: &[&str] = &["Games", "SteamLibrary", "steamapps"];

const LSBLK_COLS: &str = concat!(
    "NAME,KNAME,PATH,TYPE,SIZE,FSTYPE,FSVER,LABEL,UUID,PARTUUID,PARTTYPE,PARTTYPENAME,",
    "PARTLABEL,PARTFLAGS,PTTYPE,PTUUID,MOUNTPOINTS,FSAVAIL,FSSIZE,FSUSED,MODEL,SERIAL,",
    "VENDOR,TRAN,ROTA,RM,RO,HOTPLUG,PKNAME,START,LOG-SEC,PHY-SEC,STATE,WWN,REV"
);

const SMART_SINCE: f64 = 788_918_400.0; // 1995-01-01 UTC
const TEMP_MIN_C: i64 = 0;
const TEMP_MAX_C: i64 = 100;
const ATA_MAX_ATTRIBUTES: i64 = 30;
const MAX_FULL_WRITES: u128 = 1_000_000;

pub fn fs_display_name(fstype: &str, fsver: &str, is_efi: bool, is_msr: bool) -> String {
    if fstype == "vfat" && !fsver.is_empty() && fsver != "FAT32" {
        return fsver.to_string();
    }
    if fstype.is_empty() {
        return if is_efi || is_msr {
            String::new()
        } else {
            "RAW".to_string()
        };
    }
    match fstype {
        "ntfs" | "ntfs3" => "NTFS",
        "vfat" => "FAT32",
        "exfat" => "exFAT",
        "ext4" => "ext4",
        "ext3" => "ext3",
        "ext2" => "ext2",
        "btrfs" => "Btrfs",
        "xfs" => "XFS",
        "f2fs" => "F2FS",
        "iso9660" => "ISO 9660",
        "udf" => "UDF",
        "swap" => "Linux swap",
        "crypto_LUKS" => "LUKS (encrypted)",
        "hfsplus" => "HFS+",
        "apfs" => "APFS",
        "LVM2_member" => "LVM member",
        "linux_raid_member" => "RAID member",
        "zfs_member" => "ZFS member",
        other => other,
    }
    .to_string()
}

/// Disk Management sizes: `"512 MB"` below 1 GiB, else `"3726.01 GB"` (binary units,
/// no thousands separator, two decimals).
pub fn format_gb(n: u64) -> String {
    if n < GIB {
        let mb = ((n as f64) / (MIB as f64)).round() as u64;
        format!("{mb} MB")
    } else {
        let gb = (n as f64) / (GIB as f64);
        format!("{gb:.2} GB")
    }
}

pub fn format_pct(free: Option<u64>, total: u64) -> String {
    match free {
        Some(f) if total > 0 => {
            let p = ((100.0 * (f as f64)) / (total as f64)).round() as u64;
            format!("{p} %")
        }
        _ => String::new(),
    }
}

pub fn format_commas(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

pub fn format_byte_count(n: u64) -> String {
    format!("{} bytes", format_commas(n))
}

pub fn format_human_size(n: u64) -> String {
    const TB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    let f = n as f64;
    if f >= TB {
        format!("{:.2} TB", f / TB)
    } else if f >= GB {
        if f >= 100.0 * GB {
            format!("{:.0} GB", f / GB)
        } else {
            format!("{:.2} GB", f / GB)
        }
    } else if f >= MB {
        format!("{:.0} MB", f / MB)
    } else if f >= KB {
        format!("{:.0} KB", f / KB)
    } else {
        format!("{n} B")
    }
}

pub fn format_short_size(n: Option<u64>) -> String {
    let Some(n) = n else {
        return "size not measured".to_string();
    };
    if n >= GIB {
        let g = (n as f64) / (GIB as f64);
        if n < 100 * GIB {
            format!("{g:.1} GB")
        } else {
            format!("{} GB", g.round() as u64)
        }
    } else {
        let m = (((n as f64) / (MIB as f64)).round() as u64).max(1);
        format!("{m} MB")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SafetyTier {
    A,
    B,
    C,
}

impl SafetyTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::C => "C",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SmartInfo {
    pub available: bool,
    pub why: String,
    pub drive: String,
    pub firmware: String,
    pub kind: String,
    pub health: String,
    pub reported_health: String,
    pub failing: bool,
    pub bad_sectors: i64,
    pub attributes_failing: i64,
    pub attributes_failed_past: i64,
    pub temperature_c: Option<i64>,
    pub power_on_hours: Option<i64>,
    pub critical_warnings: Vec<String>,
    pub selftest: String,
    pub unreliable: Vec<String>,
}

impl SmartInfo {
    pub fn unavailable(why: impl Into<String>) -> Self {
        Self {
            available: false,
            why: why.into(),
            ..Default::default()
        }
    }

    pub fn as_json(&self) -> Value {
        if !self.available {
            let mut m = Map::new();
            m.insert("available".into(), json!(false));
            m.insert("why".into(), json!(self.why));
            if !self.drive.is_empty() {
                m.insert("drive".into(), json!(self.drive));
            }
            if !self.firmware.is_empty() {
                m.insert("firmware".into(), json!(self.firmware));
            }
            if !self.kind.is_empty() {
                m.insert("kind".into(), json!(self.kind));
            }
            return Value::Object(m);
        }
        let mut m = Map::new();
        m.insert("available".into(), json!(true));
        if !self.drive.is_empty() {
            m.insert("drive".into(), json!(self.drive));
        }
        if !self.firmware.is_empty() {
            m.insert("firmware".into(), json!(self.firmware));
        }
        m.insert("kind".into(), json!(self.kind));
        m.insert("failing".into(), json!(self.failing));
        m.insert("health".into(), json!(self.health));
        if self.kind == "ATA" {
            m.insert("bad_sectors".into(), json!(self.bad_sectors));
            m.insert("attributes_failing".into(), json!(self.attributes_failing));
            m.insert(
                "attributes_failed_past".into(),
                json!(self.attributes_failed_past),
            );
        } else if self.kind == "NVMe" {
            m.insert("critical_warnings".into(), json!(self.critical_warnings));
        }
        m.insert("selftest".into(), json!(self.selftest));
        if let Some(t) = self.temperature_c {
            m.insert("temperature_c".into(), json!(t));
        }
        if let Some(h) = self.power_on_hours {
            m.insert("power_on_hours".into(), json!(h));
        }
        if !self.unreliable.is_empty() {
            m.insert("unreliable".into(), json!(self.unreliable));
            m.insert("reported_health".into(), json!(self.reported_health));
        }
        Value::Object(m)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VolumeContents {
    pub os: Option<String>,
    pub other_os: bool,
    pub keep: Vec<String>,
    pub steam: Vec<String>,
}

impl VolumeContents {
    pub fn as_json(&self) -> Value {
        let mut m = Map::new();
        if let Some(ref o) = self.os {
            m.insert("os".into(), json!(o));
        }
        if self.other_os {
            m.insert("other_os".into(), json!(true));
        }
        if !self.keep.is_empty() {
            m.insert("keep".into(), json!(self.keep));
        }
        if !self.steam.is_empty() {
            m.insert("steam".into(), json!(self.steam));
        }
        Value::Object(m)
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Volume {
    pub id: String,
    pub kname: String,
    pub path: String,
    pub disk_id: String,
    pub disk_number: usize,
    pub disk_pttype: String,
    pub disk_removable: bool,
    pub disk_is_rom: bool,
    pub disk_refuse: String,
    pub disk_model: String,
    pub disk_boots: String,
    pub size: u64,
    pub start: Option<u64>,
    pub fstype: String,
    pub fsver: String,
    pub label: String,
    pub uuid: String,
    pub partuuid: String,
    pub parttype: String,
    pub parttypename: String,
    pub partflags: String,
    pub mounts: Vec<String>,
    pub held_mounts: Vec<String>,
    pub held_paths: Vec<String>,
    pub held_swap: bool,
    pub fsavail: Option<u64>,
    pub fssize: Option<u64>,
    pub number: usize,
    pub whole_disk: bool,
    pub letter: String,
    pub flags: Vec<String>,
    pub swap: bool,
    pub refuse: String,
    pub danger: Vec<String>,
    pub contents: VolumeContents,
    pub mount_why: String,
    pub unmount_why: String,
}

impl Volume {
    #[allow(dead_code)]
    pub fn tier(&self) -> SafetyTier {
        if !self.refuse.is_empty() {
            SafetyTier::A
        } else if !self.danger.is_empty() {
            SafetyTier::B
        } else {
            SafetyTier::C
        }
    }

    pub fn protected(&self) -> bool {
        !self.refuse.is_empty()
    }

    pub fn is_efi(&self) -> bool {
        self.parttype == EFI_TYPE || self.parttype == MBR_EFI
    }

    pub fn is_msr(&self) -> bool {
        self.parttype == MSR_TYPE
    }

    pub fn is_extended(&self) -> bool {
        MBR_EXTENDED.contains(&self.parttype.as_str())
    }

    pub fn mounted(&self) -> bool {
        !self.mounts.is_empty()
    }

    pub fn mount_point(&self) -> &str {
        self.mounts.first().map(|s| s.as_str()).unwrap_or("")
    }

    pub fn fs_name(&self) -> String {
        fs_display_name(&self.fstype, &self.fsver, self.is_efi(), self.is_msr())
    }

    pub fn name(&self) -> String {
        if !self.letter.is_empty() {
            if self.label.is_empty() {
                format!("({}:)", self.letter)
            } else {
                format!("{} ({}:)", self.label, self.letter)
            }
        } else if !self.label.is_empty() {
            self.label.clone()
        } else {
            format!("(Disk {} partition {})", self.disk_number, self.number)
        }
    }

    pub fn map_title(&self) -> String {
        if !self.letter.is_empty() {
            if self.label.is_empty() {
                format!("({}:)", self.letter)
            } else {
                format!("{}  ({}:)", self.label, self.letter)
            }
        } else {
            self.label.clone()
        }
    }

    pub fn capacity(&self) -> u64 {
        self.size
    }

    pub fn free(&self) -> Option<u64> {
        if self.mounted() {
            self.fsavail
        } else {
            None
        }
    }

    pub fn used(&self) -> Option<u64> {
        self.free().map(|f| self.capacity().saturating_sub(f))
    }

    pub fn layout_str(&self) -> &'static str {
        "Simple"
    }

    pub fn vtype_str(&self) -> &'static str {
        "Basic"
    }

    pub fn part_kind(&self) -> &'static str {
        if self.whole_disk {
            return "";
        }
        if self.is_efi() {
            return "EFI System Partition";
        }
        if self.parttype == RECOVERY_TYPE || self.parttype == "0x27" {
            return "Recovery Partition";
        }
        if self.disk_pttype == "dos" {
            return if self.number >= 5 {
                "Logical Drive"
            } else {
                "Primary Partition"
            };
        }
        if self.parttype == BASIC_DATA {
            return "Basic Data Partition";
        }
        if self.parttype == LINUX_SWAP || self.fstype == "swap" {
            return "Swap Partition";
        }
        if self.parttype.starts_with("0fc63daf")
            || self.parttypename.to_ascii_lowercase().contains("linux")
        {
            return "Linux Partition";
        }
        "Primary Partition"
    }

    pub fn status(&self) -> String {
        let mut words = self.flags.clone();
        let pk = self.part_kind();
        if !pk.is_empty() {
            words.push(pk.to_string());
        }
        if words.is_empty() {
            "Healthy".to_string()
        } else {
            format!("Healthy ({})", words.join(", "))
        }
    }

    pub fn as_json(&self) -> Value {
        let free = self.free();
        let pct_free = match free {
            Some(f) if self.capacity() > 0 => {
                Some(((100.0 * f as f64) / self.capacity() as f64).round() as u64)
            }
            _ => None,
        };
        json!({
            "id": self.id,
            "name": self.name(),
            "device": self.path,
            "disk": self.disk_number,
            "partition": self.number,
            "label": self.label,
            "letter": self.letter,
            "layout": self.layout_str(),
            "type": self.vtype_str(),
            "file_system": self.fs_name(),
            "fstype": self.fstype,
            "status": self.status(),
            "flags": self.flags,
            "capacity": self.capacity(),
            "free": free,
            "used": self.used(),
            "percent_free": pct_free,
            "mount_points": self.mounts,
            "uuid": self.uuid,
            "partuuid": self.partuuid,
            "partition_type": if !self.parttypename.is_empty() { &self.parttypename } else { &self.parttype },
            "start_sector": self.start,
            "protected": if self.refuse.is_empty() { Value::Null } else { json!(self.refuse) },
            "tier": self.tier().as_str(),
            "danger": self.danger,
            "contents": self.contents.as_json(),
            "can_mount": self.mount_why.is_empty(),
            "can_unmount": self.unmount_why.is_empty(),
            "mount_refused": if self.mount_why.is_empty() { Value::Null } else { json!(self.mount_why) },
            "unmount_refused": if self.unmount_why.is_empty() { Value::Null } else { json!(self.unmount_why) },
        })
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Gap {
    pub id: String,
    pub disk_id: String,
    pub disk_number: usize,
    pub start: u64,
    pub size: u64,
    pub disk_refuse: String,
}

impl Gap {
    #[allow(dead_code)]
    pub fn tier(&self) -> SafetyTier {
        if !self.disk_refuse.is_empty() {
            SafetyTier::A
        } else {
            SafetyTier::C
        }
    }
}

#[derive(Debug, Clone)]
pub enum Segment {
    Volume(String), // volume id
    Gap(Gap),
}

impl Segment {
    pub fn id(&self) -> &str {
        match self {
            Self::Volume(id) => id,
            Self::Gap(g) => &g.id,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Disk {
    pub id: String,
    pub kname: String,
    pub path: String,
    pub number: usize,
    pub is_rom: bool,
    pub size: u64,
    pub model: String,
    pub vendor: String,
    pub serial: String,
    pub wwn: String,
    pub rev: String,
    pub tran: String,
    pub rota: bool,
    pub removable: bool,
    pub ro: bool,
    pub pttype: String,
    pub ptuuid: String,
    pub sector: u64,
    pub diskseq: Option<u64>,
    pub whole_fstype: String,
    pub volume_ids: Vec<String>,
    pub segments: Vec<Segment>,
    pub hidden_parts: Vec<(String, String, u64)>, // (path, parttypename, size)
    pub refuse: String,
    pub danger: Vec<String>,
    pub boots: String,
    pub smart: SmartInfo,
}

impl Disk {
    pub fn protected(&self) -> bool {
        !self.refuse.is_empty()
    }

    #[allow(dead_code)]
    pub fn tier(&self) -> SafetyTier {
        if !self.refuse.is_empty() {
            SafetyTier::A
        } else if !self.danger.is_empty() || !self.volume_ids.is_empty() {
            SafetyTier::B
        } else {
            SafetyTier::C
        }
    }

    pub fn name(&self) -> String {
        if self.is_rom {
            format!("CD-ROM {}", self.number)
        } else {
            format!("Disk {}", self.number)
        }
    }

    pub fn style(&self) -> &'static str {
        if self.is_rom {
            return "";
        }
        match self.pttype.as_str() {
            "gpt" => "GPT",
            "dos" => "MBR",
            _ => {
                if self.volume_ids.is_empty() {
                    "Not Initialized"
                } else {
                    "None"
                }
            }
        }
    }

    pub fn dtype(&self) -> &'static str {
        if self.removable {
            "Removable"
        } else if self.is_rom {
            "DVD"
        } else {
            "Basic"
        }
    }

    pub fn status(&self) -> &'static str {
        if self.is_rom && self.size == 0 {
            "No Media"
        } else {
            "Online"
        }
    }

    pub fn device_type(&self) -> String {
        match self.tran.as_str() {
            "nvme" => "NVMe".into(),
            "sata" => "SATA".into(),
            "ata" => "ATA".into(),
            "usb" => "USB".into(),
            "sas" => "SAS".into(),
            "scsi" => "SCSI".into(),
            "mmc" => "SD".into(),
            "virtio" => "Virtio".into(),
            other if !other.is_empty() => other.to_ascii_uppercase(),
            _ => "Other".into(),
        }
    }

    pub fn display_model(&self) -> String {
        if !self.model.is_empty() {
            self.model.clone()
        } else {
            format!("{} disk", self.kname)
        }
    }

    pub fn unallocated(&self) -> u64 {
        self.segments
            .iter()
            .filter_map(|s| match s {
                Segment::Gap(g) => Some(g.size),
                Segment::Volume(_) => None,
            })
            .sum()
    }

    pub fn as_json(&self, volumes: &HashMap<String, Volume>) -> Value {
        let segs: Vec<Value> = self
            .segments
            .iter()
            .map(|s| match s {
                Segment::Gap(g) => json!({ "kind": "gap", "id": g.id, "size": g.size }),
                Segment::Volume(vid) => {
                    let sz = volumes.get(vid).map(|v| v.size).unwrap_or(0);
                    json!({ "kind": "volume", "id": vid, "size": sz })
                }
            })
            .collect();
        json!({
            "number": self.number,
            "name": self.name(),
            "device": self.path,
            "model": self.model,
            "serial": self.serial,
            "wwn": self.wwn,
            "firmware": self.rev,
            "size": self.size,
            "type": self.dtype(),
            "status": self.status(),
            "partition_style": self.style(),
            "bus": self.device_type(),
            "rotational": self.rota,
            "removable": self.removable,
            "unallocated": self.unallocated(),
            "protected": if self.refuse.is_empty() { Value::Null } else { json!(self.refuse) },
            "tier": self.tier().as_str(),
            "danger": self.danger,
            "boots": if self.boots.is_empty() { Value::Null } else { json!(self.boots) },
            "smart": self.smart.as_json(),
            "segments": segs,
            "volumes": self.volume_ids,
        })
    }
}

#[derive(Debug, Clone)]
pub enum ItemRef<'a> {
    Disk(&'a Disk),
    Volume(&'a Volume),
    Gap(&'a Gap, &'a Disk),
}

impl<'a> ItemRef<'a> {
    pub fn id(&self) -> &str {
        match self {
            Self::Disk(d) => &d.id,
            Self::Volume(v) => &v.id,
            Self::Gap(g, _) => &g.id,
        }
    }

    #[allow(dead_code)]
    pub fn tier(&self) -> SafetyTier {
        match self {
            Self::Disk(d) => d.tier(),
            Self::Volume(v) => v.tier(),
            Self::Gap(g, _) => g.tier(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Source {
    pub lsblk_cmd: Option<String>,
    pub udisksctl: String,
    pub smart_attrs_dir: Option<PathBuf>,
    pub swaps_path: PathBuf,
    pub explorer_cfg: PathBuf,
    pub protected_path: PathBuf,
    pub keep_path: PathBuf,
    pub root_prefix: String,
    pub restart_script: PathBuf,
    pub proc_dir: PathBuf,
    pub efivars_dir: PathBuf,
    pub fstab_path: PathBuf,
    pub user: String,
}

impl Source {
    pub fn from_env() -> Self {
        let cfg_base = paths::config_dir("diskmgmt").unwrap_or_else(|_| PathBuf::from("/tmp"));
        let explorer_cfg = env::var("NFUA_DISKMGMT_EXPLORER_CONFIG")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                paths::config_dir("explorer")
                    .map(|p| p.join("config.json"))
                    .unwrap_or_else(|_| PathBuf::from("/nonexistent"))
            });
        let boot_path = cfg_base.join("boot.json");
        let restart_script = env::var("NFUA_DISKMGMT_RESTART_SCRIPT")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| read_boot_script(&boot_path));
        let user = env::var("NFUA_DISKMGMT_USER")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(current_username);

        Self {
            lsblk_cmd: env::var("NFUA_DISKMGMT_LSBLK").ok().filter(|s| !s.is_empty()),
            udisksctl: env::var("NFUA_DISKMGMT_UDISKSCTL")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "udisksctl".to_string()),
            smart_attrs_dir: env::var("NFUA_DISKMGMT_SMART_ATTRS")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
            swaps_path: env::var("NFUA_DISKMGMT_SWAPS")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/proc/swaps")),
            explorer_cfg,
            protected_path: env::var("NFUA_DISKMGMT_PROTECTED")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| cfg_base.join("protected.json")),
            keep_path: env::var("NFUA_DISKMGMT_KEEP")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| cfg_base.join("keep.json")),
            root_prefix: env::var("NFUA_DISKMGMT_ROOT")
                .unwrap_or_default()
                .trim_end_matches('/')
                .to_string(),
            restart_script,
            proc_dir: env::var("NFUA_DISKMGMT_PROC")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/proc")),
            efivars_dir: env::var("NFUA_DISKMGMT_EFIVARS")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/sys/firmware/efi/efivars")),
            fstab_path: env::var("NFUA_DISKMGMT_FSTAB")
                .ok()
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/etc/fstab")),
            user,
        }
    }

    pub fn read_booted_esp_partuuid(&self) -> Option<String> {
        // systemd-boot / shim / stub LoaderDevicePartUUID-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f
        let p = self
            .efivars_dir
            .join("LoaderDevicePartUUID-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f");
        let bytes = fs::read(p).ok()?;
        if bytes.len() < 6 {
            return None;
        }
        let u16s: Vec<u16> = bytes[4..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let s = String::from_utf16_lossy(&u16s)
            .trim_matches(|c: char| c == '\0' || c.is_whitespace())
            .to_ascii_lowercase();
        if s.is_empty() { None } else { Some(s) }
    }

    pub fn read_fstab_system_entries(&self) -> Vec<(String, String)> {
        let Ok(raw) = fs::read_to_string(&self.fstab_path) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for line in raw.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 2 || parts[0].starts_with('#') {
                continue;
            }
            let mp = parts[1].replace("\\040", " ");
            if SYSTEM_MOUNTS.contains(&mp.as_str()) {
                out.push((parts[0].to_string(), mp));
            }
        }
        out
    }

    pub fn read_crypttab_entries(&self) -> Vec<(String, String)> {
        let path = env::var("NFUA_DISKMGMT_CRYPTTAB")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                if self.fstab_path == Path::new("/etc/fstab") {
                    PathBuf::from("/etc/crypttab")
                } else {
                    self.fstab_path
                        .parent()
                        .unwrap_or_else(|| Path::new("/nonexistent"))
                        .join("crypttab")
                }
            });
        let Ok(raw) = fs::read_to_string(&path) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() >= 2 {
                out.push((parts[0].to_string(), parts[1].to_string()));
            }
        }
        out
    }

    pub fn real_path(&self, mount: &str) -> PathBuf {
        if self.root_prefix.is_empty() {
            PathBuf::from(mount)
        } else {
            PathBuf::from(format!("{}{}", self.root_prefix, mount))
        }
    }

    pub fn read_keep(&self) -> (Vec<String>, HashMap<String, String>) {
        let mut folders = Vec::new();
        let mut notes = HashMap::new();
        let Ok(raw) = fs::read_to_string(&self.keep_path) else {
            return (folders, notes);
        };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            return (folders, notes);
        };
        if let Some(arr) = v.get("folders").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    let clean = s.trim().trim_matches('/');
                    if !clean.is_empty()
                        && !clean.split('/').any(|p| p == "..")
                        && !folders.iter().any(|x| x == clean)
                    {
                        folders.push(clean.to_string());
                    }
                }
            }
        }
        if let Some(obj) = v.get("notes").and_then(Value::as_object) {
            for (k, val) in obj {
                if let Some(s) = val.as_str() {
                    let k2 = k.trim().trim_matches('/');
                    let s2 = s.trim();
                    if !k2.is_empty() && !s2.is_empty() {
                        notes.insert(k2.to_string(), s2.to_string());
                    }
                }
            }
        }
        (folders, notes)
    }

    pub fn read_protected(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        let Ok(raw) = fs::read_to_string(&self.protected_path) else {
            return out;
        };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            return out;
        };
        if let Some(arr) = v.get("disks").and_then(Value::as_array) {
            for x in arr {
                if let Some(s) = x.as_str() {
                    let clean = s.trim().to_ascii_lowercase();
                    if !clean.is_empty() {
                        out.insert(clean);
                    }
                }
            }
        }
        out
    }

    pub fn read_letters(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let Ok(raw) = fs::read_to_string(&self.explorer_cfg) else {
            return out;
        };
        let Ok(v) = serde_json::from_str::<Value>(&raw) else {
            return out;
        };
        if let Some(obj) = v.get("letters").and_then(Value::as_object) {
            for (k, val) in obj {
                if let Some(s) = val.as_str() {
                    let ch = s.trim().trim_end_matches(':').to_ascii_uppercase();
                    if ch == "-" || ch.len() != 1 || !ch.as_bytes()[0].is_ascii_uppercase() {
                        out.insert(k.clone(), String::new());
                    } else {
                        out.insert(k.clone(), ch);
                    }
                }
            }
        }
        out
    }

    pub fn read_swaps(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let Ok(raw) = fs::read_to_string(&self.swaps_path) else {
            return out;
        };
        for line in raw.lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                out.push((parts[0].replace("\\040", " "), parts[1].to_string()));
            }
        }
        out
    }

    pub fn read_reboot_targets(&self) -> (HashMap<String, String>, HashMap<String, String>, String) {
        let mut partuuid_map = HashMap::new();
        let mut names = HashMap::new();
        if self.restart_script.as_os_str().is_empty() {
            return (partuuid_map, names, String::new());
        }
        let cmd_name = self
            .restart_script
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let Ok(raw) = fs::read_to_string(&self.restart_script) else {
            return (partuuid_map, names, cmd_name);
        };
        for line in raw.lines() {
            let trimmed = line.trim();
            let Some((target, rest)) = trimmed.split_once(')') else {
                continue;
            };
            let target = target.trim();
            if target.is_empty() || !target.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            if let Some(pu) = extract_quoted(rest, "partuuid=\"") {
                partuuid_map.insert(pu.to_ascii_lowercase(), target.to_string());
                if let Some(nm) = extract_quoted(rest, "name=\"") {
                    names.insert(target.to_string(), nm);
                }
            }
        }
        (partuuid_map, names, cmd_name)
    }

    /// Fast block-device tree loader:
    /// 1. If `NFUA_DISKMGMT_LSBLK` is set (tests / stand-ins), runs that exact command.
    /// 2. Otherwise reads `/sys/block` + `/run/udev/data` + `/proc/self/mountinfo` + `statvfs`
    ///    natively in ~1–2 ms, falling back to `lsblk -J` if needed.
    pub fn read_block_devices(&self) -> Result<Vec<Value>, String> {
        if let Some(ref cmd) = self.lsblk_cmd {
            return run_lsblk_cmd(cmd);
        }
        if let Ok(devs) = read_sysfs_block_devices() {
            if !devs.is_empty() {
                return Ok(devs);
            }
        }
        run_lsblk_default()
    }

    pub fn read_udisks_dump(&self) -> String {
        let out = Command::new(&self.udisksctl)
            .arg("dump")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output();
        match out {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
            _ => String::new(),
        }
    }

    pub fn read_smart_attrs(&self, drive_path: &str) -> Option<Value> {
        let name = drive_path.rsplit('/').next()?;
        if name.is_empty() {
            return None;
        }
        if let Some(ref dir) = self.smart_attrs_dir {
            let p = dir.join(format!("{name}.json"));
            let raw = fs::read_to_string(p).ok()?;
            return serde_json::from_str(&raw).ok();
        }
        None
    }
}

fn extract_quoted(haystack: &str, prefix: &str) -> Option<String> {
    let idx = haystack.find(prefix)?;
    let rest = &haystack[idx + prefix.len()..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn read_boot_script(path: &Path) -> PathBuf {
    let Ok(raw) = fs::read_to_string(path) else {
        return PathBuf::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return PathBuf::new();
    };
    let Some(s) = v.get("restart_script").and_then(Value::as_str) else {
        return PathBuf::new();
    };
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("~/") {
        let home = env::var("HOME").unwrap_or_default();
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(s)
    }
}

fn current_username() -> String {
    if let Ok(u) = env::var("USER") {
        if !u.is_empty() {
            return u;
        }
    }
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            if let Ok(s) = std::ffi::CStr::from_ptr((*pw).pw_name).to_str() {
                return s.to_string();
            }
        }
    }
    "user".to_string()
}

fn run_lsblk_cmd(cmd: &str) -> Result<Vec<Value>, String> {
    let parts = split_shell_words(cmd);
    if parts.is_empty() {
        return Err("empty NFUA_DISKMGMT_LSBLK".into());
    }
    let out = Command::new(&parts[0])
        .args(&parts[1..])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("lsblk failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "lsblk failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let val: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("lsblk json parse failed: {e}"))?;
    Ok(val
        .get("blockdevices")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

fn run_lsblk_default() -> Result<Vec<Value>, String> {
    let out = Command::new("lsblk")
        .args(["-J", "-b", "-o", LSBLK_COLS])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("lsblk failed: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "lsblk failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let val: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("lsblk json parse failed: {e}"))?;
    Ok(val
        .get("blockdevices")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

pub fn split_shell_words(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut esc = false;
    for ch in cmd.chars() {
        if esc {
            cur.push(ch);
            esc = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            esc = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn read_active_swap_ids() -> (HashSet<String>, HashSet<String>) {
    let mut ids = HashSet::new();
    let mut paths = HashSet::new();
    let swaps_path = env::var("NFUA_DISKMGMT_SWAPS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/proc/swaps".to_string());
    let Ok(raw) = fs::read_to_string(swaps_path) else {
        return (ids, paths);
    };
    for line in raw.lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 && parts[1] == "partition" {
            let p = parts[0].replace("\\040", " ");
            if let Ok(md) = fs::metadata(&p) {
                let rdev = md.rdev();
                if rdev != 0 {
                    let maj = libc::major(rdev);
                    let min = libc::minor(rdev);
                    ids.insert(format!("{maj}:{min}"));
                }
            }
            if let Ok(canon) = fs::canonicalize(&p) {
                paths.insert(canon.to_string_lossy().into_owned());
            }
            paths.insert(p);
        }
    }
    (ids, paths)
}

fn collect_btrfs_mounts_by_uuid(mounts_by_dev: &MountMaps) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    let Ok(rd) = fs::read_dir("/sys/class/block") else {
        return map;
    };
    for ent in rd.flatten() {
        let kname = ent.file_name().to_string_lossy().into_owned();
        let sys_p = ent.path();
        let dev_id = read_trimmed(&sys_p.join("dev")).unwrap_or_default();
        if dev_id.is_empty() {
            continue;
        }
        let udev = read_udev_block(&dev_id);
        if udev.get("ID_FS_TYPE").map(String::as_str) != Some("btrfs") {
            continue;
        }
        let Some(uuid) = udev.get("ID_FS_UUID").filter(|s| !s.is_empty()) else {
            continue;
        };
        let mps = mounts_for(mounts_by_dev, &format!("/dev/{kname}"), &dev_id);
        if !mps.is_empty() {
            let entry = map.entry(uuid.clone()).or_default();
            for m in mps {
                if !entry.contains(&m) {
                    entry.push(m);
                }
            }
        }
    }
    map
}

fn collect_sysfs_holders_info(
    kname: &str,
    mounts_by_dev: &MountMaps,
    swap_dev_ids: &HashSet<String>,
    swap_paths: &HashSet<String>,
    btrfs_mounts: &HashMap<String, Vec<String>>,
) -> (Vec<String>, Vec<String>, Vec<String>, bool) {
    let mut held_mounts = Vec::new();
    let mut held_paths = Vec::new();
    let mut holders = Vec::new();
    let mut held_swap = false;
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(kname.to_string());
    queue.push_back(kname.to_string());

    while let Some(cur) = queue.pop_front() {
        let holders_dir = PathBuf::from(format!("/sys/class/block/{cur}/holders"));
        let Ok(rd) = fs::read_dir(&holders_dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let hk = ent.file_name().to_string_lossy().into_owned();
            if hk.is_empty() || !visited.insert(hk.clone()) {
                continue;
            }
            holders.push(hk.clone());
            let h_sys = PathBuf::from(format!("/sys/class/block/{hk}"));
            let h_dev_id = read_trimmed(&h_sys.join("dev")).unwrap_or_default();
            let h_dev_path = format!("/dev/{hk}");
            held_paths.push(h_dev_path.clone());
            if let Some(dm_name) = read_trimmed(&h_sys.join("dm/name")) {
                if !dm_name.is_empty() {
                    held_paths.push(format!("/dev/mapper/{dm_name}"));
                }
            }
            for mp in mounts_for(mounts_by_dev, &h_dev_path, &h_dev_id) {
                if !held_mounts.contains(&mp) {
                    held_mounts.push(mp);
                }
            }
            let h_udev = read_udev_block(&h_dev_id);
            if h_udev.get("ID_FS_TYPE").map(String::as_str) == Some("btrfs") {
                if let Some(uuid) = h_udev.get("ID_FS_UUID") {
                    if let Some(extra_mps) = btrfs_mounts.get(uuid) {
                        for mp in extra_mps {
                            if !held_mounts.contains(mp) {
                                held_mounts.push(mp.clone());
                            }
                        }
                    }
                }
            }
            if (!h_dev_id.is_empty() && swap_dev_ids.contains(&h_dev_id))
                || swap_paths.contains(&h_dev_path)
            {
                held_swap = true;
            }
            queue.push_back(hk);
        }
    }
    held_mounts.sort_by_key(|m| mount_rank(m));
    (held_mounts, held_paths, holders, held_swap)
}

/// Fast zero-subprocess native reader using `/sys/block`, `/run/udev/data/b*`,
/// `/proc/self/mountinfo`, and `libc::statvfs`.
fn read_sysfs_block_devices() -> Result<Vec<Value>, String> {
    let entries = fs::read_dir("/sys/block").map_err(|e| e.to_string())?;
    let mounts_by_dev = read_mountinfo_map();
    let (swap_dev_ids, swap_paths) = read_active_swap_ids();
    let btrfs_mounts = collect_btrfs_mounts_by_uuid(&mounts_by_dev);
    let mut devices = Vec::new();

    for entry in entries.flatten() {
        let kname = entry.file_name().to_string_lossy().into_owned();
        if kname.starts_with("zram")
            || kname.starts_with("ram")
            || kname.starts_with("loop")
            || kname.starts_with("nbd")
            || kname.starts_with("dm-")
        {
            continue;
        }
        let sys_path = entry.path();
        let dev_id = read_trimmed(&sys_path.join("dev")).unwrap_or_default();
        let udev = read_udev_block(&dev_id);
        let sectors = read_u64(&sys_path.join("size")).unwrap_or(0);
        let log_sec = read_u64(&sys_path.join("queue/logical_block_size")).unwrap_or(512);
        let diskseq = read_u64(&sys_path.join("diskseq"));
        let size = sectors.saturating_mul(512);
        let is_rom = kname.starts_with("sr")
            || udev.get("ID_TYPE").map(|s| s.as_str()) == Some("cd");
        if !is_rom && size == 0 {
            continue;
        }
        let path = format!("/dev/{kname}");
        let model = read_trimmed(&sys_path.join("device/model"))
            .or_else(|| udev.get("ID_MODEL").cloned())
            .unwrap_or_default()
            .replace('_', " ");
        let vendor = read_trimmed(&sys_path.join("device/vendor"))
            .or_else(|| udev.get("ID_VENDOR").cloned())
            .unwrap_or_default();
        let rev = read_trimmed(&sys_path.join("device/rev"))
            .or_else(|| udev.get("ID_REVISION").cloned())
            .unwrap_or_default();
        let serial = udev
            .get("ID_SERIAL_SHORT")
            .cloned()
            .or_else(|| read_trimmed(&sys_path.join("device/serial")))
            .unwrap_or_default();
        let wwn = udev.get("ID_WWN").cloned().unwrap_or_default();
        let tran = detect_transport(&kname, &sys_path, &udev);
        let rota = read_u64(&sys_path.join("queue/rotational")).unwrap_or(0) != 0;
        let rm = read_u64(&sys_path.join("removable")).unwrap_or(0) != 0;
        let ro = read_u64(&sys_path.join("ro")).unwrap_or(0) != 0;
        let hotplug = rm || tran == "usb" || tran == "mmc";
        let pttype = udev.get("ID_PART_TABLE_TYPE").cloned();
        let ptuuid = udev.get("ID_PART_TABLE_UUID").cloned();
        let fstype = udev.get("ID_FS_TYPE").cloned();
        let fsver = udev.get("ID_FS_VERSION").cloned();
        let label = udev
            .get("ID_FS_LABEL_ENC")
            .map(|s| unescape_udev(s))
            .or_else(|| udev.get("ID_FS_LABEL").cloned());
        let uuid = udev.get("ID_FS_UUID").cloned();

        let mut disk_mounts = mounts_for(&mounts_by_dev, &path, &dev_id);
        if fstype.as_deref() == Some("btrfs") {
            if let Some(ref bu) = uuid {
                if let Some(extra) = btrfs_mounts.get(bu) {
                    for mp in extra {
                        if !disk_mounts.contains(mp) {
                            disk_mounts.push(mp.clone());
                        }
                    }
                    disk_mounts.sort_by_key(|m| mount_rank(m));
                }
            }
        }
        let (d_held_mounts, d_held_paths, d_holders, d_held_swap) = collect_sysfs_holders_info(
            &kname,
            &mounts_by_dev,
            &swap_dev_ids,
            &swap_paths,
            &btrfs_mounts,
        );
        let (fsavail, fssize, fsused) = disk_mounts
            .first()
            .and_then(|m| statvfs_sizes(m))
            .map(|(a, t, u)| (Some(a), Some(t), Some(u)))
            .unwrap_or((None, None, None));

        // Enumerate child partitions inside /sys/block/<kname>/<kname>*
        let mut children = Vec::new();
        if let Ok(sub) = fs::read_dir(&sys_path) {
            for se in sub.flatten() {
                let pname = se.file_name().to_string_lossy().into_owned();
                if !pname.starts_with(&kname) || pname == kname {
                    continue;
                }
                let ppath = se.path();
                if !ppath.join("partition").exists() {
                    continue;
                }
                let p_dev_id = read_trimmed(&ppath.join("dev")).unwrap_or_default();
                let p_udev = read_udev_block(&p_dev_id);
                let p_start = read_u64(&ppath.join("start"));
                let p_sectors = read_u64(&ppath.join("size")).unwrap_or(0);
                let p_size = p_sectors.saturating_mul(512);
                let p_devpath = format!("/dev/{pname}");
                let p_fstype = p_udev.get("ID_FS_TYPE").cloned();
                let p_uuid = p_udev.get("ID_FS_UUID").cloned();
                let mut p_mounts = mounts_for(&mounts_by_dev, &p_devpath, &p_dev_id);
                if p_fstype.as_deref() == Some("btrfs") {
                    if let Some(ref bu) = p_uuid {
                        if let Some(extra) = btrfs_mounts.get(bu) {
                            for mp in extra {
                                if !p_mounts.contains(mp) {
                                    p_mounts.push(mp.clone());
                                }
                            }
                            p_mounts.sort_by_key(|m| mount_rank(m));
                        }
                    }
                }
                let (p_held_mounts, p_held_paths, p_holders, p_held_swap) =
                    collect_sysfs_holders_info(
                        &pname,
                        &mounts_by_dev,
                        &swap_dev_ids,
                        &swap_paths,
                        &btrfs_mounts,
                    );
                let (pa, pt, pu) = p_mounts
                    .first()
                    .and_then(|m| statvfs_sizes(m))
                    .map(|(a, t, u)| (Some(a), Some(t), Some(u)))
                    .unwrap_or((None, None, None));
                let p_parttype = p_udev.get("ID_PART_ENTRY_TYPE").cloned();
                let p_parttypename = p_parttype
                    .as_deref()
                    .map(parttype_display_name)
                    .filter(|s| !s.is_empty());

                children.push(json!({
                    "name": pname,
                    "kname": pname,
                    "path": p_devpath,
                    "type": "part",
                    "size": p_size,
                    "fstype": p_fstype,
                    "fsver": p_udev.get("ID_FS_VERSION"),
                    "label": p_udev.get("ID_FS_LABEL_ENC").map(|s| unescape_udev(s)).or_else(|| p_udev.get("ID_FS_LABEL").cloned()),
                    "uuid": p_uuid,
                    "partuuid": p_udev.get("ID_PART_ENTRY_UUID"),
                    "parttype": p_parttype,
                    "parttypename": p_parttypename,
                    "partlabel": p_udev.get("ID_PART_ENTRY_NAME").map(|s| unescape_udev(s)),
                    "partflags": p_udev.get("ID_PART_ENTRY_FLAGS"),
                    "pttype": pttype,
                    "ptuuid": ptuuid,
                    "mountpoints": p_mounts,
                    "held_mounts": p_held_mounts,
                    "held_paths": p_held_paths,
                    "holders": p_holders,
                    "held_swap": p_held_swap,
                    "fsavail": pa,
                    "fssize": pt,
                    "fsused": pu,
                    "pkname": kname,
                    "start": p_start,
                    "log-sec": log_sec,
                }));
            }
        }

        devices.push(json!({
            "name": kname,
            "kname": kname,
            "path": path,
            "type": if is_rom { "rom" } else { "disk" },
            "size": size,
            "fstype": fstype,
            "fsver": fsver,
            "label": label,
            "uuid": uuid,
            "pttype": pttype,
            "ptuuid": ptuuid,
            "mountpoints": disk_mounts,
            "held_mounts": d_held_mounts,
            "held_paths": d_held_paths,
            "holders": d_holders,
            "held_swap": d_held_swap,
            "fsavail": fsavail,
            "fssize": fssize,
            "fsused": fsused,
            "model": model,
            "serial": serial,
            "vendor": vendor,
            "tran": tran,
            "rota": rota,
            "rm": rm,
            "ro": ro,
            "hotplug": hotplug,
            "log-sec": log_sec,
            "diskseq": diskseq,
            "wwn": wwn,
            "rev": rev,
            "children": children,
        }));
    }

    Ok(devices)
}

fn read_trimmed(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

fn read_u64(p: &Path) -> Option<u64> {
    read_trimmed(p)?.parse().ok()
}

fn read_udev_block(dev_id: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if dev_id.is_empty() {
        return map;
    }
    let path = format!("/run/udev/data/b{dev_id}");
    let Ok(raw) = fs::read_to_string(path) else {
        return map;
    };
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("E:") {
            if let Some((k, v)) = rest.split_once('=') {
                map.insert(k.to_string(), v.to_string());
            }
        }
    }
    map
}

fn unescape_udev(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() && bytes[i + 1] == b'x' {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 2]), hex_val(bytes[i + 3])) {
                out.push((hi << 4) | lo);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn detect_transport(kname: &str, sys_path: &Path, udev: &HashMap<String, String>) -> String {
    if kname.starts_with("nvme") {
        return "nvme".into();
    }
    if kname.starts_with("mmcblk") {
        return "mmc".into();
    }
    if kname.starts_with("vd") {
        return "virtio".into();
    }
    if let Some(bus) = udev.get("ID_BUS") {
        if bus == "usb" {
            return "usb".into();
        }
        if bus == "ata" {
            if udev.get("ID_ATA_SATA").map(|s| s.as_str()) == Some("1") {
                return "sata".into();
            }
            return "ata".into();
        }
        return bus.clone();
    }
    if let Ok(canon) = fs::canonicalize(sys_path) {
        let s = canon.to_string_lossy();
        if s.contains("/usb") {
            return "usb".into();
        }
        if s.contains("/ata") {
            return "sata".into();
        }
    }
    String::new()
}

fn parttype_display_name(pt: &str) -> String {
    match pt.to_ascii_lowercase().as_str() {
        EFI_TYPE | MBR_EFI => "EFI System".into(),
        MSR_TYPE => "Reserved partition".into(),
        RECOVERY_TYPE | "0x27" => "Recovery partition".into(),
        BASIC_DATA => "Basic data".into(),
        LINUX_FS | "0x83" => "Linux filesystem".into(),
        LINUX_SWAP | "0x82" => "Linux swap".into(),
        _ => String::new(),
    }
}

fn read_mountinfo_map() -> (HashMap<String, Vec<String>>, HashMap<String, Vec<String>>) {
    let mut by_dev_path: HashMap<String, Vec<String>> = HashMap::new();
    let mut by_maj_min: HashMap<String, Vec<String>> = HashMap::new();
    let Ok(raw) = fs::read_to_string("/proc/self/mountinfo") else {
        return (by_dev_path, by_maj_min);
    };
    for line in raw.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let lparts: Vec<&str> = left.split_whitespace().collect();
        let rparts: Vec<&str> = right.split_whitespace().collect();
        if lparts.len() < 5 || rparts.len() < 2 {
            continue;
        }
        let maj_min = lparts[2].to_string();
        let mp = unescape_octal(lparts[4]);
        let src = rparts[1];
        if src.starts_with("/dev/") {
            let v = by_dev_path.entry(src.to_string()).or_default();
            if !v.contains(&mp) {
                v.push(mp.clone());
            }
        }
        let vm = by_maj_min.entry(maj_min).or_default();
        if !vm.contains(&mp) {
            vm.push(mp);
        }
    }
    (by_dev_path, by_maj_min)
}

type MountMaps = (HashMap<String, Vec<String>>, HashMap<String, Vec<String>>);

fn mounts_for(
    maps: &MountMaps,
    dev_path: &str,
    dev_id: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(v) = maps.0.get(dev_path) {
        for m in v {
            if !out.contains(m) {
                out.push(m.clone());
            }
        }
    }
    if !dev_id.is_empty() {
        if let Some(v) = maps.1.get(dev_id) {
            for m in v {
                if !out.contains(m) {
                    out.push(m.clone());
                }
            }
        }
    }
    out.sort_by_key(|m| mount_rank(m));
    out
}

fn unescape_octal(s: &str) -> String {
    s.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

fn statvfs_sizes(mount_point: &str) -> Option<(u64, u64, u64)> {
    let c = CString::new(mount_point).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return None;
    }
    let frsize = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    let total = (st.f_blocks as u64).saturating_mul(frsize);
    let avail = (st.f_bavail as u64).saturating_mul(frsize);
    let free_root = (st.f_bfree as u64).saturating_mul(frsize);
    let used = total.saturating_sub(free_root);
    Some((avail, total, used))
}

fn is_snapshot_mount(m: &str) -> bool {
    m.to_ascii_lowercase()
        .split('/')
        .filter(|p| !p.is_empty())
        .any(|p| p == ".snapshots" || p == "snapshots" || p == "snapshot" || p.starts_with("@snapshot"))
}

fn mount_rank(m: &str) -> (u8, u8, u8, usize, String) {
    if m == "/" {
        return (0, 0, 0, 1, m.to_string());
    }
    let snap = if is_snapshot_mount(m) { 1 } else { 0 };
    let cat = if m == "/boot/efi" || m.starts_with("/boot/efi/") {
        1
    } else if m == "/boot" || m.starts_with("/boot/") {
        2
    } else if m == "/efi" || m.starts_with("/efi/") {
        3
    } else if m == "/home" || m.starts_with("/home/") {
        4
    } else if m == "/run/media" || m.starts_with("/run/media/") {
        5
    } else if m == "/mnt" || m.starts_with("/mnt/") {
        6
    } else {
        7
    };
    (1, snap, cat, m.len(), m.to_string())
}

pub fn primary_mount(mounts: &[String]) -> &str {
    mounts
        .iter()
        .min_by_key(|m| mount_rank(m))
        .map(|s| s.as_str())
        .unwrap_or("")
}

fn parse_mounts_json(node: &Value) -> Vec<String> {
    let mut raw: Vec<String> = Vec::new();
    if let Some(arr) = node.get("mountpoints").and_then(Value::as_array) {
        for v in arr {
            if let Some(s) = v.as_str() {
                if !s.is_empty() && !raw.iter().any(|x| x == s) {
                    raw.push(s.to_string());
                }
            }
        }
    } else if let Some(s) = node.get("mountpoint").and_then(Value::as_str) {
        if !s.is_empty() {
            raw.push(s.to_string());
        }
    }
    raw.sort_by_key(|m| mount_rank(m));
    raw
}

// ---------------------------------------------------------------------------
// UDisks2 dump parser + SMART plausibility check
// ---------------------------------------------------------------------------

pub type UdisksDump = HashMap<String, HashMap<String, HashMap<String, String>>>;

pub fn parse_udisks_dump(text: &str) -> UdisksDump {
    let mut objs: UdisksDump = HashMap::new();
    let mut cur_obj: Option<String> = None;
    let mut cur_iface: Option<String> = None;
    let mut cur_key: Option<String> = None;

    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with("/org/") && line.trim_end().ends_with(':') {
            let path = line.trim().trim_end_matches(':').to_string();
            objs.entry(path.clone()).or_default();
            cur_obj = Some(path);
            cur_iface = None;
            cur_key = None;
            continue;
        }
        let Some(ref obj_name) = cur_obj else {
            continue;
        };
        if let Some(rest) = line.strip_prefix("  ") {
            if !rest.starts_with(' ') && rest.starts_with("org.freedesktop.") && rest.trim_end().ends_with(':') {
                let iface = rest.trim().trim_end_matches(':').to_string();
                objs.entry(obj_name.clone())
                    .or_default()
                    .entry(iface.clone())
                    .or_default();
                cur_iface = Some(iface);
                cur_key = None;
                continue;
            }
        }
        let Some(ref iface_name) = cur_iface else {
            continue;
        };
        if let Some(rest) = line.strip_prefix("    ") {
            if !rest.starts_with(' ') {
                if let Some((k, v)) = rest.split_once(':') {
                    let key = k.trim().to_string();
                    let val = v.trim().to_string();
                    objs.entry(obj_name.clone())
                        .or_default()
                        .entry(iface_name.clone())
                        .or_default()
                        .insert(key.clone(), val);
                    cur_key = Some(key);
                    continue;
                }
            }
        }
        if let Some(ref key_name) = cur_key {
            if let Some(entry) = objs
                .get_mut(obj_name)
                .and_then(|o| o.get_mut(iface_name))
                .and_then(|i| i.get_mut(key_name))
            {
                entry.push('\n');
                entry.push_str(line.trim());
            }
        }
    }
    objs
}

fn parse_f64(s: Option<&String>) -> Option<f64> {
    s?.trim().parse::<f64>().ok()
}

pub fn smart_of(
    objs: &UdisksDump,
    device: &str,
    src: &Source,
    disk_size: u64,
    now_secs: Option<f64>,
) -> SmartInfo {
    let mut drive_path: Option<String> = None;
    for ifaces in objs.values() {
        if let Some(block) = ifaces.get("org.freedesktop.UDisks2.Block") {
            if block.get("Device").map(|s| s.as_str()) == Some(device) {
                if let Some(d) = block.get("Drive") {
                    drive_path = Some(d.trim_matches('\'').to_string());
                    break;
                }
            }
        }
    }
    let Some(dp) = drive_path else {
        return SmartInfo::unavailable("udisks does not know this drive");
    };
    let Some(d) = objs.get(&dp) else {
        return SmartInfo::unavailable("udisks does not know this drive");
    };

    let mut out = SmartInfo {
        available: false,
        drive: dp.rsplit('/').next().unwrap_or("").to_string(),
        firmware: d
            .get("org.freedesktop.UDisks2.Drive")
            .and_then(|dr| dr.get("Revision"))
            .cloned()
            .unwrap_or_default(),
        ..Default::default()
    };

    if let Some(ata) = d.get("org.freedesktop.UDisks2.Drive.Ata") {
        out.kind = "ATA".into();
        if ata.get("SmartSupported").map(|s| s.as_str()) != Some("true") {
            out.why = "the drive does not support SMART".into();
            return out;
        }
        if ata.get("SmartEnabled").map(|s| s.as_str()) != Some("true") {
            out.why = "SMART is switched off on the drive".into();
            return out;
        }
        if parse_f64(ata.get("SmartUpdated")).unwrap_or(0.0) == 0.0 {
            out.why = "not read yet (needs administrator to read the drive directly)".into();
            return out;
        }
        let failing = ata.get("SmartFailing").map(|s| s.as_str()) == Some("true");
        let bad = parse_f64(ata.get("SmartNumBadSectors")).unwrap_or(0.0) as i64;
        let att = parse_f64(ata.get("SmartNumAttributesFailing")).unwrap_or(0.0) as i64;
        let past = parse_f64(ata.get("SmartNumAttributesFailedInThePast")).unwrap_or(0.0) as i64;
        out.available = true;
        out.failing = failing;
        out.bad_sectors = bad;
        out.attributes_failing = att;
        out.attributes_failed_past = past;
        out.selftest = ata.get("SmartSelftestStatus").cloned().unwrap_or_default();
        if let Some(k) = parse_f64(ata.get("SmartTemperature")) {
            if k > 0.0 {
                out.temperature_c = Some((k - 273.15).round() as i64);
            }
        }
        if let Some(secs) = parse_f64(ata.get("SmartPowerOnSeconds")) {
            if secs > 0.0 {
                out.power_on_hours = Some((secs / 3600.0).floor() as i64);
            }
        }
        out.health = if failing {
            "Failing"
        } else if bad != 0 || att != 0 {
            "Warning"
        } else {
            "OK"
        }
        .into();
    } else if let Some(nvme) = d.get("org.freedesktop.UDisks2.NVMe.Controller") {
        out.kind = "NVMe".into();
        if parse_f64(nvme.get("SmartUpdated")).unwrap_or(0.0) == 0.0 {
            out.why = "not read yet (needs administrator to read the drive directly)".into();
            return out;
        }
        let warn: Vec<String> = nvme
            .get("SmartCriticalWarning")
            .map(|s| {
                s.split(|c: char| c.is_whitespace() || matches!(c, ',' | '[' | ']' | '\''))
                    .filter(|w| !w.is_empty())
                    .map(|w| w.to_string())
                    .collect()
            })
            .unwrap_or_default();
        out.available = true;
        out.failing = !warn.is_empty();
        out.critical_warnings = warn;
        out.selftest = nvme.get("SmartSelftestStatus").cloned().unwrap_or_default();
        if let Some(k) = parse_f64(nvme.get("SmartTemperature")) {
            if k > 0.0 {
                out.temperature_c = Some((k - 273.15).round() as i64);
            }
        }
        if let Some(h) = parse_f64(nvme.get("SmartPowerOnHours")) {
            if h > 0.0 {
                out.power_on_hours = Some(h.floor() as i64);
            }
        }
        out.health = if out.failing { "Failing" } else { "OK" }.into();
    } else {
        out.why = "udisks has no SMART data for this kind of drive".into();
        return out;
    }

    if out.available {
        let attrs = src.read_smart_attrs(&dp);
        let why = check_smart_implausible(&out, attrs.as_ref(), disk_size, now_secs);
        if !why.is_empty() {
            out.unreliable = why;
            out.reported_health = out.health.clone();
            out.health = "Unreliable".into();
        }
    }
    out
}

pub fn check_smart_implausible(
    smart: &SmartInfo,
    attrs: Option<&Value>,
    size: u64,
    now_secs: Option<f64>,
) -> Vec<String> {
    let now = now_secs.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(1_800_000_000.0)
    });
    let mut why = Vec::new();
    if let Some(c) = smart.temperature_c {
        if c <= TEMP_MIN_C || c > TEMP_MAX_C {
            why.push(format!("temperature {c} \u{00b0}C"));
        }
    }
    if let Some(h) = smart.power_on_hours {
        if h < 0 {
            why.push(format!("a negative power-on time ({h} hours)"));
        } else if (h as f64) > (now - SMART_SINCE) / 3600.0 {
            why.push(format!(
                "powered on for {} hours, longer than drives have existed with SMART (since 1995)",
                format_commas(h as u64)
            ));
        }
    }

    let mut cycles: Option<i64> = None;
    if smart.kind == "ATA" {
        let bad = smart.bad_sectors;
        if bad < 0 || (size > 0 && (bad as u64) > size / 512) {
            why.push(format!(
                "{} bad sectors, more than the drive has",
                if bad >= 0 {
                    format_commas(bad as u64)
                } else {
                    bad.to_string()
                }
            ));
        }
        for (n, what) in [
            (smart.attributes_failing, "failing"),
            (smart.attributes_failed_past, "failed in the past"),
        ] {
            if !(0..=ATA_MAX_ATTRIBUTES).contains(&n) {
                why.push(format!(
                    "{n} attributes {what} (a drive has at most {ATA_MAX_ATTRIBUTES})"
                ));
            }
        }
        if let Some(arr) = attrs.and_then(Value::as_array) {
            for a in arr {
                if let Some(row) = a.as_array() {
                    if row.get(1).and_then(Value::as_str) == Some("power-cycle-count") {
                        cycles = row.get(6).and_then(Value::as_i64);
                    }
                }
            }
        }
    } else if smart.kind == "NVMe" {
        if let Some(obj) = attrs.and_then(Value::as_object) {
            cycles = obj.get("power_cycles").and_then(Value::as_i64);
            if let Some(used) = obj.get("percent_used").and_then(Value::as_i64) {
                if used > 255 {
                    why.push(format!(
                        "{used} % of its life used (the drive can report 255 % at most)"
                    ));
                }
            }
            if let Some(wrote) = obj.get("total_data_written").and_then(Value::as_u64) {
                if size > 0 && (wrote as u128) > (size as u128) * MAX_FULL_WRITES {
                    why.push(format!(
                        "{} written: more than a million times its own size",
                        format_human_size(wrote)
                    ));
                }
            }
        }
    }
    if let Some(cy) = cycles {
        if cy < 0 {
            why.push("a negative power cycle count".into());
        } else if cy == 0 && smart.power_on_hours.unwrap_or(0) >= 1 {
            why.push(format!(
                "0 power cycles, yet powered on for {} hours",
                format_commas(smart.power_on_hours.unwrap_or(0) as u64)
            ));
        }
    }
    why
}

// ---------------------------------------------------------------------------
// Complete Disk Layout + 3-Tier Safety Classification
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Layout {
    pub disks: Vec<Disk>,
    pub roms: Vec<Disk>,
    pub volumes: Vec<Volume>,
    pub volume_map: HashMap<String, usize>,
    pub keep: Vec<String>,
    pub keep_notes: HashMap<String, String>,
    pub reboot: HashMap<String, String>,
    pub reboot_names: HashMap<String, String>,
    pub reboot_cmd: String,
    pub user: String,
    pub root_prefix: String,
    pub proc_dir: PathBuf,
}

fn disk_sort_key(node: &Value) -> (bool, u8, usize, String) {
    let k = node
        .get("kname")
        .or_else(|| node.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let is_rom = node.get("type").and_then(Value::as_str) == Some("rom");
    let group = if k.starts_with("nvme") {
        0
    } else if k.starts_with("sd") || k.starts_with("vd") || k.starts_with("hd") {
        1
    } else {
        2
    };
    (is_rom, group, k.len(), k)
}

fn parse_part_num(disk_kname: &str, vol_kname: &str) -> usize {
    let suffix = vol_kname.strip_prefix(disk_kname).unwrap_or(vol_kname);
    let digits: String = suffix
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    digits.parse().unwrap_or(0)
}

impl Layout {
    pub fn scan(src: &Source, read_smart: bool) -> Result<Self, String> {
        let tree = src.read_block_devices()?;
        let swaps = src.read_swaps();
        let letters = src.read_letters();
        let extra = src.read_protected();
        let (keep, keep_notes) = src.read_keep();
        let (reboot, reboot_names, reboot_cmd) = src.read_reboot_targets();
        let objs = if read_smart {
            parse_udisks_dump(&src.read_udisks_dump())
        } else {
            HashMap::new()
        };

        Self::from_nodes(
            tree,
            swaps,
            letters,
            extra,
            keep,
            keep_notes,
            reboot,
            reboot_names,
            reboot_cmd,
            objs,
            read_smart,
            src,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn from_nodes(
        tree: Vec<Value>,
        swaps: Vec<(String, String)>,
        letters: HashMap<String, String>,
        extra: HashSet<String>,
        keep: Vec<String>,
        keep_notes: HashMap<String, String>,
        reboot: HashMap<String, String>,
        reboot_names: HashMap<String, String>,
        reboot_cmd: String,
        objs: UdisksDump,
        read_smart: bool,
        src: &Source,
    ) -> Result<Self, String> {
        let mut nodes: Vec<Value> = tree
            .into_iter()
            .filter(|n| matches!(n.get("type").and_then(Value::as_str), Some("disk" | "rom")))
            .collect();
        nodes.sort_by_key(disk_sort_key);

        let mut disks = Vec::new();
        let mut roms = Vec::new();
        let mut volumes: Vec<Volume> = Vec::new();

        let mut num = 0usize;
        let mut rom_num = 0usize;

        for n in &nodes {
            let k = n
                .get("kname")
                .or_else(|| n.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let is_rom = n.get("type").and_then(Value::as_str) == Some("rom");
            let size = n.get("size").and_then(Value::as_u64).unwrap_or(0);
            if k.starts_with("zram")
                || k.starts_with("ram")
                || k.starts_with("loop")
                || k.starts_with("nbd")
                || (!is_rom && size == 0)
            {
                continue;
            }
            let dnum = if is_rom {
                let x = rom_num;
                rom_num += 1;
                x
            } else {
                let x = num;
                num += 1;
                x
            };
            let path = n
                .get("path")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("/dev/{k}"));
            let pttype = n
                .get("pttype")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let sector = n.get("log-sec").and_then(Value::as_u64).unwrap_or(512).max(512);
            let rm = n.get("rm").and_then(Value::as_bool).unwrap_or(false)
                || n.get("hotplug").and_then(Value::as_bool).unwrap_or(false);
            let model = n
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();

            let mut d = Disk {
                id: k.to_string(),
                kname: k.to_string(),
                path: path.clone(),
                number: dnum,
                is_rom,
                size,
                model: model.clone(),
                vendor: n
                    .get("vendor")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                serial: n
                    .get("serial")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                wwn: n
                    .get("wwn")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                rev: n
                    .get("rev")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                tran: n
                    .get("tran")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                rota: n.get("rota").and_then(Value::as_bool).unwrap_or(false),
                removable: rm,
                ro: n.get("ro").and_then(Value::as_bool).unwrap_or(false),
                pttype: pttype.clone(),
                ptuuid: n
                    .get("ptuuid")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                sector,
                diskseq: n.get("diskseq").and_then(Value::as_u64),
                whole_fstype: n
                    .get("fstype")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                volume_ids: Vec::new(),
                segments: Vec::new(),
                hidden_parts: Vec::new(),
                refuse: String::new(),
                danger: Vec::new(),
                boots: String::new(),
                smart: SmartInfo::unavailable("not read"),
            };

            // Fill partitions & unallocated gaps (plus whole-disk crypt/lvm/raid holders!)
            let mut kids: Vec<&Value> = n
                .get("children")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter(|c| c.get("type").and_then(Value::as_str) == Some("part"))
                        .collect()
                })
                .unwrap_or_default();
            let has_non_part_holders = n
                .get("children")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .any(|c| c.get("type").and_then(Value::as_str) != Some("part"))
                })
                .unwrap_or(false)
                || !n
                    .get("held_mounts")
                    .and_then(Value::as_array)
                    .map(|a| a.is_empty())
                    .unwrap_or(true)
                || n.get("held_swap").and_then(Value::as_bool).unwrap_or(false);

            if kids.is_empty() && (!d.whole_fstype.is_empty() || d.is_rom || has_non_part_holders) {
                if !(d.is_rom && d.whole_fstype.is_empty() && !has_non_part_holders) {
                    let v = build_volume(n, &d, true);
                    d.volume_ids.push(v.id.clone());
                    d.segments.push(Segment::Volume(v.id.clone()));
                    volumes.push(v);
                }
            } else {
                kids.sort_by_key(|c| c.get("start").and_then(Value::as_u64).unwrap_or(0));
                // Linux sysfs `start` is ALWAYS in 512-byte sectors even on 4K logical-sector drives.
                // Do all gap math strictly in bytes!
                let mut pos_bytes: u64 = if !d.pttype.is_empty() { MIB } else { 0 };
                let sec = d.sector;
                let end_usable_bytes = d
                    .size
                    .saturating_sub(if d.pttype == "gpt" { 34u64.saturating_mul(sec) } else { 0 });

                for c in kids {
                    let v = build_volume(c, &d, false);
                    if v.is_extended() {
                        continue;
                    }
                    let st_bytes = v.start.unwrap_or(0).saturating_mul(512);
                    if v.start.is_some()
                        && st_bytes > pos_bytes
                        && st_bytes.saturating_sub(pos_bytes) >= GAP_MIN
                    {
                        d.segments.push(Segment::Gap(Gap {
                            id: format!("{}:free@{}", d.kname, pos_bytes),
                            disk_id: d.id.clone(),
                            disk_number: d.number,
                            start: pos_bytes,
                            size: st_bytes - pos_bytes,
                            disk_refuse: String::new(),
                        }));
                    }
                    pos_bytes = pos_bytes.max(st_bytes.saturating_add(v.size));
                    if v.is_msr() {
                        d.hidden_parts.push((
                            v.path.clone(),
                            if v.parttypename.is_empty() {
                                v.parttype.clone()
                            } else {
                                v.parttypename.clone()
                            },
                            v.size,
                        ));
                        continue;
                    }
                    d.volume_ids.push(v.id.clone());
                    d.segments.push(Segment::Volume(v.id.clone()));
                    volumes.push(v);
                }

                if !d.pttype.is_empty()
                    && end_usable_bytes > pos_bytes
                    && end_usable_bytes.saturating_sub(pos_bytes) >= GAP_MIN
                {
                    d.segments.push(Segment::Gap(Gap {
                        id: format!("{}:free@{}", d.kname, pos_bytes),
                        disk_id: d.id.clone(),
                        disk_number: d.number,
                        start: pos_bytes,
                        size: end_usable_bytes - pos_bytes,
                        disk_refuse: String::new(),
                    }));
                }
                if d.pttype.is_empty() && d.volume_ids.is_empty() && d.size > 0 {
                    d.segments.push(Segment::Gap(Gap {
                        id: format!("{}:free@0", d.kname),
                        disk_id: d.id.clone(),
                        disk_number: d.number,
                        start: 0,
                        size: d.size,
                        disk_refuse: String::new(),
                    }));
                }
            }

            if !objs.is_empty() {
                d.smart = smart_of(&objs, &d.path, src, d.size, None);
            } else if read_smart {
                d.smart = SmartInfo::unavailable("udisks did not answer");
            }

            if is_rom {
                roms.push(d);
            } else {
                disks.push(d);
            }
        }

        // Propagate mounts across multi-device Btrfs volumes sharing the same UUID
        let mut btrfs_by_uuid: HashMap<String, Vec<String>> = HashMap::new();
        for v in &volumes {
            if v.fstype == "btrfs" && !v.uuid.is_empty() {
                let entry = btrfs_by_uuid.entry(v.uuid.clone()).or_default();
                for m in v.mounts.iter().chain(v.held_mounts.iter()) {
                    if !entry.contains(m) {
                        entry.push(m.clone());
                    }
                }
            }
        }
        for v in &mut volumes {
            if v.fstype == "btrfs" && !v.uuid.is_empty() {
                if let Some(shared) = btrfs_by_uuid.get(&v.uuid) {
                    for m in shared {
                        if !v.mounts.contains(m) {
                            v.mounts.push(m.clone());
                        }
                    }
                    v.mounts.sort_by_key(|m| mount_rank(m));
                }
            }
        }

        let mut volume_map = HashMap::new();
        for (i, v) in volumes.iter().enumerate() {
            volume_map.insert(v.id.clone(), i);
        }

        let mut lay = Self {
            disks,
            roms,
            volumes,
            volume_map,
            keep,
            keep_notes,
            reboot,
            reboot_names,
            reboot_cmd,
            user: src.user.clone(),
            root_prefix: src.root_prefix.clone(),
            proc_dir: src.proc_dir.clone(),
        };
        lay.compute_flags(&swaps);
        lay.compute_letters(&letters);
        lay.compute_protection(&extra, &swaps, src);
        Ok(lay)
    }

    fn holds_path(&self, vol_idx: usize, path: &str) -> bool {
        let mut best: Option<(usize, usize)> = None;
        for (idx, vol) in self.volumes.iter().enumerate() {
            for m in &vol.mounts {
                let prefix = format!("{}/", m.trim_end_matches('/'));
                if (path == m || path.starts_with(&prefix))
                    && (best.is_none() || m.len() > best.unwrap().1)
                {
                    best = Some((idx, m.len()));
                }
            }
        }
        best.map(|(idx, _)| idx == vol_idx).unwrap_or(false)
    }

    fn compute_flags(&mut self, swaps: &[(String, String)]) {
        let swap_files: Vec<&str> = swaps
            .iter()
            .filter(|(_, t)| t == "file")
            .map(|(p, _)| p.as_str())
            .collect();
        let swap_devs: HashSet<&str> = swaps
            .iter()
            .filter(|(_, t)| t == "partition")
            .map(|(p, _)| p.as_str())
            .collect();

        let holds_swap_file: Vec<bool> = (0..self.volumes.len())
            .map(|i| swap_files.iter().any(|p| self.holds_path(i, p)))
            .collect();

        for (i, v) in self.volumes.iter_mut().enumerate() {
            let mut f = Vec::new();
            if v.mounts.iter().any(|m| m == "/") || v.held_mounts.iter().any(|m| m == "/") {
                f.push("System".to_string());
                f.push("Boot".to_string());
            }
            if swap_devs.contains(v.path.as_str())
                || v.held_swap
                || v.held_paths.iter().any(|p| swap_devs.contains(p.as_str()))
            {
                v.swap = true;
                f.push("Page File".to_string());
            } else if holds_swap_file[i] {
                f.push("Page File".to_string());
            }
            if v.disk_pttype == "dos" && v.partflags.eq_ignore_ascii_case("0x80") {
                f.push("Active".to_string());
            }
            v.flags = f;
        }
    }

    fn compute_letters(&mut self, letters: &HashMap<String, String>) {
        let mut used: HashSet<String> = HashSet::new();
        let mut pending: Vec<(usize, String)> = Vec::new();

        for (i, v) in self.volumes.iter_mut().enumerate() {
            if v.is_efi() {
                continue;
            }
            let (key, legacy) = if v.mounts.iter().any(|m| m == "/") {
                ("/".to_string(), "/".to_string())
            } else {
                let k = if !v.uuid.is_empty() {
                    v.uuid.clone()
                } else if !v.label.is_empty() {
                    v.label.clone()
                } else {
                    v.path.clone()
                };
                let leg = if !v.label.is_empty() {
                    v.label.clone()
                } else if !v.uuid.is_empty() {
                    v.uuid.clone()
                } else {
                    v.path.clone()
                };
                (k, leg)
            };
            if let Some(let_s) = letters.get(&key) {
                if let_s.len() == 1
                    && let_s.as_bytes()[0].is_ascii_uppercase()
                    && !used.contains(let_s)
                {
                    v.letter = let_s.clone();
                    used.insert(let_s.clone());
                }
            } else if legacy != key {
                pending.push((i, legacy));
            }
        }
        for (i, legacy) in pending {
            if let Some(let_s) = letters.get(&legacy) {
                if let_s.len() == 1
                    && let_s.as_bytes()[0].is_ascii_uppercase()
                    && !used.contains(let_s)
                {
                    self.volumes[i].letter = let_s.clone();
                    used.insert(let_s.clone());
                }
            }
        }
    }

    fn look_inside(&self, v: &Volume, src: &Source) -> VolumeContents {
        let mut c = VolumeContents::default();
        if !v.mounted() || v.fstype == "swap" {
            return c;
        }
        for mp in &v.mounts {
            let top = src.real_path(mp);
            if c.os.is_none() {
                if let Ok(raw) = fs::read_to_string(top.join("etc/os-release")) {
                    let pretty = raw
                        .lines()
                        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                        .map(|s| s.trim().trim_matches('"').to_string())
                        .unwrap_or_else(|| "Linux".to_string());
                    c.os = Some(pretty);
                }
            }
            if !c.other_os {
                let mut sys_dir = top.clone();
                sys_dir.push(concat!("Win", "dows"));
                sys_dir.push("System32");
                if sys_dir.is_dir() {
                    c.other_os = true;
                }
            }
            for k in &self.keep {
                if top.join(k).is_dir() && !c.keep.contains(k) {
                    c.keep.push(k.clone());
                }
            }
            for k in STEAM_DIRS {
                if top.join(k).is_dir() && !c.steam.iter().any(|x| x == k) {
                    c.steam.push((*k).to_string());
                }
            }
        }
        c
    }

    fn compute_protection(
        &mut self,
        extra: &HashSet<String>,
        swaps: &[(String, String)],
        src: &Source,
    ) {
        let swap_devs: HashSet<&str> = swaps
            .iter()
            .filter(|(_, t)| t == "partition")
            .map(|(p, _)| p.as_str())
            .collect();
        let swap_files: Vec<&str> = swaps
            .iter()
            .filter(|(_, t)| t == "file")
            .map(|(p, _)| p.as_str())
            .collect();

        let holds_swap_file: Vec<bool> = (0..self.volumes.len())
            .map(|i| swap_files.iter().any(|p| self.holds_path(i, p)))
            .collect();

        // First inspect mounted volume contents
        for i in 0..self.volumes.len() {
            let c = self.look_inside(&self.volumes[i], src);
            self.volumes[i].contents = c;
        }

        let user_roots = [
            format!("/run/media/{}/", self.user),
            format!("/media/{}/", self.user),
            "/media/".to_string(),
        ];

        let booted_esp = src.read_booted_esp_partuuid();
        let fstab_sys = src.read_fstab_system_entries();
        let crypttab_entries = src.read_crypttab_entries();

        let spec_matches_volume = |raw_spec: &str, v: &Volume| -> bool {
            let spec = raw_spec.trim().trim_matches(['"', '\'']);
            if spec.is_empty() {
                return false;
            }
            if spec == v.path {
                return true;
            }
            if let Some((k, val)) = spec.split_once('=') {
                let clean = val.trim_matches(['"', '\'']);
                if k.eq_ignore_ascii_case("UUID") {
                    return !v.uuid.is_empty() && clean.eq_ignore_ascii_case(&v.uuid);
                }
                if k.eq_ignore_ascii_case("PARTUUID") {
                    return !v.partuuid.is_empty() && clean.eq_ignore_ascii_case(&v.partuuid);
                }
                if k.eq_ignore_ascii_case("LABEL") {
                    return !v.label.is_empty() && clean == v.label;
                }
                if k.eq_ignore_ascii_case("PARTLABEL") {
                    let by_pl = format!("/dev/disk/by-partlabel/{clean}");
                    if let Ok(real) = fs::canonicalize(&by_pl) {
                        return real.to_string_lossy() == v.path;
                    }
                    return false;
                }
            }
            if let Some(u) = spec.strip_prefix("/dev/disk/by-uuid/") {
                if !v.uuid.is_empty() && u.eq_ignore_ascii_case(&v.uuid) {
                    return true;
                }
            }
            if let Some(pu) = spec.strip_prefix("/dev/disk/by-partuuid/") {
                if !v.partuuid.is_empty() && pu.eq_ignore_ascii_case(&v.partuuid) {
                    return true;
                }
            }
            if let Some(lb) = spec.strip_prefix("/dev/disk/by-label/") {
                if !v.label.is_empty() && (lb == v.label || lb.replace("\\x20", " ") == v.label) {
                    return true;
                }
            }
            if spec.starts_with("/dev/") {
                if let Ok(real) = fs::canonicalize(spec) {
                    if real.to_string_lossy() == v.path {
                        return true;
                    }
                }
            }
            false
        };

        // Evaluate disks + roms
        let num_disks = self.disks.len();
        let total = num_disks + self.roms.len();
        for di in 0..total {
            let vol_indices: Vec<usize> = {
                let d = if di < num_disks {
                    &self.disks[di]
                } else {
                    &self.roms[di - num_disks]
                };
                d.volume_ids
                    .iter()
                    .filter_map(|id| self.volume_map.get(id).copied())
                    .collect()
            };

            let mut child_own_refuses: Vec<(usize, String, bool)> = Vec::with_capacity(vol_indices.len());
            let mut any_child_sys = false;
            let mut first_child_refuse = String::new();
            for &vi in &vol_indices {
                let v = &self.volumes[vi];
                let sysm: Vec<String> = v
                    .mounts
                    .iter()
                    .chain(v.held_mounts.iter())
                    .filter(|m| SYSTEM_MOUNTS.contains(&m.as_str()))
                    .cloned()
                    .collect();
                let fstab_match = fstab_sys
                    .iter()
                    .find_map(|(spec, mp)| spec_matches_volume(spec, v).then(|| mp.clone()));
                let crypttab_match = crypttab_entries
                    .iter()
                    .find_map(|(target, spec)| spec_matches_volume(spec, v).then(|| target.clone()));
                let is_booted_esp = v.is_efi()
                    && booted_esp
                        .as_deref()
                        .is_some_and(|b| !v.partuuid.is_empty() && v.partuuid.eq_ignore_ascii_case(b));
                let is_swap = v.swap
                    || v.held_swap
                    || swap_devs.contains(v.path.as_str())
                    || v.held_paths.iter().any(|p| swap_devs.contains(p.as_str()));

                let (own, is_sys) = if !sysm.is_empty() {
                    let via = if v.mounts.iter().any(|m| SYSTEM_MOUNTS.contains(&m.as_str())) {
                        format!(
                            "in use by the running system (mounted at {})",
                            primary_mount(&sysm)
                        )
                    } else {
                        format!(
                            "in use by the running system via mapped/encrypted volume (mounted at {})",
                            primary_mount(&sysm)
                        )
                    };
                    (via, true)
                } else if is_booted_esp {
                    (
                        "booted EFI System Partition (efivars LoaderDevicePartUUID)".to_string(),
                        true,
                    )
                } else if let Some(fmp) = fstab_match {
                    (
                        format!("configured in /etc/fstab as a system mount ({fmp})"),
                        true,
                    )
                } else if let Some(ct_target) = crypttab_match {
                    (
                        format!("configured in /etc/crypttab ({ct_target})"),
                        true,
                    )
                } else if is_swap {
                    ("in use as swap".to_string(), true)
                } else if holds_swap_file[vi] {
                    ("holds the active swap file".to_string(), true)
                } else if matches!(
                    v.fstype.as_str(),
                    "LVM2_member" | "linux_raid_member" | "zfs_member"
                ) {
                    (format!("part of a {} set", v.fs_name()), false)
                } else if v.fstype == "crypto_LUKS" && !v.held_mounts.is_empty() {
                    (
                        format!(
                            "unlocked encrypted volume in use (mounted at {})",
                            primary_mount(&v.held_mounts)
                        ),
                        false,
                    )
                } else {
                    (String::new(), false)
                };
                if is_sys {
                    any_child_sys = true;
                }
                if !own.is_empty() && first_child_refuse.is_empty() {
                    first_child_refuse = own.clone();
                }
                child_own_refuses.push((vi, own, is_sys));
            }

            let has_sys = any_child_sys;
            let has_efi = vol_indices.iter().any(|&vi| self.volumes[vi].is_efi());
            let has_linux_fs = vol_indices.iter().any(|&vi| {
                LINUX_ROOT_FS.contains(&self.volumes[vi].fstype.as_str())
                    || self.volumes[vi].contents.os.is_some()
            });
            let has_other_os = vol_indices.iter().any(|&vi| {
                matches!(self.volumes[vi].fstype.as_str(), "ntfs" | "ntfs3")
                    || self.volumes[vi].contents.other_os
            });

            let d = if di < num_disks {
                &mut self.disks[di]
            } else {
                &mut self.roms[di - num_disks]
            };

            if has_sys {
                d.refuse = "the disk of the running system".to_string();
            } else if !first_child_refuse.is_empty() {
                d.refuse = format!("holds a protected volume ({first_child_refuse})");
            }
            if has_efi {
                d.boots = if has_linux_fs {
                    "linux"
                } else if has_other_os {
                    "other_os"
                } else {
                    "other"
                }
                .to_string();
                if d.refuse.is_empty() {
                    let msg = match d.boots.as_str() {
                        "linux" => "a bootable Linux system (EFI System Partition + Linux file system)",
                        "other_os" => "a bootable other-OS system (EFI System Partition + NTFS volume)",
                        _ => "a bootable disk (it holds an EFI System Partition)",
                    };
                    d.danger.push(msg.to_string());
                }
            }

            let ids = [
                d.serial.to_ascii_lowercase(),
                d.wwn.to_ascii_lowercase(),
                d.ptuuid.to_ascii_lowercase(),
                d.path.to_ascii_lowercase(),
                d.kname.to_ascii_lowercase(),
            ];
            if d.refuse.is_empty() && ids.iter().any(|x| !x.is_empty() && extra.contains(x)) {
                d.danger
                    .push("on your protected-disk list (protected.json)".to_string());
            }

            // Propagate disk_refuse to gaps
            let d_refuse = d.refuse.clone();
            let d_danger = d.danger.clone();
            let d_boots = d.boots.clone();
            for seg in &mut d.segments {
                if let Segment::Gap(g) = seg {
                    g.disk_refuse = d_refuse.clone();
                }
            }

            // Classify each volume on this disk
            for (vi, own, _) in child_own_refuses {
                let v = &mut self.volumes[vi];
                v.disk_refuse = d_refuse.clone();
                v.disk_boots = d_boots.clone();
                v.refuse = own.clone();
                if own.is_empty() {
                    let mut dz = d_danger.clone();
                    if v.is_efi() {
                        dz.insert(0, "an EFI System Partition (a computer boots from it)".into());
                    }
                    if v.fstype == "crypto_LUKS" {
                        dz.push("locked encrypted volume (LUKS — contents hidden until unlocked)".into());
                    }
                    if let Some(ref os) = v.contents.os {
                        dz.push(format!("holds an installed system: {os}"));
                    }
                    if v.contents.other_os {
                        dz.push("holds an installed OS (System32)".into());
                    }
                    for k in &v.contents.keep {
                        dz.push(format!("holds {k}, a folder you asked to keep"));
                    }
                    v.danger = dz;
                }
                v.mount_why = compute_mount_why(v);
                v.unmount_why = compute_unmount_why(v, &user_roots);
            }
        }
    }

    pub fn all_disks(&self) -> impl Iterator<Item = &Disk> {
        self.disks.iter().chain(self.roms.iter())
    }

    pub fn volume(&self, id: &str) -> Option<&Volume> {
        self.volume_map.get(id).and_then(|&i| self.volumes.get(i))
    }

    pub fn disk(&self, id: &str) -> Option<&Disk> {
        self.all_disks().find(|d| d.id == id)
    }

    pub fn item(&self, id: &str) -> Option<ItemRef<'_>> {
        for d in self.all_disks() {
            if d.id == id {
                return Some(ItemRef::Disk(d));
            }
            for seg in &d.segments {
                match seg {
                    Segment::Volume(vid) if vid == id => {
                        if let Some(v) = self.volume(vid) {
                            return Some(ItemRef::Volume(v));
                        }
                    }
                    Segment::Gap(g) if g.id == id => {
                        return Some(ItemRef::Gap(g, d));
                    }
                    _ => {}
                }
            }
        }
        None
    }

    pub fn find(&self, key: &str) -> Option<ItemRef<'_>> {
        let k = key.trim();
        if k.is_empty() {
            return None;
        }
        for d in self.all_disks() {
            if k == d.id || k == d.path || k.eq_ignore_ascii_case(&d.name()) {
                return Some(ItemRef::Disk(d));
            }
        }
        let k_letter = k.trim_end_matches(':').to_ascii_uppercase();
        for v in &self.volumes {
            if k == v.id
                || k == v.path
                || (!v.uuid.is_empty() && k == v.uuid)
                || (!v.label.is_empty() && k == v.label)
                || k == v.name()
                || v.mounts.iter().any(|m| m == k)
            {
                return Some(ItemRef::Volume(v));
            }
            if !v.letter.is_empty() && k_letter.len() == 1 && k_letter == v.letter {
                return Some(ItemRef::Volume(v));
            }
        }
        if k.starts_with("/dev/") {
            if let Ok(real) = fs::canonicalize(k) {
                let rs = real.to_string_lossy();
                for d in self.all_disks() {
                    if rs == d.path {
                        return Some(ItemRef::Disk(d));
                    }
                }
                for v in &self.volumes {
                    if rs == v.path {
                        return Some(ItemRef::Volume(v));
                    }
                }
            }
        }
        None
    }

    pub fn counts_json(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("disks".into(), json!(self.disks.len()));
        m.insert("cdroms".into(), json!(self.roms.len()));
        m.insert("volumes".into(), json!(self.volumes.len()));
        m.insert(
            "mounted".into(),
            json!(self.volumes.iter().filter(|v| v.mounted()).count()),
        );
        m.insert(
            "protected_volumes".into(),
            json!(self.volumes.iter().filter(|v| v.protected()).count()),
        );
        m.insert(
            "protected_disks".into(),
            json!(self.disks.iter().filter(|d| d.protected()).count()),
        );
        m.insert(
            "tier_a".into(),
            json!(self
                .volumes
                .iter()
                .filter(|v| v.tier() == SafetyTier::A)
                .count()),
        );
        m.insert(
            "tier_b".into(),
            json!(self
                .volumes
                .iter()
                .filter(|v| v.tier() == SafetyTier::B)
                .count()),
        );
        m.insert(
            "tier_c".into(),
            json!(self
                .volumes
                .iter()
                .filter(|v| v.tier() == SafetyTier::C)
                .count()),
        );
        m.insert(
            "mountable".into(),
            json!(self.volumes.iter().filter(|v| v.mount_why.is_empty()).count()),
        );
        m.insert(
            "unmountable".into(),
            json!(self
                .volumes
                .iter()
                .filter(|v| v.unmount_why.is_empty())
                .count()),
        );
        m.insert(
            "smart_failing".into(),
            json!(self
                .disks
                .iter()
                .filter(|d| d.smart.failing && d.smart.unreliable.is_empty())
                .count()),
        );
        m.insert(
            "smart_unreliable".into(),
            json!(self
                .disks
                .iter()
                .filter(|d| !d.smart.unreliable.is_empty())
                .count()),
        );
        m
    }

    pub fn as_json(&self) -> Value {
        let vol_by_id: HashMap<String, Volume> = self
            .volumes
            .iter()
            .map(|v| (v.id.clone(), v.clone()))
            .collect();
        json!({
            "disks": self.disks.iter().map(|d| d.as_json(&vol_by_id)).collect::<Vec<_>>(),
            "cdroms": self.roms.iter().map(|d| d.as_json(&vol_by_id)).collect::<Vec<_>>(),
            "volumes": self.volumes.iter().map(|v| v.as_json()).collect::<Vec<_>>(),
            "counts": Value::Object(self.counts_json()),
        })
    }

    pub fn text_list(&self) -> String {
        let mut lines = Vec::new();
        for d in self.all_disks() {
            let ref_tag = if !d.refuse.is_empty() {
                format!("  [A refused: {}]", d.refuse)
            } else {
                String::new()
            };
            let b_tag = if !d.danger.is_empty() {
                format!("  [B: {}]", d.danger.join("; "))
            } else {
                String::new()
            };
            lines.push(format!(
                "{}  {}  {}  {}  {}{}{}",
                d.name(),
                d.display_model(),
                format_gb(d.size),
                d.style(),
                d.status(),
                ref_tag,
                b_tag
            ));
            for s in &d.segments {
                match s {
                    Segment::Gap(g) => {
                        lines.push(format!("    Unallocated  {}", format_gb(g.size)));
                    }
                    Segment::Volume(vid) => {
                        if let Some(v) = self.volume(vid) {
                            let mps = if v.mounts.is_empty() {
                                "(not mounted)".to_string()
                            } else {
                                v.mounts.join(", ")
                            };
                            lines.push(format!(
                                "    {} {:<28} {:<6} {:<11} {:<48} {}",
                                v.tier().as_str(),
                                v.name(),
                                v.fs_name(),
                                format_gb(v.capacity()),
                                v.status(),
                                mps
                            ));
                        }
                    }
                }
            }
        }
        lines.join("\n")
    }

    pub fn snapshot_key(&self) -> String {
        let mut b = BTreeMap::new();
        for d in self.all_disks() {
            b.insert(
                format!("d:{}", d.id),
                format!(
                    "{}:{}:{}:{}:{}:{}:{}:{:?}",
                    d.size,
                    d.pttype,
                    d.status(),
                    d.volume_ids.len(),
                    d.serial,
                    d.wwn,
                    d.ptuuid,
                    d.diskseq
                ),
            );
        }
        for v in &self.volumes {
            b.insert(
                format!("v:{}", v.id),
                format!(
                    "{}:{}:{}:{}:{:?}:{:?}:{}:{}:{:?}:{:?}:{}",
                    v.size,
                    v.fstype,
                    v.label,
                    v.letter,
                    v.mounts,
                    v.fsavail,
                    v.uuid,
                    v.partuuid,
                    v.start,
                    v.held_mounts,
                    v.held_swap
                ),
            );
        }
        serde_json::to_string(&b).unwrap_or_default()
    }
}

fn collect_descendant_usage(
    node: &Value,
    skip_direct_parts: bool,
    held_mounts: &mut Vec<String>,
    held_paths: &mut Vec<String>,
    held_swap: &mut bool,
) {
    if let Some(arr) = node.get("held_mounts").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                if !s.is_empty() && !held_mounts.iter().any(|x| x == s) {
                    held_mounts.push(s.to_string());
                }
            }
        }
    }
    if let Some(arr) = node.get("held_paths").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                if !s.is_empty() && !held_paths.iter().any(|x| x == s) {
                    held_paths.push(s.to_string());
                }
            }
        }
    }
    if node.get("held_swap").and_then(Value::as_bool).unwrap_or(false) {
        *held_swap = true;
    }
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for ch in children {
            let ctype = ch.get("type").and_then(Value::as_str).unwrap_or("");
            if skip_direct_parts && ctype == "part" {
                continue;
            }
            if let Some(p) = ch.get("path").and_then(Value::as_str) {
                if !p.is_empty() && !held_paths.iter().any(|x| x == p) {
                    held_paths.push(p.to_string());
                }
            }
            for mp in parse_mounts_json(ch) {
                if mp == "[SWAP]" {
                    *held_swap = true;
                } else if !held_mounts.contains(&mp) {
                    held_mounts.push(mp);
                }
            }
            if ch.get("fstype").and_then(Value::as_str) == Some("swap") {
                if let Some(arr) = ch.get("mountpoints").and_then(Value::as_array) {
                    if arr.iter().any(|v| v.as_str() == Some("[SWAP]")) {
                        *held_swap = true;
                    }
                }
            }
            collect_descendant_usage(ch, false, held_mounts, held_paths, held_swap);
        }
    }
}

fn build_volume(node: &Value, disk: &Disk, whole_disk: bool) -> Volume {
    let kname = node
        .get("kname")
        .or_else(|| node.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let path = node
        .get("path")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("/dev/{kname}"));
    let number = if whole_disk {
        0
    } else {
        parse_part_num(&disk.kname, &kname)
    };
    let mut held_mounts = Vec::new();
    let mut held_paths = Vec::new();
    let mut held_swap = false;
    collect_descendant_usage(node, whole_disk, &mut held_mounts, &mut held_paths, &mut held_swap);
    held_mounts.sort_by_key(|m| mount_rank(m));
    let mut mounts = parse_mounts_json(node);
    let swap_here = mounts.iter().any(|m| m == "[SWAP]");
    mounts.retain(|m| m != "[SWAP]");
    Volume {
        id: kname.clone(),
        kname,
        path,
        disk_id: disk.id.clone(),
        disk_number: disk.number,
        disk_pttype: disk.pttype.clone(),
        disk_removable: disk.removable,
        disk_is_rom: disk.is_rom,
        disk_refuse: String::new(),
        disk_model: disk.display_model(),
        disk_boots: String::new(),
        size: node.get("size").and_then(Value::as_u64).unwrap_or(0),
        start: node.get("start").and_then(Value::as_u64),
        fstype: node
            .get("fstype")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        fsver: node
            .get("fsver")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        label: node
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        uuid: node
            .get("uuid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        partuuid: node
            .get("partuuid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        parttype: node
            .get("parttype")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase(),
        parttypename: node
            .get("parttypename")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        partflags: node
            .get("partflags")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        mounts,
        held_mounts,
        held_paths,
        held_swap,
        fsavail: node.get("fsavail").and_then(Value::as_u64),
        fssize: node.get("fssize").and_then(Value::as_u64),
        number,
        whole_disk,
        letter: String::new(),
        flags: Vec::new(),
        swap: swap_here,
        refuse: String::new(),
        danger: Vec::new(),
        contents: VolumeContents::default(),
        mount_why: String::new(),
        unmount_why: String::new(),
    }
}

fn compute_mount_why(v: &Volume) -> String {
    if !v.refuse.is_empty() {
        return format!("Refused: {}.", v.refuse);
    }
    if v.mounted() {
        return format!("Already mounted at {}.", v.mount_point());
    }
    if v.fstype == "crypto_LUKS" {
        return "Encrypted volume: unlocking is not in this version.".to_string();
    }
    if !MOUNTABLE_FS.contains(&v.fstype.as_str()) {
        let name = v.fs_name();
        return format!(
            "No file system Linux can mount ({}).",
            if name.is_empty() { "none" } else { &name }
        );
    }
    String::new()
}

fn compute_unmount_why(v: &Volume, user_roots: &[String]) -> String {
    if !v.refuse.is_empty() {
        return format!("Refused: {}.", v.refuse);
    }
    if !v.mounted() {
        return "Not mounted.".to_string();
    }
    let bad: Vec<String> = v
        .mounts
        .iter()
        .filter(|m| !user_roots.iter().any(|r| m.starts_with(r)))
        .cloned()
        .collect();
    if !bad.is_empty() {
        return format!(
            "Mounted by the system at {} (not by udisks): unmount it there.",
            primary_mount(&bad)
        );
    }
    String::new()
}

pub fn tier_line_for_volume(v: &Volume) -> String {
    match v.tier() {
        SafetyTier::A => format!(
            "Refused (tier A): {}. Disk Management does not change it.",
            v.refuse
        ),
        SafetyTier::B => {
            let dz = if v.danger.is_empty() {
                "it holds volumes".to_string()
            } else {
                v.danger.join("; ")
            };
            format!(
                "Tier B: {dz}. Every change asks with a red warning, a dry run and the label typed."
            )
        }
        SafetyTier::C => "Data volume (tier C): the usual warnings before a change.".to_string(),
    }
}

pub fn tier_line_for_disk(d: &Disk) -> String {
    match d.tier() {
        SafetyTier::A => format!(
            "Refused (tier A): {}. Disk Management does not change it.",
            d.refuse
        ),
        SafetyTier::B => {
            let dz = if d.danger.is_empty() {
                "it holds volumes".to_string()
            } else {
                d.danger.join("; ")
            };
            format!(
                "Tier B: {dz}. Every change asks with a red warning, a dry run and the label typed."
            )
        }
        SafetyTier::C => "No volumes: the usual warnings.".to_string(),
    }
}

pub fn device_status_line(d: &Disk) -> String {
    if d.smart.available {
        match d.smart.health.as_str() {
            "Unreliable" => "This drive's health data looks unreliable: some of its SMART values cannot be true (often the doing of a USB adapter), so no verdict is given.".into(),
            "OK" => "This device is working properly.".into(),
            _ => "SMART reports a problem with this drive: back it up.".into(),
        }
    } else {
        "This device is working properly.".into()
    }
}

pub fn smart_detail_rows(d: &Disk) -> Vec<(String, String)> {
    let s = &d.smart;
    if !s.available {
        return vec![(
            "SMART status".into(),
            format!("Not available: {}", if s.why.is_empty() { "unknown" } else { &s.why }),
        )];
    }
    let status = match s.health.as_str() {
        "OK" => "OK (the drive reports no problems)",
        "Warning" => "Warning (see the counts below)",
        "Failing" => "FAILING: back up this drive now",
        "Unreliable" => "Unreliable: this drive's health data looks unreliable, so neither OK nor failing can be trusted",
        other => other,
    };
    let mut rows = vec![("SMART status".into(), status.into())];
    if s.health == "Unreliable" {
        rows.push(("Cannot be true".into(), s.unreliable.join("; ")));
        let said = match s.reported_health.as_str() {
            "OK" => "OK",
            "Warning" => "Warning (see the counts below)",
            "Failing" => "FAILING: back up to be safe",
            other => other,
        };
        rows.push(("The drive itself says".into(), said.into()));
    }
    if let Some(t) = s.temperature_c {
        rows.push(("Temperature".into(), format!("{t} \u{00b0}C")));
    }
    if let Some(h) = s.power_on_hours {
        let h_u = h.max(0) as u64;
        rows.push((
            "Powered on".into(),
            format!(
                "{} hours ({} days)",
                format_commas(h_u),
                format_commas(h_u / 24)
            ),
        ));
    }
    if s.kind == "ATA" {
        rows.push(("Bad sectors".into(), format_commas(s.bad_sectors.max(0) as u64)));
        rows.push((
            "Attributes failing now".into(),
            format_commas(s.attributes_failing.max(0) as u64),
        ));
        rows.push((
            "Attributes failed in the past".into(),
            format_commas(s.attributes_failed_past.max(0) as u64),
        ));
    } else if s.kind == "NVMe" {
        let cw = if s.critical_warnings.is_empty() {
            "None".to_string()
        } else {
            s.critical_warnings.join(", ")
        };
        rows.push(("Critical warnings".into(), cw));
    }
    if !s.selftest.is_empty() {
        let mut chars = s.selftest.chars();
        let cap = match chars.next() {
            Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
            None => String::new(),
        };
        rows.push(("Last self-test".into(), cap));
    }
    rows.push(("Source".into(), format!("udisks (read-only, {})", s.kind)));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locked_luks_and_crypttab_and_quoted_fstab_tiers() {
        let dir = env::temp_dir().join(format!("nfua-diskmgmt-luks-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fstab = dir.join("fstab");
        let crypttab = dir.join("crypttab");
        fs::write(
            &fstab,
            "UUID=\"QUOTED-EFI\" /efi vfat defaults 0 2\n\
             /dev/disk/by-uuid/BYUUID-VAR /var ext4 defaults 0 2\n",
        )
        .unwrap();
        fs::write(&crypttab, "cryptroot UUID=\"LUKS-SYS-1\" none luks,discard\n").unwrap();

        let src = Source {
            lsblk_cmd: None,
            udisksctl: "true".into(),
            smart_attrs_dir: None,
            swaps_path: PathBuf::from("/nonexistent"),
            explorer_cfg: PathBuf::from("/nonexistent"),
            protected_path: PathBuf::from("/nonexistent"),
            keep_path: PathBuf::from("/nonexistent"),
            root_prefix: String::new(),
            restart_script: PathBuf::new(),
            proc_dir: PathBuf::from("/nonexistent"),
            efivars_dir: PathBuf::from("/nonexistent"),
            fstab_path: fstab,
            user: "testuser".into(),
        };

        let nodes = vec![
            json!({
                "name": "sda", "kname": "sda", "path": "/dev/sda", "type": "disk",
                "size": 500 * GIB, "pttype": "gpt", "log-sec": 512,
                "children": [
                    {
                        "name": "sda1", "kname": "sda1", "path": "/dev/sda1", "type": "part",
                        "size": 100 * GIB, "fstype": "crypto_LUKS", "uuid": "LUKS-SYS-1",
                        "mountpoints": [], "start": 2048, "log-sec": 512
                    }
                ]
            }),
            json!({
                "name": "sdb", "kname": "sdb", "path": "/dev/sdb", "type": "disk",
                "size": 500 * GIB, "pttype": "gpt", "log-sec": 512,
                "children": [
                    {
                        "name": "sdb1", "kname": "sdb1", "path": "/dev/sdb1", "type": "part",
                        "size": 100 * GIB, "fstype": "crypto_LUKS", "uuid": "LUKS-DATA-2",
                        "mountpoints": [], "start": 2048, "log-sec": 512
                    }
                ]
            }),
            json!({
                "name": "sdc", "kname": "sdc", "path": "/dev/sdc", "type": "disk",
                "size": 500 * GIB, "pttype": "gpt", "log-sec": 512,
                "children": [
                    {
                        "name": "sdc1", "kname": "sdc1", "path": "/dev/sdc1", "type": "part",
                        "size": 512 * MIB, "fstype": "vfat", "uuid": "QUOTED-EFI",
                        "mountpoints": [], "start": 2048, "log-sec": 512
                    },
                    {
                        "name": "sdc2", "kname": "sdc2", "path": "/dev/sdc2", "type": "part",
                        "size": 100 * GIB, "fstype": "ext4", "uuid": "BYUUID-VAR",
                        "mountpoints": [], "start": 1050624, "log-sec": 512
                    }
                ]
            }),
        ];

        let layout = Layout::from_nodes(
            nodes,
            Vec::new(),
            HashMap::new(),
            HashSet::new(),
            Vec::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            String::new(),
            UdisksDump::default(),
            false,
            &src,
        )
        .unwrap();
        let sda1 = layout.volumes.iter().find(|v| v.uuid == "LUKS-SYS-1").unwrap();
        assert_eq!(sda1.tier(), SafetyTier::A, "crypttab LUKS must be Tier A even when locked");
        assert!(sda1.refuse.contains("crypttab"));

        let sdb1 = layout.volumes.iter().find(|v| v.uuid == "LUKS-DATA-2").unwrap();
        assert_eq!(sdb1.tier(), SafetyTier::B, "other locked LUKS must be at least Tier B");
        assert!(!sdb1.danger.is_empty());

        let sdc1 = layout.volumes.iter().find(|v| v.uuid == "QUOTED-EFI").unwrap();
        assert_eq!(sdc1.tier(), SafetyTier::A, "quoted UUID in /etc/fstab must be Tier A");

        let sdc2 = layout.volumes.iter().find(|v| v.uuid == "BYUUID-VAR").unwrap();
        assert_eq!(sdc2.tier(), SafetyTier::A, "/dev/disk/by-uuid/ in /etc/fstab must be Tier A");

        let _ = fs::remove_dir_all(&dir);
    }
}
