//! Disk Management action availability, dry-run planner, 3-tier safety enforcement,
//! read-only agent/test gate, Explorer drive-letter bridge, audit logging, and
//! UDisks2 D-Bus execution (`zbus`, `auth.no_user_interaction = false`).
//!
//! Safety invariants:
//! - Tier A (running system disk, system mounts, active swap, LVM/RAID/ZFS) is ALWAYS refused.
//! - Tier B (other bootable OS disks, ESPs, installed OS, kept backups, `protected.json`,
//!   converting a disk with volumes) requires red warning + typed `confirm_word` + countdown.
//! - Tier C (data volumes) requires normal confirmation dialog.
//! - Any process with agent-session env markers (see `agent_gate`), `NFUA_DISKMGMT_READONLY`, or
//!   running in a test harness without a stand-in bus is strictly gated read-only.
//! - Never executes `sudo`, `pkexec`, `parted`, `mkfs*`, `wipefs`, or `dd`.

use std::collections::HashMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use nfua_common_rs::paths;
use serde_json::{json, Value};
use zbus::zvariant::{OwnedObjectPath, Value as ZValue};

use crate::model::{
    format_gb, format_short_size, split_shell_words, Disk, Gap, ItemRef, Layout, SafetyTier,
    Segment, Source, Volume, BASIC_DATA, GIB, LINUX_FS, MIB,
};

pub const FAT32_MAX: u64 = 32 * GIB;
pub const GPT_ABOVE: u64 = 2 * 1024 * GIB;
pub const FS_CHOICES: &[&str] = &["ntfs", "exfat", "vfat", "ext4"];

pub const NOT_ON_THIS_PC: &str =
    "Not available on this PC: Linux has no dynamic disks (spanned, striped, mirrored, RAID-5) or VHDs.";

pub const LETTER_QUESTION: &str =
    "Programs that remember files by their drive letter may not find them after this change. Continue?";

const SOFT_DANGER: &[&str] = &[
    "a bootable",
    "an EFI System Partition",
    "holds an installed system",
    "holds an installed OS",
];

/// Agent-session or tool-family env key (hashed prefixes, see `agent_gate`) or `MCP_*`.
fn is_agent_env_name(up: &str) -> bool {
    use nfua_common_rs::agent_gate::{is_agent_env_key, is_family_env_key};
    is_agent_env_key(up.as_bytes()) || is_family_env_key(up.as_bytes()) || up.starts_with("MCP_")
}

const SYSTEM_BUS_SOCKETS: &[&str] = &[
    "/run/dbus/system_bus_socket",
    "/var/run/dbus/system_bus_socket",
];

pub(crate) const UDISKS_BUS: &str = "org.freedesktop.UDisks2";
const UDISKS_ROOT: &str = "/org/freedesktop/UDisks2";
const UDISKS_IFACE: &str = "org.freedesktop.UDisks2.";
const STANDIN_IFACE: &str = "io.github.nfuaos.diskmgmt.StandIn";

pub fn action_title(action: &str) -> &'static str {
    match action {
        "format" => "Format",
        "delete" => "Delete Volume",
        "extend" => "Extend Volume",
        "shrink" => "Shrink",
        "paths" | "letter" => "Change Drive Letter and Paths",
        "active" => "Mark Partition as Active",
        "label" => "Volume Label",
        "mount" => "Mount",
        "unmount" => "Unmount",
        "new" => "New Simple Volume",
        "initialize" => "Initialize Disk",
        "convert" => "Convert Disk",
        "offline" => "Offline",
        "wipe" => "Clean and Format",
        "repair" => "Check and Repair",
        _ => "Disk Management",
    }
}

pub fn action_verb(action: &str) -> &'static str {
    match action {
        "delete" => "Delete",
        "format" => "Format",
        "convert" => "Convert",
        "unmount" => "Unmount",
        "shrink" => "Shrink",
        "extend" => "Extend",
        "label" => "Rename",
        "offline" => "Offline",
        "paths" => "Change",
        "active" => "Mark Active",
        "wipe" => "Erase and Format",
        _ => "OK",
    }
}

pub fn is_known_action(action: &str) -> bool {
    matches!(
        action,
        "format"
            | "delete"
            | "extend"
            | "shrink"
            | "paths"
            | "letter"
            | "active"
            | "label"
            | "mount"
            | "unmount"
            | "new"
            | "initialize"
            | "convert"
            | "offline"
            | "wipe"
            | "repair"
    )
}

pub fn fs_choices_for_size(size: u64) -> Vec<&'static str> {
    FS_CHOICES
        .iter()
        .copied()
        .filter(|&f| !(f == "vfat" && size > FAT32_MAX))
        .collect()
}

fn fs_label_max(fs: &str) -> Option<usize> {
    match fs {
        "ntfs" | "ntfs3" => Some(32),
        "vfat" => Some(11),
        "exfat" => Some(15),
        "ext4" | "ext3" | "ext2" => Some(16),
        "xfs" => Some(12),
        "btrfs" => Some(255),
        _ => None,
    }
}

pub fn grow_mode(fs: &str) -> Option<&'static str> {
    match fs {
        "ext4" | "ext3" => Some("any"),
        "ext2" | "ntfs" | "ntfs3" | "vfat" => Some("offline"),
        "xfs" | "btrfs" => Some("online"),
        _ => None,
    }
}

pub fn shrink_mode(fs: &str) -> Option<&'static str> {
    match fs {
        "ext4" | "ext3" | "ext2" | "ntfs" | "ntfs3" | "vfat" => Some("offline"),
        "btrfs" => Some("online"),
        _ => None,
    }
}

fn default_question(action: &str) -> &'static str {
    match action {
        "format" => {
            "Formatting erases everything on this volume. Copy what you want to keep somewhere else first. Continue?"
        }
        "delete" => {
            "Deleting removes this volume and everything on it. Copy what you want to keep somewhere else first. Continue?"
        }
        "convert" => {
            "Converting gives this disk a new, empty partition table: every volume on it is lost. Copy what you want to keep somewhere else first. Continue?"
        }
        "active" => {
            "The computer starts from the active partition, so it needs a working boot loader, or this disk will no longer start. Continue?"
        }
        "offline" => {
            "The disk is powered off and disappears from this computer until it is plugged in again. Continue?"
        }
        _ => "",
    }
}

// ---------------------------------------------------------------------------
// Read-Only Agent & Harness Gate
// ---------------------------------------------------------------------------

pub fn standin_bus_address() -> Option<String> {
    env::var("NFUA_DISKMGMT_UDISKS_BUS")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

pub fn in_harness() -> bool {
    if cfg!(test) {
        return true;
    }
    let home = env::var("HOME").unwrap_or_default();
    if home.starts_with("/tmp") || home.starts_with("/var/tmp") || home.starts_with("/dev/shm") {
        return true;
    }
    let vars = [
        "NFUA_COMMON_RESTART_TEST",
        "NFUA_NO_BUS",
        "NFUA_HIDDEN_DISPLAY",
        "NFUA_DISKMGMT_FAKE",
        "NFUA_HARNESS",
        "PYTEST_CURRENT_TEST",
        "NFUA_TEST",
        "NFUA_DISKMGMT_TEST",
        "RUST_TEST_THREADS",
    ];
    vars.iter()
        .any(|k| env::var(k).ok().filter(|v| !v.is_empty()).is_some())
}

fn has_agent_env_pairs<'a>(iter: impl Iterator<Item = &'a str>) -> bool {
    for k in iter {
        if is_agent_env_name(&k.to_ascii_uppercase()) {
            return true;
        }
    }
    false
}

/// Returns true if this process or any ancestor up to 128 levels carries an
/// agent session marker variable (hashed agent-session / tool-family prefixes, `MCP_*`,
/// `NFUA_AGENT_READONLY`).
pub fn agent_ancestry() -> bool {
    let keys: Vec<String> = env::vars().map(|(k, _)| k).collect();
    if has_agent_env_pairs(keys.iter().map(|s| s.as_str()))
        || nfua_common_rs::agent_gate::current_env_is_agent()
    {
        return true;
    }
    let mut pid = unsafe { libc::getppid() };
    for _ in 0..128 {
        if pid <= 1 {
            break;
        }
        let env_path = format!("/proc/{pid}/environ");
        if let Ok(bytes) = fs::read(&env_path) {
            for entry in bytes.split(|&b| b == 0) {
                if let Ok(s) = std::str::from_utf8(entry) {
                    if let Some((k, v)) = s.split_once('=') {
                        if is_agent_env_name(&k.to_ascii_uppercase())
                            || nfua_common_rs::agent_gate::is_agent_env_pair(k.as_bytes(), v.as_bytes())
                        {
                            return true;
                        }
                    }
                }
            }
        }
        let Some(ppid) = parent_pid_of(pid) else {
            break;
        };
        if ppid == pid || ppid <= 1 {
            break;
        }
        pid = ppid;
    }
    false
}

fn parent_pid_of(pid: i32) -> Option<i32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = stat.rfind(')')?;
    let after = stat.get(rparen + 2..)?;
    let fields: Vec<&str> = after.split_whitespace().collect();
    // fields[0] = state, fields[1] = ppid
    fields.get(1)?.parse().ok()
}

/// Returns `None` when a disk mutation may proceed via UDisks2, else the refusal reason.
/// Stand-in test bus (`NFUA_DISKMGMT_UDISKS_BUS`) is allowed for isolated mock tests;
/// real system bus is strictly blocked from agent sessions, read-only mode, or test harnesses.
pub fn mutation_gate() -> Option<String> {
    if env::var("NFUA_DISKMGMT_READONLY")
        .ok()
        .filter(|v| !v.is_empty() && v != "0")
        .is_some()
    {
        return Some("Read-only mode ($NFUA_DISKMGMT_READONLY): nothing is changed.".into());
    }
    if standin_bus_address().is_some() {
        return None;
    }
    if in_harness() {
        return Some("Inside a test harness only the stand-in udisks may be changed.".into());
    }
    if agent_ancestry() {
        return Some(
            "Started from an automation session (agent-session marker variables): Disk \
             Management only shows the disks there and plans changes (dry run). To change a \
             disk, open Disk Management from the Start menu, the Power menu or the Run box \
             (diskmgmt.msc)."
                .into(),
        );
    }
    None
}

pub fn letter_gate() -> Option<String> {
    if env::var("NFUA_DISKMGMT_EXPLORER")
        .ok()
        .filter(|s| !s.is_empty())
        .is_some()
        && in_harness()
    {
        return None;
    }
    if env::var("NFUA_DISKMGMT_READONLY")
        .ok()
        .filter(|v| !v.is_empty() && v != "0")
        .is_some()
    {
        return Some("Read-only mode ($NFUA_DISKMGMT_READONLY): nothing is changed.".into());
    }
    if in_harness() {
        return Some("Inside a test harness only the stand-in Explorer may be changed.".into());
    }
    if agent_ancestry() {
        return Some(
            "Started from an automation session: drive letters are read-only here (dry run only)."
                .into(),
        );
    }
    None
}

// ---------------------------------------------------------------------------
// Tier & Availability Rules
// ---------------------------------------------------------------------------

pub fn is_removable_disk(d: &Disk) -> bool {
    !d.is_rom && (d.removable || matches!(d.tran.as_str(), "usb" | "mmc"))
}

pub fn tier_of(lay: &Layout, item: &ItemRef<'_>, action: &str) -> SafetyTier {
    if action == "mount" {
        return SafetyTier::C;
    }
    if action == "letter" {
        return match item {
            ItemRef::Volume(v) if v.protected() => SafetyTier::A,
            _ => SafetyTier::C,
        };
    }
    match item {
        ItemRef::Gap(g, _) => g.tier(),
        ItemRef::Volume(v) => v.tier(),
        ItemRef::Disk(d) => {
            if d.protected() {
                return SafetyTier::A;
            }
            if action == "wipe" {
                let mut hard = d
                    .danger
                    .iter()
                    .any(|x| !SOFT_DANGER.iter().any(|p| x.starts_with(p)));
                if !hard {
                    hard = d.volume_ids.iter().any(|vid| {
                        lay.volume(vid)
                            .map(|v| {
                                v.danger
                                    .iter()
                                    .any(|x| !SOFT_DANGER.iter().any(|p| x.starts_with(p)))
                            })
                            .unwrap_or(false)
                    });
                }
                return if hard { SafetyTier::B } else { SafetyTier::C };
            }
            if !d.danger.is_empty() {
                return SafetyTier::B;
            }
            if action == "convert" && !d.volume_ids.is_empty() {
                return SafetyTier::B;
            }
            if action == "offline"
                && d.volume_ids
                    .iter()
                    .any(|vid| lay.volume(vid).map(|v| !v.danger.is_empty()).unwrap_or(false))
            {
                return SafetyTier::B;
            }
            SafetyTier::C
        }
    }
}

fn tier_a_refusal(action: &str, vol: Option<&Volume>, why: &str) -> String {
    let sysvol = vol
        .map(|v| v.mounts.iter().any(|m| m == "/"))
        .unwrap_or(false);
    match action {
        "format" => {
            if sysvol {
                format!(
                    "You cannot format this volume: the running Linux system is on it, and formatting it would stop the computer. ({why})"
                )
            } else {
                format!("You cannot format this volume: {why}.")
            }
        }
        "delete" => {
            if vol.map(|v| v.is_efi()).unwrap_or(false) {
                "You cannot delete the EFI System Partition: the running system started from it."
                    .into()
            } else if sysvol {
                "You cannot delete the system partition: Linux runs from it.".into()
            } else {
                format!("You cannot delete this volume: {why}.")
            }
        }
        "paths" | "letter" => format!(
            "Disk Management cannot modify the drive letter or paths of your system volume or boot volume ({why})."
        ),
        "extend" | "shrink" | "new" | "active" => {
            "The partition table of the disk of the running system cannot be changed while Linux runs from it.".into()
        }
        "initialize" | "convert" | "offline" | "wipe" => {
            let verb = match action {
                "initialize" => "initialize",
                "convert" => "convert",
                "offline" => "take offline",
                _ => "clean",
            };
            format!(
                "This is the disk of the running system: Disk Management cannot {verb} it."
            )
        }
        _ => format!("Refused: {why}."),
    }
}

pub fn next_gap_after<'a>(lay: &'a Layout, v: &Volume) -> Option<&'a Gap> {
    let d = lay.disk(&v.disk_id)?;
    let idx = d.segments.iter().position(|s| s.id() == v.id)?;
    match d.segments.get(idx + 1) {
        Some(Segment::Gap(g)) => Some(g),
        _ => None,
    }
}

pub fn wipe_why(lay: &Layout, d: &Disk) -> Option<String> {
    if d.is_rom {
        return Some("Not for a CD or DVD drive.".into());
    }
    if d.protected() {
        return Some(tier_a_refusal("wipe", None, &d.refuse));
    }
    if !is_removable_disk(d) {
        return Some(
            "Clean and Format is for removable drives (USB sticks, SD cards). An internal disk is changed volume by volume.".into(),
        );
    }
    if d.ro {
        return Some("The drive is write-protected.".into());
    }
    if d.size == 0 {
        return Some("No medium in the drive.".into());
    }
    for vid in &d.volume_ids {
        if let Some(v) = lay.volume(vid) {
            if v.protected() {
                return Some(format!(
                    "{} is {}: the drive cannot be cleaned.",
                    v.name(),
                    v.refuse
                ));
            }
        }
    }
    None
}

/// Returns `None` when the action is offered for `item`, or `Some(reason)` when disabled/refused.
pub fn available(lay: &Layout, item: &ItemRef<'_>, action: &str) -> Option<String> {
    if matches!(
        action,
        "spanned" | "striped" | "mirrored" | "raid5" | "mirror" | "dynamic" | "vhd"
    ) {
        return Some(NOT_ON_THIS_PC.into());
    }
    match item {
        ItemRef::Volume(v) => {
            if !matches!(
                action,
                "mount"
                    | "unmount"
                    | "active"
                    | "paths"
                    | "letter"
                    | "format"
                    | "extend"
                    | "shrink"
                    | "delete"
                    | "label"
                    | "repair"
            ) {
                return Some("Not for a volume.".into());
            }
            if v.disk_is_rom {
                return match action {
                    "mount" => (!v.mount_why.is_empty()).then(|| v.mount_why.clone()),
                    "unmount" => (!v.unmount_why.is_empty()).then(|| v.unmount_why.clone()),
                    _ => Some("A CD or DVD cannot be changed here.".into()),
                };
            }
            if action == "mount" {
                return (!v.mount_why.is_empty()).then(|| v.mount_why.clone());
            }
            if action == "unmount" {
                return (!v.unmount_why.is_empty()).then(|| v.unmount_why.clone());
            }
            if v.protected() {
                return Some(tier_a_refusal(action, Some(v), &v.refuse));
            }
            if !v.disk_refuse.is_empty()
                && matches!(action, "format" | "delete" | "extend" | "shrink" | "active")
            {
                return Some(tier_a_refusal(action, None, &v.disk_refuse));
            }
            if action == "repair" {
                if !matches!(v.fstype.as_str(), "ntfs" | "ntfs3") {
                    return Some(
                        "Check and Repair is for NTFS volumes. Other file systems are checked when they are mounted.".into(),
                    );
                }
                if v.mounted() && !v.unmount_why.is_empty() && !v.unmount_why.starts_with("Not mounted") {
                    return Some(format!(
                        "It is checked unmounted, and it cannot be unmounted: {}",
                        v.unmount_why
                    ));
                }
                return None;
            }
            if v.whole_disk && matches!(action, "delete" | "extend" | "shrink" | "active") {
                return Some(
                    "The file system fills the whole disk (no partition table): only Format works on it.".into(),
                );
            }
            match action {
                "active" => {
                    if v.disk_pttype != "dos" {
                        return Some(
                            "Only partitions on an MBR disk can be marked as active (this disk is GPT).".into(),
                        );
                    }
                    if v.number > 4 {
                        return Some(
                            "A logical drive cannot be marked as active: only a primary partition can.".into(),
                        );
                    }
                    if v.flags.iter().any(|f| f == "Active") {
                        return Some("This partition is already active.".into());
                    }
                    None
                }
                "label" => {
                    if fs_label_max(&v.fstype).is_none() {
                        Some("This file system has no label Disk Management can change.".into())
                    } else {
                        None
                    }
                }
                "letter" => {
                    if v.is_efi() {
                        Some("An EFI System Partition gets no drive letter (it stays hidden).".into())
                    } else if v.label.is_empty() && v.uuid.is_empty() {
                        Some(
                            "The volume has no label or UUID the Explorer could key a letter by (format it first).".into(),
                        )
                    } else {
                        None
                    }
                }
                "paths" => {
                    if v.uuid.is_empty() {
                        Some("The volume has no file system UUID to name it by (format it first).".into())
                    } else {
                        None
                    }
                }
                "extend" => {
                    if next_gap_after(lay, v).is_none() {
                        return Some(
                            "There is no unallocated space directly after this volume on the same disk.".into(),
                        );
                    }
                    let Some(mode) = grow_mode(&v.fstype) else {
                        let nm = v.fs_name();
                        return Some(format!(
                            "{} volumes cannot be extended here (udisks cannot grow them).",
                            if nm.is_empty() { "This kind of" } else { &nm }
                        ));
                    };
                    if mode == "online" && !v.mounted() {
                        return Some(format!(
                            "{} grows only while mounted: mount it first.",
                            v.fs_name()
                        ));
                    }
                    None
                }
                "shrink" => {
                    let Some(mode) = shrink_mode(&v.fstype) else {
                        let nm = v.fs_name();
                        return Some(format!(
                            "{} volumes cannot be shrunk here (udisks cannot shrink them).",
                            if nm.is_empty() { "This kind of" } else { &nm }
                        ));
                    };
                    if mode == "online" && !v.mounted() {
                        return Some(format!(
                            "{} shrinks only while mounted: mount it first.",
                            v.fs_name()
                        ));
                    }
                    None
                }
                _ => None, // format, delete
            }
        }
        ItemRef::Gap(g, d) => {
            if action != "new" {
                return Some("Not for unallocated space.".into());
            }
            if !g.disk_refuse.is_empty() {
                return Some(tier_a_refusal("new", None, &g.disk_refuse));
            }
            if d.pttype.is_empty() {
                return Some(
                    "The disk is not initialized: initialize it first (Initialize Disk).".into(),
                );
            }
            if g.size < 8 * MIB {
                return Some("The unallocated space is too small for a volume.".into());
            }
            if d.pttype == "dos"
                && d.volume_ids
                    .iter()
                    .filter(|vid| lay.volume(vid).map(|v| v.number <= 4).unwrap_or(false))
                    .count()
                    >= 4
            {
                return Some("This MBR disk already has four primary partitions.".into());
            }
            None
        }
        ItemRef::Disk(d) => {
            if !matches!(action, "initialize" | "convert" | "offline" | "wipe") {
                return Some("Not for a disk.".into());
            }
            if d.is_rom {
                return Some("Not for a CD or DVD drive.".into());
            }
            if d.protected() {
                return Some(tier_a_refusal(action, None, &d.refuse));
            }
            match action {
                "initialize" => {
                    if d.pttype.is_empty() && d.volume_ids.is_empty() {
                        None
                    } else {
                        Some(format!("The disk is already initialized ({}).", d.style()))
                    }
                }
                "convert" => {
                    if let Some(pv) = d
                        .volume_ids
                        .iter()
                        .filter_map(|vid| lay.volume(vid))
                        .find(|v| v.protected())
                    {
                        return Some(tier_a_refusal(action, None, &pv.refuse));
                    }
                    if d.pttype.is_empty() {
                        Some("The disk is not initialized: use Initialize Disk.".into())
                    } else {
                        None
                    }
                }
                "wipe" => wipe_why(lay, d),
                "offline" => {
                    if let Some(pv) = d
                        .volume_ids
                        .iter()
                        .filter_map(|vid| lay.volume(vid))
                        .find(|v| v.protected())
                    {
                        return Some(tier_a_refusal(action, None, &pv.refuse));
                    }
                    if !d.removable {
                        Some(
                            "Only removable disks (USB) can be taken offline here: an internal disk cannot be powered off safely while the computer runs.".into(),
                        )
                    } else {
                        None
                    }
                }
                _ => None,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Dry-Run Plan Builder
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MiniSeg {
    pub kind: String, // "volume" | "gap" | "none"
    pub title: String,
    pub fs: String,
    pub size: u64,
    pub id: String,
    pub hl: bool,
}

impl MiniSeg {
    pub fn as_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "title": self.title,
            "fs": self.fs,
            "size": self.size,
            "id": self.id,
            "hl": self.hl,
        })
    }
}

#[derive(Debug, Clone)]
pub enum PlanStepKind {
    UdisksMount { device: String, read_only: bool },
    UdisksUnmount { device: String },
    UdisksFormat {
        device: String,
        fs: String,
        label: String,
        quick: bool,
        take_ownership: bool,
    },
    UdisksDelete { device: String },
    UdisksPartitionResize { device: String, size: u64 },
    UdisksFsResize { device: String, size: u64 },
    UdisksSetLabel { device: String, label: String },
    UdisksSetFlags { device: String, flags: u64 },
    UdisksCreateAndFormat {
        disk_device: String,
        offset: u64,
        size: u64,
        part_type: String,
        fs: String,
        label: String,
        quick: bool,
    },
    UdisksFormatTable { device: String, style: String },
    UdisksPowerOff { device: String },
    UdisksRepair { device: String },
    ExplorerSetLetter { device: String, letter: String },
}

#[derive(Debug, Clone)]
pub struct PlanStep {
    pub text: String,
    pub kind: PlanStepKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanIdentity {
    pub disk_kname: String,
    pub disk_path: String,
    pub disk_serial: String,
    pub disk_wwn: String,
    pub disk_ptuuid: String,
    pub disk_size: u64,
    pub disk_diskseq: Option<u64>,
    pub vol_path: String,
    pub vol_uuid: String,
    pub vol_partuuid: String,
    pub vol_size: u64,
    pub vol_start: Option<u64>,
    pub gap_start: Option<u64>,
    pub gap_size: Option<u64>,
}

impl PlanIdentity {
    fn from_item(disk: &Disk, item: &ItemRef<'_>) -> Self {
        match item {
            ItemRef::Volume(v) => Self {
                disk_kname: disk.kname.clone(),
                disk_path: disk.path.clone(),
                disk_serial: disk.serial.clone(),
                disk_wwn: disk.wwn.clone(),
                disk_ptuuid: disk.ptuuid.clone(),
                disk_size: disk.size,
                disk_diskseq: disk.diskseq,
                vol_path: v.path.clone(),
                vol_uuid: v.uuid.clone(),
                vol_partuuid: v.partuuid.clone(),
                vol_size: v.size,
                vol_start: v.start,
                gap_start: None,
                gap_size: None,
            },
            ItemRef::Gap(g, _) => Self {
                disk_kname: disk.kname.clone(),
                disk_path: disk.path.clone(),
                disk_serial: disk.serial.clone(),
                disk_wwn: disk.wwn.clone(),
                disk_ptuuid: disk.ptuuid.clone(),
                disk_size: disk.size,
                disk_diskseq: disk.diskseq,
                vol_path: String::new(),
                vol_uuid: String::new(),
                vol_partuuid: String::new(),
                vol_size: 0,
                vol_start: None,
                gap_start: Some(g.start),
                gap_size: Some(g.size),
            },
            ItemRef::Disk(_) => Self {
                disk_kname: disk.kname.clone(),
                disk_path: disk.path.clone(),
                disk_serial: disk.serial.clone(),
                disk_wwn: disk.wwn.clone(),
                disk_ptuuid: disk.ptuuid.clone(),
                disk_size: disk.size,
                disk_diskseq: disk.diskseq,
                vol_path: String::new(),
                vol_uuid: String::new(),
                vol_partuuid: String::new(),
                vol_size: 0,
                vol_start: None,
                gap_start: None,
                gap_size: None,
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub action: String,
    pub title: String,
    pub target: String,
    pub item_name: String,
    pub disk_name: String,
    pub disk_model: String,
    pub disk_device: String,
    pub disk_size: u64,
    pub disk_removable: bool,
    pub is_volume: bool,
    pub subject: String,
    pub tier: SafetyTier,
    pub identity: PlanIdentity,
    pub snapshot_key: String,
    pub question: String,
    pub warnings: Vec<String>,
    pub confirm_word: String,
    pub unmounted_first: Vec<String>,
    pub busy_programs: Vec<(i32, String, String)>,
    pub steps: Vec<PlanStep>,
    pub before: Vec<MiniSeg>,
    pub after: Vec<MiniSeg>,
    pub result_text: String,
}

impl Plan {
    pub fn dry_run_lines(&self) -> Vec<String> {
        self.steps.iter().map(|s| s.text.clone()).collect()
    }

    pub fn as_json(&self) -> Value {
        json!({
            "action": self.action,
            "title": self.title,
            "target": self.target,
            "subject": self.subject,
            "tier": self.tier.as_str(),
            "allowed": true,
            "reason": if self.tier == SafetyTier::B { self.warnings.join("; ") } else { String::new() },
            "question": self.question,
            "warnings": self.warnings,
            "confirm_word": self.confirm_word,
            "unmounted_first": self.unmounted_first,
            "programs_using_it": self.busy_programs.iter().map(|(pid, prog, vol)| json!({
                "pid": pid, "program": prog, "volume": vol
            })).collect::<Vec<_>>(),
            "udisks_calls": self.dry_run_lines(),
            "before": self.before.iter().map(MiniSeg::as_json).collect::<Vec<_>>(),
            "after": self.after.iter().map(MiniSeg::as_json).collect::<Vec<_>>(),
            "result": self.result_text,
            "snapshot_key": self.snapshot_key,
            "scope": if self.action == "wipe" { "whole disk" } else if self.is_volume { "volume" } else { "disk" },
            "whole_disk": self.action == "wipe",
            "drive": {
                "device": self.disk_device,
                "model": self.disk_model,
                "size": self.disk_size,
                "removable": self.disk_removable,
            }
        })
    }

    pub fn plan_text(&self) -> String {
        let mut lines = vec![
            format!("{}: {}", self.title, self.subject),
            format!("Tier: {}", self.tier.as_str()),
        ];
        if !self.confirm_word.is_empty() {
            lines.push(format!("Confirmation word: {}", self.confirm_word));
        }
        if !self.warnings.is_empty() {
            lines.push("Warnings:".into());
            for w in &self.warnings {
                lines.push(format!("  - {w}"));
            }
        }
        lines.push("Dry run (udisks calls):".into());
        for (i, s) in self.steps.iter().enumerate() {
            lines.push(format!("  {}. {}", i + 1, s.text));
        }
        lines.join("\n")
    }
}

fn segs_of_disk(lay: &Layout, d: &Disk, hl_id: Option<&str>) -> Vec<MiniSeg> {
    d.segments
        .iter()
        .map(|s| match s {
            Segment::Gap(g) => MiniSeg {
                kind: "gap".into(),
                title: "Unallocated".into(),
                fs: String::new(),
                size: g.size,
                id: g.id.clone(),
                hl: hl_id == Some(g.id.as_str()),
            },
            Segment::Volume(vid) => {
                if let Some(v) = lay.volume(vid) {
                    let t = v.map_title();
                    MiniSeg {
                        kind: "volume".into(),
                        title: if t.is_empty() { v.name() } else { t },
                        fs: v.fs_name(),
                        size: v.size,
                        id: v.id.clone(),
                        hl: hl_id == Some(v.id.as_str()),
                    }
                } else {
                    MiniSeg {
                        kind: "gap".into(),
                        title: "Unallocated".into(),
                        fs: String::new(),
                        size: 0,
                        id: vid.clone(),
                        hl: false,
                    }
                }
            }
        })
        .collect()
}

fn merge_gaps(segs: Vec<MiniSeg>) -> Vec<MiniSeg> {
    let mut merged: Vec<MiniSeg> = Vec::new();
    for s in segs {
        if s.size == 0 {
            continue;
        }
        if let Some(last) = merged.last_mut() {
            if last.kind == "gap" && s.kind == "gap" {
                last.size = last.size.saturating_add(s.size);
                last.hl = last.hl || s.hl;
                continue;
            }
        }
        merged.push(s);
    }
    merged
}

fn check_label(label: &str, fs: &str) -> Result<String, String> {
    if label.starts_with('-') {
        return Err("A volume label cannot start with '-'.".into());
    }
    if matches!(fs, "vfat" | "ntfs" | "exfat")
        && label
            .chars()
            .any(|c| matches!(c, '\n' | '\r' | '\t' | '"' | '\'' | '\\' | '/'))
    {
        return Err("A volume label cannot contain quotes, slashes or tabs.".into());
    }
    if fs == "vfat" && !label.is_ascii() {
        return Err("A FAT32 volume label can only use English letters, digits and symbols.".into());
    }
    if label.chars().any(char::is_control) {
        return Err("A volume label cannot contain control characters.".into());
    }
    let max = fs_label_max(fs).unwrap_or(32);
    if label.len() > max {
        return Err(if label.is_ascii() {
            format!("A {fs} volume label can be at most {max} characters.")
        } else {
            format!(
                "A {fs} volume label can be at most {max} bytes (a Ukrainian letter takes two)."
            )
        });
    }
    Ok(if fs == "vfat" {
        label.to_ascii_uppercase()
    } else {
        label.to_string()
    })
}

fn parse_size_param(raw: Option<&String>, default_sz: u64) -> Result<u64, String> {
    let Some(s) = raw.map(|x| x.trim()).filter(|x| !x.is_empty()) else {
        return Ok(default_sz);
    };
    let mut num_end = 0usize;
    for (i, ch) in s.char_indices() {
        if ch.is_ascii_digit() || ch == '.' {
            num_end = i + ch.len_utf8();
        } else {
            break;
        }
    }
    if num_end == 0 {
        return Err(format!("not a size: {s:?} (use bytes, or MB / GB)"));
    }
    let n: f64 = s[..num_end]
        .parse()
        .map_err(|_| format!("not a size: {s:?}"))?;
    let unit = s[num_end..].trim().to_ascii_lowercase();
    let mul: f64 = match unit.as_str() {
        "" | "b" => 1.0,
        "k" | "kb" | "kib" => 1024.0,
        "m" | "mb" | "mib" => MIB as f64,
        "g" | "gb" | "gib" => GIB as f64,
        "t" | "tb" | "tib" => (1024 * GIB) as f64,
        _ => return Err(format!("not a size: {s:?}")),
    };
    Ok((n * mul).round().max(0.0) as u64)
}

fn part_type_for_fs(fs: &str, pttype: &str) -> &'static str {
    if pttype == "dos" {
        match fs {
            "ntfs" | "exfat" => "0x07",
            "vfat" => "0x0c",
            _ => "0x83",
        }
    } else if matches!(fs, "ext4" | "ext3" | "ext2" | "xfs" | "btrfs") {
        LINUX_FS
    } else {
        BASIC_DATA
    }
}

fn confirm_word_for(item: &ItemRef<'_>) -> String {
    match item {
        ItemRef::Volume(v) => {
            if !v.label.is_empty() {
                v.label.clone()
            } else {
                format!("Disk {} partition {}", v.disk_number, v.number)
            }
        }
        ItemRef::Disk(d) => {
            if !d.model.is_empty() {
                d.model.clone()
            } else {
                d.name()
            }
        }
        ItemRef::Gap(_, d) => {
            if !d.model.is_empty() {
                d.model.clone()
            } else {
                d.name()
            }
        }
    }
}

fn collect_volume_warnings(lay: &Layout, v: &Volume) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(ref os) = v.contents.os {
        let esp = lay.disk(&v.disk_id).and_then(|d| {
            d.volume_ids
                .iter()
                .filter_map(|id| lay.volume(id))
                .find(|x| x.is_efi())
        });
        if let Some(e) = esp {
            out.push(format!(
                "An installed system: {os}, started through {}.",
                e.name()
            ));
        } else {
            out.push(format!("An installed system: {os}."));
        }
    }
    if v.contents.other_os {
        out.push(format!(
            "An installed OS (its System32 folder is on {}).",
            v.name()
        ));
    }
    for k in &v.contents.keep {
        let mut line = format!("Your backup folder {k}, which you asked to keep.");
        if let Some(note) = lay.keep_notes.get(k) {
            line.push(' ');
            line.push_str(note);
        }
        out.push(line);
    }
    for k in &v.contents.steam {
        out.push(format!("A Steam library: {k}."));
    }
    if v.is_efi() {
        let which = match v.disk_boots.as_str() {
            "linux" => "the Linux system on this disk",
            "other_os" => "the other OS on this disk",
            _ => "this disk",
        };
        out.push(format!(
            "An EFI System Partition: the boot loaders of {which}."
        ));
    }
    let mut shortcut = lay.reboot.get(&v.partuuid.to_ascii_lowercase()).cloned();
    if shortcut.is_none() && !v.is_efi() && (v.contents.os.is_some() || v.contents.other_os) {
        if let Some(d) = lay.disk(&v.disk_id) {
            for vid in &d.volume_ids {
                if let Some(ev) = lay.volume(vid) {
                    if ev.is_efi() {
                        if let Some(sc) = lay.reboot.get(&ev.partuuid.to_ascii_lowercase()) {
                            shortcut = Some(sc.clone());
                            break;
                        }
                    }
                }
            }
        }
    }
    if let Some(sc) = shortcut {
        let sc_name = lay.reboot_names.get(&sc).cloned().unwrap_or_else(|| sc.clone());
        out.push(format!(
            "The shortcut \"Restart to {sc_name}\" ({} {sc}) and the firmware's boot entry for this system stop working.",
            lay.reboot_cmd
        ));
    }
    if let Some(used) = v.used() {
        if used > 0 {
            out.push(format!(
                "{} of data ({}, {}).",
                format_short_size(Some(used)),
                v.name(),
                v.fs_name()
            ));
        }
    }
    out
}

pub fn make_plan(
    lay: &Layout,
    action: &str,
    target: &str,
    params: &HashMap<String, String>,
) -> Result<Plan, String> {
    if !is_known_action(action) {
        return Err(format!("unknown action {action:?}"));
    }
    let item = lay
        .item(target)
        .or_else(|| lay.find(target))
        .ok_or_else(|| format!("{target} is not there (any more)."))?;

    if let Some(why) = available(lay, &item, action) {
        return Err(why);
    }

    let tier = tier_of(lay, &item, action);
    let (disk, is_volume, item_name) = match &item {
        ItemRef::Volume(v) => (
            lay.disk(&v.disk_id)
                .ok_or_else(|| "parent disk missing".to_string())?,
            true,
            v.name(),
        ),
        ItemRef::Gap(_, d) => (*d, false, "Unallocated".to_string()),
        ItemRef::Disk(d) => (*d, false, d.name()),
    };

    let subject = match &item {
        ItemRef::Volume(v) => format!("{} on {} ({})", v.name(), disk.name(), disk.display_model()),
        ItemRef::Gap(_, d) => format!("unallocated space on {} ({})", d.name(), d.display_model()),
        ItemRef::Disk(d) => format!("{} ({})", d.name(), d.display_model()),
    };

    let identity = PlanIdentity::from_item(disk, &item);
    let snapshot_key = lay.snapshot_key();
    let mut plan = Plan {
        action: action.to_string(),
        title: action_title(action).to_string(),
        target: item.id().to_string(),
        item_name,
        disk_name: disk.name(),
        disk_model: disk.display_model(),
        disk_device: disk.path.clone(),
        disk_size: disk.size,
        disk_removable: is_removable_disk(disk),
        is_volume,
        subject,
        tier,
        identity,
        snapshot_key,
        question: default_question(action).to_string(),
        warnings: Vec::new(),
        confirm_word: if tier == SafetyTier::B {
            confirm_word_for(&item)
        } else {
            String::new()
        },
        unmounted_first: Vec::new(),
        busy_programs: Vec::new(),
        steps: Vec::new(),
        before: segs_of_disk(
            lay,
            disk,
            match &item {
                ItemRef::Volume(v) => Some(v.id.as_str()),
                ItemRef::Gap(g, _) => Some(g.id.as_str()),
                ItemRef::Disk(_) => None,
            },
        ),
        after: Vec::new(),
        result_text: String::new(),
    };

    let push_unmount = |p: &mut Plan, v: &Volume| -> Result<(), String> {
        if v.mounted() {
            if !v.unmount_why.is_empty() && !v.unmount_why.starts_with("Not mounted") {
                return Err(format!(
                    "{} cannot be unmounted first: {}",
                    v.name(),
                    v.unmount_why
                ));
            }
            p.unmounted_first.push(v.name());
            p.steps.push(PlanStep {
                text: format!("{UDISKS_IFACE}Filesystem.Unmount({{}})  on {}", v.path),
                kind: PlanStepKind::UdisksUnmount {
                    device: v.path.clone(),
                },
            });
        }
        Ok(())
    };

    match (action, &item) {
        ("mount", ItemRef::Volume(v)) => {
            let ro = params
                .get("ro")
                .map(|s| matches!(s.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "ro"))
                .unwrap_or(false);
            plan.question.clear();
            plan.steps.push(PlanStep {
                text: if ro {
                    format!(
                        "{UDISKS_IFACE}Filesystem.Mount({{\"options\": \"ro\"}})  on {}",
                        v.path
                    )
                } else {
                    format!("{UDISKS_IFACE}Filesystem.Mount({{}})  on {}", v.path)
                },
                kind: PlanStepKind::UdisksMount {
                    device: v.path.clone(),
                    read_only: ro,
                },
            });
            plan.result_text = if ro {
                format!("{} mounted (read-only).", v.name())
            } else {
                format!("{} mounted.", v.name())
            };
        }
        ("unmount", ItemRef::Volume(v)) => {
            plan.unmounted_first.push(v.name());
            plan.steps.push(PlanStep {
                text: format!("{UDISKS_IFACE}Filesystem.Unmount({{}})  on {}", v.path),
                kind: PlanStepKind::UdisksUnmount {
                    device: v.path.clone(),
                },
            });
            plan.question = format!(
                "Unmount {}?\n\nPrograms using files on {} lose access to them until it is mounted again.",
                v.name(),
                v.mount_point()
            );
            plan.result_text = format!("{} unmounted.", v.name());
        }
        ("repair", ItemRef::Volume(v)) => {
            let was_mounted = v.mounted();
            push_unmount(&mut plan, v)?;
            plan.steps.push(PlanStep {
                text: format!("{UDISKS_IFACE}Filesystem.Repair({{}})  on {}", v.path),
                kind: PlanStepKind::UdisksRepair {
                    device: v.path.clone(),
                },
            });
            if was_mounted {
                plan.steps.push(PlanStep {
                    text: format!("{UDISKS_IFACE}Filesystem.Mount({{}})  on {}", v.path),
                    kind: PlanStepKind::UdisksMount {
                        device: v.path.clone(),
                        read_only: false,
                    },
                });
            }
            plan.question = format!(
                "Check and Repair runs ntfsfix on {}: it fixes the usual problems and resets the journal.{} Continue?",
                v.name(),
                if was_mounted {
                    " It is unmounted while it runs and mounted again afterwards."
                } else {
                    ""
                }
            );
            plan.result_text = format!("{} was checked and repaired (ntfsfix).", v.name());
        }
        ("format", ItemRef::Volume(v)) => {
            let fs = params
                .get("fs")
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if matches!(v.fstype.as_str(), "ntfs" | "ntfs3" | "") {
                        "ntfs".into()
                    } else {
                        v.fstype.clone()
                    }
                });
            if !FS_CHOICES.contains(&fs.as_str()) {
                return Err(format!(
                    "Disk Management formats as NTFS, exFAT, FAT32 or ext4, not {fs:?}."
                ));
            }
            if fs == "vfat" && v.size > FAT32_MAX {
                return Err(
                    "FAT32 is offered for volumes up to 32 GB only: choose NTFS or exFAT.".into(),
                );
            }
            let raw_label = params
                .get("label")
                .map(|s| s.as_str())
                .unwrap_or(v.label.as_str());
            let label = check_label(raw_label, &fs)?;
            let quick = params
                .get("quick")
                .map(|s| !matches!(s.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"))
                .unwrap_or(true);
            let remount = v.mounted();
            push_unmount(&mut plan, v)?;
            let take_own = matches!(fs.as_str(), "ext4" | "ext3" | "ext2" | "xfs" | "btrfs");
            plan.steps.push(PlanStep {
                text: format!(
                    "{UDISKS_IFACE}Block.Format({fs:?}, {{label: {label:?}, quick: {quick}}})  on {}",
                    v.path
                ),
                kind: PlanStepKind::UdisksFormat {
                    device: v.path.clone(),
                    fs: fs.clone(),
                    label: label.clone(),
                    quick,
                    take_ownership: take_own,
                },
            });
            if remount {
                plan.steps.push(PlanStep {
                    text: format!("{UDISKS_IFACE}Filesystem.Mount({{}})  on {}", v.path),
                    kind: PlanStepKind::UdisksMount {
                        device: v.path.clone(),
                        read_only: false,
                    },
                });
            }
            let fs_disp = crate::model::fs_display_name(&fs, "", false, false);
            let mut after = plan.before.clone();
            for seg in &mut after {
                if seg.id == v.id {
                    seg.fs = fs_disp.clone();
                    seg.title = if !v.letter.is_empty() {
                        format!("{}  ({}:)", label, v.letter).trim().to_string()
                    } else if !label.is_empty() {
                        label.clone()
                    } else {
                        "New Volume".into()
                    };
                    seg.hl = true;
                }
            }
            plan.after = after;
            plan.result_text = format!(
                "{} formatted as {fs_disp}{}.",
                v.name(),
                if label.is_empty() {
                    String::new()
                } else {
                    format!(", label {label}")
                }
            );
        }
        ("delete", ItemRef::Volume(v)) => {
            push_unmount(&mut plan, v)?;
            plan.steps.push(PlanStep {
                text: format!("{UDISKS_IFACE}Partition.Delete({{}})  on {}", v.path),
                kind: PlanStepKind::UdisksDelete {
                    device: v.path.clone(),
                },
            });
            let after: Vec<MiniSeg> = plan
                .before
                .iter()
                .cloned()
                .map(|mut seg| {
                    if seg.id == v.id {
                        seg.kind = "gap".into();
                        seg.title = "Unallocated".into();
                        seg.fs.clear();
                        seg.hl = true;
                    }
                    seg
                })
                .collect();
            plan.after = merge_gaps(after);
            plan.result_text = format!("{} deleted.", v.name());
        }
        ("extend", ItemRef::Volume(v)) => {
            let g = next_gap_after(lay, v).ok_or_else(|| "no following unallocated space".to_string())?;
            let add_raw = parse_size_param(params.get("amount"), g.size)?;
            if add_raw == 0 || add_raw > g.size {
                return Err(format!("You can add between 1 MB and {}.", format_gb(g.size)));
            }
            let add = add_raw - (add_raw % MIB);
            let new_size = v.size.saturating_add(add);
            let offline = grow_mode(&v.fstype) == Some("offline");
            if offline {
                push_unmount(&mut plan, v)?;
            }
            plan.steps.push(PlanStep {
                text: format!(
                    "{UDISKS_IFACE}Partition.Resize({new_size}, {{}})  on {}",
                    v.path
                ),
                kind: PlanStepKind::UdisksPartitionResize {
                    device: v.path.clone(),
                    size: new_size,
                },
            });
            plan.steps.push(PlanStep {
                text: format!(
                    "{UDISKS_IFACE}Filesystem.Resize(0 = fill the partition)  on {}",
                    v.path
                ),
                kind: PlanStepKind::UdisksFsResize {
                    device: v.path.clone(),
                    size: 0,
                },
            });
            if !plan.unmounted_first.is_empty() {
                plan.steps.push(PlanStep {
                    text: format!("{UDISKS_IFACE}Filesystem.Mount({{}})  on {}", v.path),
                    kind: PlanStepKind::UdisksMount {
                        device: v.path.clone(),
                        read_only: false,
                    },
                });
            }
            let after: Vec<MiniSeg> = plan
                .before
                .iter()
                .cloned()
                .map(|mut seg| {
                    if seg.id == v.id {
                        seg.size = new_size;
                        seg.hl = true;
                    } else if seg.id == g.id {
                        seg.size = seg.size.saturating_sub(add);
                    }
                    seg
                })
                .collect();
            plan.after = merge_gaps(after);
            plan.result_text = format!(
                "{} extended by {} to {}.",
                v.name(),
                format_gb(add),
                format_gb(new_size)
            );
        }
        ("shrink", ItemRef::Volume(v)) => {
            let max_shrink = v.free().unwrap_or(v.size / 2).saturating_sub(64 * MIB);
            let amt_raw = parse_size_param(params.get("amount"), max_shrink)?;
            if amt_raw == 0 || amt_raw > max_shrink.max(MIB) {
                return Err(format!(
                    "You can shrink {} by at most {}.",
                    v.name(),
                    format_gb(max_shrink)
                ));
            }
            let amt = amt_raw - (amt_raw % MIB);
            let new_size = v.size.saturating_sub(amt);
            if shrink_mode(&v.fstype) == Some("offline") {
                push_unmount(&mut plan, v)?;
            }
            plan.steps.push(PlanStep {
                text: format!(
                    "{UDISKS_IFACE}Filesystem.Resize({new_size}, {{}})  on {}",
                    v.path
                ),
                kind: PlanStepKind::UdisksFsResize {
                    device: v.path.clone(),
                    size: new_size,
                },
            });
            plan.steps.push(PlanStep {
                text: format!(
                    "{UDISKS_IFACE}Partition.Resize({new_size}, {{}})  on {}",
                    v.path
                ),
                kind: PlanStepKind::UdisksPartitionResize {
                    device: v.path.clone(),
                    size: new_size,
                },
            });
            if !plan.unmounted_first.is_empty() {
                plan.steps.push(PlanStep {
                    text: format!("{UDISKS_IFACE}Filesystem.Mount({{}})  on {}", v.path),
                    kind: PlanStepKind::UdisksMount {
                        device: v.path.clone(),
                        read_only: false,
                    },
                });
            }
            let mut after = Vec::new();
            for mut seg in plan.before.clone() {
                if seg.id == v.id {
                    seg.size = new_size;
                    seg.hl = true;
                    after.push(seg);
                    after.push(MiniSeg {
                        kind: "gap".into(),
                        title: "Unallocated".into(),
                        fs: String::new(),
                        size: amt,
                        id: "new-gap".into(),
                        hl: false,
                    });
                } else {
                    after.push(seg);
                }
            }
            plan.after = merge_gaps(after);
            plan.result_text = format!(
                "{} shrunk by {} to {}.",
                v.name(),
                format_gb(amt),
                format_gb(new_size)
            );
        }
        ("label", ItemRef::Volume(v)) => {
            let raw = params.get("label").map(|s| s.as_str()).unwrap_or("");
            let label = check_label(raw, &v.fstype)?;
            let online = matches!(v.fstype.as_str(), "ext2" | "ext3" | "ext4" | "btrfs");
            if !online {
                push_unmount(&mut plan, v)?;
            }
            plan.steps.push(PlanStep {
                text: format!(
                    "{UDISKS_IFACE}Filesystem.SetLabel({label:?}, {{}})  on {}",
                    v.path
                ),
                kind: PlanStepKind::UdisksSetLabel {
                    device: v.path.clone(),
                    label: label.clone(),
                },
            });
            if !plan.unmounted_first.is_empty() {
                plan.steps.push(PlanStep {
                    text: format!("{UDISKS_IFACE}Filesystem.Mount({{}})  on {}", v.path),
                    kind: PlanStepKind::UdisksMount {
                        device: v.path.clone(),
                        read_only: false,
                    },
                });
            }
            plan.result_text = format!(
                "{} renamed to {}.",
                v.name(),
                if label.is_empty() { "(no label)" } else { &label }
            );
        }
        ("letter", ItemRef::Volume(v)) => {
            let want_raw = params
                .get("letter")
                .map(|s| s.trim().trim_end_matches(':').to_ascii_uppercase())
                .unwrap_or_default();
            let want = if want_raw == "NONE" || want_raw.is_empty() {
                "none".to_string()
            } else if want_raw.len() == 1 && want_raw.as_bytes()[0].is_ascii_uppercase() {
                want_raw
            } else {
                return Err("A drive letter is one of A to Z (or none to remove it).".into());
            };
            if want == "C" {
                return Err(
                    "Drive letter C: belongs to the system volume: pick a free one.".into(),
                );
            }
            plan.question = if !v.letter.is_empty() {
                LETTER_QUESTION.into()
            } else {
                String::new()
            };
            plan.steps.push(PlanStep {
                text: format!(
                    "explorer --set-letter {} {want}  (the Explorer's letter: no udisks call, no password)",
                    v.path
                ),
                kind: PlanStepKind::ExplorerSetLetter {
                    device: v.path.clone(),
                    letter: want.clone(),
                },
            });
            plan.result_text = if want == "none" {
                format!("{} drive letter removed.", v.name())
            } else {
                format!("{}: drive letter {want}:.", v.name())
            };
        }
        ("active", ItemRef::Volume(v)) => {
            plan.steps.push(PlanStep {
                text: format!("{UDISKS_IFACE}Partition.SetFlags(128, {{}})  on {}", v.path),
                kind: PlanStepKind::UdisksSetFlags {
                    device: v.path.clone(),
                    flags: 0x80,
                },
            });
            plan.result_text = format!("{} is now the active partition of {}.", v.name(), disk.name());
        }
        ("new", ItemRef::Gap(g, d)) => {
            let size_raw = parse_size_param(params.get("size"), g.size)?;
            if size_raw < 8 * MIB || size_raw > g.size {
                return Err(format!(
                    "The size must be between 8 MB and {}.",
                    format_gb(g.size)
                ));
            }
            let size = size_raw - (size_raw % MIB);
            let fs = params
                .get("fs")
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "ntfs".into());
            if !FS_CHOICES.contains(&fs.as_str()) {
                return Err(format!(
                    "Disk Management formats as NTFS, exFAT, FAT32 or ext4, not {fs:?}."
                ));
            }
            if fs == "vfat" && size > FAT32_MAX {
                return Err("FAT32 is offered for volumes up to 32 GB only.".into());
            }
            let label = check_label(
                params.get("label").map(|s| s.as_str()).unwrap_or("New Volume"),
                &fs,
            )?;
            let quick = params
                .get("quick")
                .map(|s| !matches!(s.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"))
                .unwrap_or(true);
            // `g.start` is already in bytes (computed from `start * 512`).
            let offset = g.start;
            let ptype = part_type_for_fs(&fs, &d.pttype).to_string();
            plan.question.clear();
            plan.steps.push(PlanStep {
                text: format!(
                    "{UDISKS_IFACE}PartitionTable.CreatePartitionAndFormat({offset}, {size}, {ptype:?}, \"\", {{}}, {fs:?}, {{label: {label:?}}})  on {}",
                    d.path
                ),
                kind: PlanStepKind::UdisksCreateAndFormat {
                    disk_device: d.path.clone(),
                    offset,
                    size,
                    part_type: ptype,
                    fs: fs.clone(),
                    label: label.clone(),
                    quick,
                },
            });
            let fs_disp = crate::model::fs_display_name(&fs, "", false, false);
            let mut after = Vec::new();
            for seg in &plan.before {
                if seg.id == g.id {
                    after.push(MiniSeg {
                        kind: "volume".into(),
                        title: if label.is_empty() {
                            "New Volume".into()
                        } else {
                            label.clone()
                        },
                        fs: fs_disp.clone(),
                        size,
                        id: "new".into(),
                        hl: true,
                    });
                    if g.size > size {
                        after.push(MiniSeg {
                            kind: "gap".into(),
                            title: "Unallocated".into(),
                            fs: String::new(),
                            size: g.size - size,
                            id: "rest".into(),
                            hl: false,
                        });
                    }
                } else {
                    after.push(seg.clone());
                }
            }
            plan.after = merge_gaps(after);
            plan.result_text = format!(
                "New {fs_disp} volume {label} ({}) on {}.",
                format_gb(size),
                d.name()
            );
        }
        ("initialize", ItemRef::Disk(d)) => {
            let style = match params
                .get("style")
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("mbr") | Some("dos") => "dos",
                Some("gpt") | None | Some("") => "gpt",
                _ => return Err("Partition style must be GPT or MBR.".into()),
            };
            plan.question.clear();
            plan.steps.push(PlanStep {
                text: format!("{UDISKS_IFACE}Block.Format({style:?}, {{}})  on {}", d.path),
                kind: PlanStepKind::UdisksFormatTable {
                    device: d.path.clone(),
                    style: style.to_string(),
                },
            });
            plan.after = vec![MiniSeg {
                kind: "gap".into(),
                title: "Unallocated".into(),
                fs: String::new(),
                size: d.size,
                id: "all".into(),
                hl: false,
            }];
            plan.result_text = format!(
                "{} initialized as {}.",
                d.name(),
                if style == "gpt" { "GPT" } else { "MBR" }
            );
        }
        ("convert", ItemRef::Disk(d)) => {
            let style = if d.pttype == "gpt" { "dos" } else { "gpt" };
            for vid in &d.volume_ids {
                if let Some(v) = lay.volume(vid) {
                    push_unmount(&mut plan, v)?;
                }
            }
            if d.volume_ids.is_empty() {
                plan.question.clear();
            }
            plan.steps.push(PlanStep {
                text: format!("{UDISKS_IFACE}Block.Format({style:?}, {{}})  on {}", d.path),
                kind: PlanStepKind::UdisksFormatTable {
                    device: d.path.clone(),
                    style: style.to_string(),
                },
            });
            plan.after = vec![MiniSeg {
                kind: "gap".into(),
                title: "Unallocated".into(),
                fs: String::new(),
                size: d.size,
                id: "all".into(),
                hl: false,
            }];
            plan.title = format!(
                "Convert to {} Disk",
                if style == "dos" { "MBR" } else { "GPT" }
            );
            plan.result_text = format!(
                "{} converted to {}.",
                d.name(),
                if style == "gpt" { "GPT" } else { "MBR" }
            );
        }
        ("wipe", ItemRef::Disk(d)) => {
            let fs = params
                .get("fs")
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "exfat".into());
            if !FS_CHOICES.contains(&fs.as_str()) {
                return Err(format!(
                    "Disk Management formats as NTFS, exFAT, FAT32 or ext4, not {fs:?}."
                ));
            }
            let style = if d.size > GPT_ABOVE { "gpt" } else { "dos" };
            let offset = MIB;
            let raw_sz = d
                .size
                .saturating_sub(offset)
                .saturating_sub(if style == "gpt" { MIB } else { 0 });
            let size = raw_sz - (raw_sz % MIB);
            if size < 8 * MIB {
                return Err("The drive is too small for a volume.".into());
            }
            if fs == "vfat" && size > FAT32_MAX {
                return Err("FAT32 is offered for drives up to 32 GB only.".into());
            }
            let label = check_label(
                params.get("label").map(|s| s.as_str()).unwrap_or("USB"),
                &fs,
            )?;
            let quick = params
                .get("quick")
                .map(|s| !matches!(s.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"))
                .unwrap_or(true);
            for vid in &d.volume_ids {
                if let Some(v) = lay.volume(vid) {
                    push_unmount(&mut plan, v)?;
                }
            }
            let ptype = part_type_for_fs(&fs, style).to_string();
            plan.steps.push(PlanStep {
                text: format!("{UDISKS_IFACE}Block.Format({style:?}, {{}})  on {}", d.path),
                kind: PlanStepKind::UdisksFormatTable {
                    device: d.path.clone(),
                    style: style.to_string(),
                },
            });
            plan.steps.push(PlanStep {
                text: format!(
                    "{UDISKS_IFACE}PartitionTable.CreatePartitionAndFormat({offset}, {size}, {ptype:?}, \"\", {{}}, {fs:?}, {{label: {label:?}}})  on {}",
                    d.path
                ),
                kind: PlanStepKind::UdisksCreateAndFormat {
                    disk_device: d.path.clone(),
                    offset,
                    size,
                    part_type: ptype,
                    fs: fs.clone(),
                    label: label.clone(),
                    quick,
                },
            });
            let fs_disp = crate::model::fs_display_name(&fs, "", false, false);
            plan.after = vec![MiniSeg {
                kind: "volume".into(),
                title: if label.is_empty() {
                    "New Volume".into()
                } else {
                    label.clone()
                },
                fs: fs_disp.clone(),
                size,
                id: "new".into(),
                hl: true,
            }];
            plan.question = format!(
                "This erases the whole USB drive {} ({}). It gets one {fs_disp} volume over the full size. Continue?",
                d.display_model(),
                format_gb(d.size)
            );
            plan.result_text = format!(
                "{} cleaned and formatted: one {fs_disp} volume ({}).",
                d.display_model(),
                format_gb(size)
            );
        }
        ("offline", ItemRef::Disk(d)) => {
            for vid in &d.volume_ids {
                if let Some(v) = lay.volume(vid) {
                    push_unmount(&mut plan, v)?;
                }
            }
            plan.steps.push(PlanStep {
                text: format!("{UDISKS_IFACE}Drive.PowerOff({{}})  on the drive of {}", d.path),
                kind: PlanStepKind::UdisksPowerOff {
                    device: d.path.clone(),
                },
            });
            plan.after = vec![MiniSeg {
                kind: "none".into(),
                title: "(the disk is gone: powered off)".into(),
                fs: String::new(),
                size: 1,
                id: "off".into(),
                hl: false,
            }];
            plan.result_text = format!(
                "{} is offline (powered off). Plug it in again to use it.",
                d.name()
            );
        }
        _ => return Err(format!("Cannot plan {action} on this target.")),
    }

    if plan.after.is_empty() {
        plan.after = plan.before.clone();
    }

    // Collect warnings (Tier B + informative Tier C)
    if !matches!(action, "mount" | "new" | "initialize" | "paths" | "letter") {
        match &item {
            ItemRef::Volume(v) => {
                plan.warnings = collect_volume_warnings(lay, v);
            }
            ItemRef::Disk(d) => {
                for vid in &d.volume_ids {
                    if let Some(v) = lay.volume(vid) {
                        let mut lines = collect_volume_warnings(lay, v);
                        if d.volume_ids.len() > 1 && !lines.is_empty() {
                            lines[0] = format!("{}: {}", v.name(), lines[0]);
                        }
                        plan.warnings.extend(lines);
                    }
                }
            }
            ItemRef::Gap(_, _) => {}
        }
    }

    Ok(plan)
}

// ---------------------------------------------------------------------------
// Audit Logging (~/.config/nfua/diskmgmt/changes.log)
// ---------------------------------------------------------------------------

pub fn changes_log_path() -> PathBuf {
    if let Ok(p) = env::var("NFUA_DISKMGMT_CHANGES_LOG") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    paths::config_dir("diskmgmt")
        .map(|d| d.join("changes.log"))
        .unwrap_or_else(|_| paths::safe_tmp_dir("diskmgmt").join("changes.log"))
}

pub fn log_change(outcome: &str, action: &str, subject: &str, tier: &str, detail: &str) {
    let path = changes_log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let clean_detail = detail.replace('\n', " ");
    let line = format!("{ts}  {outcome:<9} tier={tier} action={action} target={subject:?} {clean_detail}\n");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}

// ---------------------------------------------------------------------------
// Explorer Drive Letters Bridge
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct LetterDriveEntry {
    pub letter: String,
    pub key: String,
    pub label: String,
    pub mount: String,
    pub dev: String,
    pub network: bool,
    pub kind: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct LettersInfo {
    pub drives: Vec<LetterDriveEntry>,
    pub free: Vec<String>,
}

fn explorer_command() -> (Vec<String>, bool) {
    if let Ok(c) = env::var("NFUA_DISKMGMT_EXPLORER") {
        if !c.trim().is_empty() {
            return (split_shell_words(&c), true);
        }
    }
    (vec!["nfua-explorer".into()], false)
}

pub fn read_explorer_letters() -> Option<LettersInfo> {
    let (argv, standin) = explorer_command();
    if argv.is_empty() || (!standin && in_harness()) {
        return None;
    }
    let out = Command::new(&argv[0])
        .args(&argv[1..])
        .args(["--letters", "--json"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    let drives_arr = v.get("drives")?.as_array()?;
    let free_arr = v.get("free")?.as_array()?;
    let mut drives = Vec::new();
    for item in drives_arr {
        let obj = item.as_object()?;
        drives.push(LetterDriveEntry {
            letter: obj
                .get("letter")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .trim_end_matches(':')
                .to_ascii_uppercase(),
            key: obj.get("key").and_then(Value::as_str).unwrap_or("").into(),
            label: obj.get("label").and_then(Value::as_str).unwrap_or("").into(),
            mount: obj.get("mount").and_then(Value::as_str).unwrap_or("").into(),
            dev: obj.get("dev").and_then(Value::as_str).unwrap_or("").into(),
            network: obj.get("network").and_then(Value::as_bool).unwrap_or(false),
            kind: obj.get("kind").and_then(Value::as_str).unwrap_or("").into(),
        });
    }
    let free: Vec<String> = free_arr
        .iter()
        .filter_map(Value::as_str)
        .map(|s| s.trim().trim_end_matches(':').to_ascii_uppercase())
        .filter(|s| s.len() == 1 && s.as_bytes()[0].is_ascii_uppercase())
        .collect();
    Some(LettersInfo { drives, free })
}

pub fn set_explorer_letter(device: &str, letter: &str) -> Result<String, String> {
    if let Some(why) = letter_gate() {
        return Err(why);
    }
    let (argv, standin) = explorer_command();
    if argv.is_empty() || (!standin && in_harness()) {
        return Err("The Explorer does not answer for drive letters.".into());
    }
    let out = Command::new(&argv[0])
        .args(&argv[1..])
        .args(["--set-letter", device, letter])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to invoke Explorer: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            "The Explorer refused the drive letter change.".into()
        } else {
            err
        })
    }
}

// ---------------------------------------------------------------------------
// UDisks2 D-Bus Execution (zbus, polkit interactive auth, NEVER sudo/pkexec)
// ---------------------------------------------------------------------------

pub(crate) fn friendly_udisks_error(err: &zbus::Error) -> (String, String) {
    let raw = err.to_string();
    let short_name = if let zbus::Error::MethodError(ref name, _, _) = err {
        name.as_str().rsplit('.').next().unwrap_or("").to_string()
    } else {
        String::new()
    };
    let text = match short_name.as_str() {
        "NotAuthorized" | "NotAuthorizedCanObtain" => {
            "Not allowed: the administrator password was not given.".to_string()
        }
        "NotAuthorizedDismissed" => {
            "Cancelled: the administrator password prompt was closed.".to_string()
        }
        "DeviceBusy" => {
            "The volume is in use: close the programs that use files on it and try again."
                .to_string()
        }
        "Cancelled" => "Cancelled.".to_string(),
        _ => raw,
    };
    (short_name, text)
}

pub(crate) fn verify_standin_bus_socket(addr: &str, label: &str) -> Result<(), String> {
    if !addr.starts_with("unix:path=") || addr.contains(';') {
        return Err(format!(
            "refusing {label} bus {addr:?}: only a single unix:path= socket is allowed"
        ));
    }
    let sock_path = addr
        .strip_prefix("unix:path=")
        .unwrap_or("")
        .split(',')
        .next()
        .unwrap_or("");
    if sock_path.is_empty()
        || SYSTEM_BUS_SOCKETS.contains(&sock_path)
        || env::var("DBUS_SYSTEM_BUS_ADDRESS").ok().as_deref() == Some(addr)
    {
        return Err(format!(
            "refusing {label} bus {addr:?}: it looks like the real system bus"
        ));
    }
    let md = fs::metadata(sock_path).map_err(|e| {
        format!("refusing {label} bus {addr:?}: cannot stat socket {sock_path:?}: {e}")
    })?;
    if !md.file_type().is_socket() {
        return Err(format!(
            "refusing {label} bus {addr:?}: {sock_path:?} is not a Unix socket"
        ));
    }
    let euid = unsafe { libc::geteuid() };
    if md.uid() != euid {
        return Err(format!(
            "refusing {label} bus {addr:?}: socket owned by uid {}, expected {euid}",
            md.uid()
        ));
    }
    let sock_dev_ino = (md.dev(), md.ino());
    for sys_sock in SYSTEM_BUS_SOCKETS {
        if let Ok(smd) = fs::metadata(sys_sock) {
            if (smd.dev(), smd.ino()) == sock_dev_ino {
                return Err(format!(
                    "refusing {label} bus {addr:?}: resolves to system bus socket {sys_sock}"
                ));
            }
        }
    }
    if let Ok(sys_addr) = env::var("DBUS_SYSTEM_BUS_ADDRESS") {
        if let Some(rest) = sys_addr.strip_prefix("unix:path=") {
            let sys_p = rest.split(',').next().unwrap_or("");
            if !sys_p.is_empty() {
                if let Ok(smd) = fs::metadata(sys_p) {
                    if (smd.dev(), smd.ino()) == sock_dev_ino {
                        return Err(format!(
                            "refusing {label} bus {addr:?}: resolves to DBUS_SYSTEM_BUS_ADDRESS"
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn open_udisks_connection() -> Result<zbus::blocking::Connection, String> {
    if let Some(addr) = standin_bus_address() {
        verify_standin_bus_socket(&addr, "stand-in")?;
        let conn = zbus::blocking::connection::Builder::address(addr.as_str())
            .map_err(|e| format!("bad stand-in bus address: {e}"))?
            .build()
            .map_err(|e| format!("stand-in bus connect failed: {e}"))?;
        // Verify this really is the stand-in service
        let xml: String = conn
            .call_method(
                Some(UDISKS_BUS),
                "/org/freedesktop/UDisks2/Manager",
                Some("org.freedesktop.DBus.Introspectable"),
                "Introspect",
                &(),
            )
            .and_then(|m| m.body().deserialize())
            .map_err(|e| format!("stand-in introspect failed: {e}"))?;
        if !xml.contains(STANDIN_IFACE) {
            return Err(format!("the bus {addr:?} has no stand-in udisks"));
        }
        Ok(conn)
    } else {
        if let Some(why) = mutation_gate() {
            return Err(why);
        }
        zbus::blocking::Connection::system()
            .map_err(|e| format!("Could not connect to system D-Bus for UDisks2: {e}"))
    }
}

pub(crate) fn udisks_block_object(
    conn: &zbus::blocking::Connection,
    device: &str,
) -> Result<String, String> {
    let reply = conn
        .call_method(
            Some(UDISKS_BUS),
            UDISKS_ROOT,
            Some("org.freedesktop.DBus.ObjectManager"),
            "GetManagedObjects",
            &(),
        )
        .map_err(|e| format!("UDisks2 GetManagedObjects failed: {e}"))?;
    let objs: HashMap<OwnedObjectPath, HashMap<String, HashMap<String, zbus::zvariant::OwnedValue>>> =
        reply
            .body()
            .deserialize()
            .map_err(|e| format!("UDisks2 decode failed: {e}"))?;

    let target_bytes = device.as_bytes();
    for (path, ifaces) in &objs {
        if let Some(block) = ifaces.get("org.freedesktop.UDisks2.Block") {
            if let Some(dev_val) = block.get("Device") {
                if let Ok(bytes) = Vec::<u8>::try_from(dev_val.clone()) {
                    let trimmed = bytes.strip_suffix(&[0]).unwrap_or(&bytes);
                    if trimmed == target_bytes {
                        return Ok(path.as_str().to_string());
                    }
                }
            }
        }
    }
    Err(format!("udisks does not know {device} (was it removed?)"))
}

pub(crate) fn udisks_drive_object(
    conn: &zbus::blocking::Connection,
    device: &str,
) -> Result<String, String> {
    let bp = udisks_block_object(conn, device)?;
    let reply = conn
        .call_method(
            Some(UDISKS_BUS),
            bp.as_str(),
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.UDisks2.Block", "Drive"),
        )
        .map_err(|e| format!("UDisks2 Drive lookup failed: {e}"))?;
    let val: zbus::zvariant::OwnedValue = reply
        .body()
        .deserialize()
        .map_err(|e| format!("UDisks2 Drive decode failed: {e}"))?;
    let drive_path = OwnedObjectPath::try_from(val)
        .map_err(|e| format!("UDisks2 invalid Drive path: {e}"))?;
    if drive_path.as_str() == "/" {
        return Err(format!("udisks knows no drive behind {device}"));
    }
    Ok(drive_path.as_str().to_string())
}

/// Calls `org.freedesktop.UDisks2.Block.OpenForRestore` (write) or `OpenForBackup` (read)
/// over D-Bus with interactive polkit authorization enabled.
pub(crate) fn udisks_open_fd(
    conn: &zbus::blocking::Connection,
    device: &str,
    method: &str,
) -> Result<std::os::fd::OwnedFd, String> {
    if !matches!(method, "OpenForRestore" | "OpenForBackup") {
        return Err(format!("not an open method: {method}"));
    }
    let bp = udisks_block_object(conn, device)?;
    let opts = base_udisks_opts();
    let reply = conn
        .call_method(
            Some(UDISKS_BUS),
            bp.as_str(),
            Some("org.freedesktop.UDisks2.Block"),
            method,
            &(opts,),
        )
        .map_err(|e| friendly_udisks_error(&e).1)?;
    let zfd: zbus::zvariant::OwnedFd = reply
        .body()
        .deserialize()
        .map_err(|e| format!("udisks returned no file descriptor: {e}"))?;
    Ok(std::os::fd::OwnedFd::from(zfd))
}

pub(crate) fn base_udisks_opts() -> HashMap<&'static str, ZValue<'static>> {
    let mut m = HashMap::new();
    // Always allow polkit to prompt the user for administrator credentials.
    m.insert("auth.no_user_interaction", ZValue::Bool(false));
    m
}

/// Re-verify a planned action against a freshly scanned `Layout` right before execution:
/// blocks TOCTOU device swaps, disappearing targets, or safety-tier escalations.
pub fn revalidate_plan(plan: &Plan, fresh: &Layout) -> Result<(), String> {
    let item = fresh
        .item(&plan.target)
        .ok_or_else(|| format!("{} is gone or changed: nothing was changed.", plan.subject))?;
    if let Some(why) = available(fresh, &item, &plan.action) {
        return Err(why);
    }
    let fresh_tier = tier_of(fresh, &item, &plan.action);
    if fresh_tier == SafetyTier::A {
        return Err("Refused (Tier A): running system volume or disk cannot be changed.".into());
    }
    if fresh_tier == SafetyTier::B && plan.tier == SafetyTier::C {
        return Err(
            "Target safety tier changed from C to B since planning: re-confirm the action.".into(),
        );
    }
    let fresh_disk = match &item {
        ItemRef::Volume(v) => fresh
            .disk(&v.disk_id)
            .ok_or_else(|| "parent disk missing in fresh scan".to_string())?,
        ItemRef::Gap(_, d) | ItemRef::Disk(d) => *d,
    };
    let fresh_id = PlanIdentity::from_item(fresh_disk, &item);
    if fresh_id != plan.identity {
        return Err(
            "The disk or volume changed since this action was planned: nothing was changed."
                .into(),
        );
    }
    Ok(())
}

pub fn execute_plan(plan: &Plan) -> Result<String, String> {
    execute_plan_with_source(plan, &Source::from_env())
}

pub fn execute_plan_with_source(plan: &Plan, src: &Source) -> Result<String, String> {
    if plan.tier == SafetyTier::A {
        log_change("refused", &plan.action, &plan.subject, "A", "Tier A refused");
        return Err("Refused (Tier A): running system volume or disk cannot be changed.".into());
    }

    // Handle Explorer-only letter changes separately
    if plan.action == "letter" {
        if let Some(why) = letter_gate() {
            log_change("refused", &plan.action, &plan.subject, plan.tier.as_str(), &why);
            return Err(why);
        }
        let fresh = Layout::scan(src, false)
            .map_err(|e| format!("Could not re-verify disks before executing: {e}"))?;
        if let Err(why) = revalidate_plan(plan, &fresh) {
            log_change("refused", &plan.action, &plan.subject, plan.tier.as_str(), &why);
            return Err(why);
        }
        for step in &plan.steps {
            if let PlanStepKind::ExplorerSetLetter { device, letter } = &step.kind {
                set_explorer_letter(device, letter)?;
            }
        }
        log_change("done", &plan.action, &plan.subject, plan.tier.as_str(), &plan.result_text);
        return Ok(plan.result_text.clone());
    }

    if let Some(why) = mutation_gate() {
        log_change("refused", &plan.action, &plan.subject, plan.tier.as_str(), &why);
        return Err(why);
    }

    let fresh = Layout::scan(src, false)
        .map_err(|e| format!("Could not re-verify disks before executing: {e}"))?;
    if let Err(why) = revalidate_plan(plan, &fresh) {
        log_change("refused", &plan.action, &plan.subject, plan.tier.as_str(), &why);
        return Err(why);
    }

    let conn = open_udisks_connection()?;
    for step in &plan.steps {
        let res = match &step.kind {
            PlanStepKind::UdisksMount { device, read_only } => {
                let bp = udisks_block_object(&conn, device)?;
                if *read_only {
                    let mut tried = false;
                    let mut first_err = None;
                    if crate::ntfs_fstab::ntfs3g_installed() {
                        let mut opts = base_udisks_opts();
                        opts.insert("fstype", ZValue::Str("ntfs".into()));
                        opts.insert("options", ZValue::Str("ro".into()));
                        match conn.call_method(
                            Some(UDISKS_BUS),
                            bp.as_str(),
                            Some("org.freedesktop.UDisks2.Filesystem"),
                            "Mount",
                            &(opts,),
                        ) {
                            Ok(_) => {
                                tried = true;
                            }
                            Err(e) => {
                                first_err = Some(e.to_string());
                            }
                        }
                    }
                    if tried {
                        Ok(())
                    } else {
                        let mut opts = base_udisks_opts();
                        opts.insert("options", ZValue::Str("ro".into()));
                        conn.call_method(
                            Some(UDISKS_BUS),
                            bp.as_str(),
                            Some("org.freedesktop.UDisks2.Filesystem"),
                            "Mount",
                            &(opts,),
                        )
                        .map(|_| ())
                        .map_err(|e| first_err.unwrap_or_else(|| e.to_string()))
                    }
                } else {
                    let opts = base_udisks_opts();
                    conn.call_method(
                        Some(UDISKS_BUS),
                        bp.as_str(),
                        Some("org.freedesktop.UDisks2.Filesystem"),
                        "Mount",
                        &(opts,),
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string())
                }
            }
            PlanStepKind::UdisksUnmount { device } => {
                let bp = udisks_block_object(&conn, device)?;
                let opts = base_udisks_opts();
                conn.call_method(
                    Some(UDISKS_BUS),
                    bp.as_str(),
                    Some("org.freedesktop.UDisks2.Filesystem"),
                    "Unmount",
                    &(opts,),
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
            PlanStepKind::UdisksFormat {
                device,
                fs,
                label,
                quick,
                take_ownership,
            } => {
                let bp = udisks_block_object(&conn, device)?;
                let mut opts = base_udisks_opts();
                opts.insert("update-partition-type", ZValue::Bool(true));
                if !label.is_empty() {
                    opts.insert("label", ZValue::Str(label.as_str().into()));
                }
                if !quick {
                    opts.insert("erase", ZValue::Str("zero".into()));
                }
                if *take_ownership {
                    opts.insert("take-ownership", ZValue::Bool(true));
                }
                conn.call_method(
                    Some(UDISKS_BUS),
                    bp.as_str(),
                    Some("org.freedesktop.UDisks2.Block"),
                    "Format",
                    &(fs.as_str(), opts),
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
            PlanStepKind::UdisksDelete { device } => {
                let bp = udisks_block_object(&conn, device)?;
                let opts = base_udisks_opts();
                conn.call_method(
                    Some(UDISKS_BUS),
                    bp.as_str(),
                    Some("org.freedesktop.UDisks2.Partition"),
                    "Delete",
                    &(opts,),
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
            PlanStepKind::UdisksPartitionResize { device, size } => {
                let bp = udisks_block_object(&conn, device)?;
                let opts = base_udisks_opts();
                conn.call_method(
                    Some(UDISKS_BUS),
                    bp.as_str(),
                    Some("org.freedesktop.UDisks2.Partition"),
                    "Resize",
                    &(*size, opts),
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
            PlanStepKind::UdisksFsResize { device, size } => {
                let bp = udisks_block_object(&conn, device)?;
                let opts = base_udisks_opts();
                conn.call_method(
                    Some(UDISKS_BUS),
                    bp.as_str(),
                    Some("org.freedesktop.UDisks2.Filesystem"),
                    "Resize",
                    &(*size, opts),
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
            PlanStepKind::UdisksSetLabel { device, label } => {
                let bp = udisks_block_object(&conn, device)?;
                let opts = base_udisks_opts();
                conn.call_method(
                    Some(UDISKS_BUS),
                    bp.as_str(),
                    Some("org.freedesktop.UDisks2.Filesystem"),
                    "SetLabel",
                    &(label.as_str(), opts),
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
            PlanStepKind::UdisksSetFlags { device, flags } => {
                let bp = udisks_block_object(&conn, device)?;
                let opts = base_udisks_opts();
                conn.call_method(
                    Some(UDISKS_BUS),
                    bp.as_str(),
                    Some("org.freedesktop.UDisks2.Partition"),
                    "SetFlags",
                    &(*flags, opts),
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
            PlanStepKind::UdisksCreateAndFormat {
                disk_device,
                offset,
                size,
                part_type,
                fs,
                label,
                quick,
            } => {
                let bp = udisks_block_object(&conn, disk_device)?;
                let part_opts = base_udisks_opts();
                let mut fmt_opts = base_udisks_opts();
                fmt_opts.insert("update-partition-type", ZValue::Bool(true));
                if !label.is_empty() {
                    fmt_opts.insert("label", ZValue::Str(label.as_str().into()));
                }
                if !quick {
                    fmt_opts.insert("erase", ZValue::Str("zero".into()));
                }
                if matches!(fs.as_str(), "ext4" | "ext3" | "ext2" | "xfs" | "btrfs") {
                    fmt_opts.insert("take-ownership", ZValue::Bool(true));
                }
                conn.call_method(
                    Some(UDISKS_BUS),
                    bp.as_str(),
                    Some("org.freedesktop.UDisks2.PartitionTable"),
                    "CreatePartitionAndFormat",
                    &(
                        *offset,
                        *size,
                        part_type.as_str(),
                        "",
                        part_opts,
                        fs.as_str(),
                        fmt_opts,
                    ),
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
            PlanStepKind::UdisksFormatTable { device, style } => {
                let bp = udisks_block_object(&conn, device)?;
                let opts = base_udisks_opts();
                conn.call_method(
                    Some(UDISKS_BUS),
                    bp.as_str(),
                    Some("org.freedesktop.UDisks2.Block"),
                    "Format",
                    &(style.as_str(), opts),
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
            PlanStepKind::UdisksPowerOff { device } => {
                let dp = udisks_drive_object(&conn, device)?;
                let opts = base_udisks_opts();
                conn.call_method(
                    Some(UDISKS_BUS),
                    dp.as_str(),
                    Some("org.freedesktop.UDisks2.Drive"),
                    "PowerOff",
                    &(opts,),
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
            PlanStepKind::UdisksRepair { device } => {
                let bp = udisks_block_object(&conn, device)?;
                let opts = base_udisks_opts();
                conn.call_method(
                    Some(UDISKS_BUS),
                    bp.as_str(),
                    Some("org.freedesktop.UDisks2.Filesystem"),
                    "Repair",
                    &(opts,),
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
            PlanStepKind::ExplorerSetLetter { device, letter } => {
                set_explorer_letter(device, letter).map(|_| ())
            }
        };
        if let Err(e) = res {
            log_change("failed", &plan.action, &plan.subject, plan.tier.as_str(), &e);
            return Err(e);
        }
    }

    log_change(
        "done",
        &plan.action,
        &plan.subject,
        plan.tier.as_str(),
        &plan.result_text,
    );
    Ok(plan.result_text.clone())
}

pub fn fstab_paths_for(v: &Volume) -> Vec<String> {
    let fstab = env::var("NFUA_DISKMGMT_FSTAB")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/etc/fstab".into());
    let Ok(raw) = fs::read_to_string(Path::new(&fstab)) else {
        return Vec::new();
    };
    let uuid_key = if v.uuid.is_empty() {
        None
    } else {
        Some(format!("UUID={}", v.uuid))
    };
    let part_key = if v.partuuid.is_empty() {
        None
    } else {
        Some(format!("PARTUUID={}", v.partuuid))
    };
    let label_key = if v.label.is_empty() {
        None
    } else {
        Some(format!("LABEL={}", v.label))
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 2 || parts[0].starts_with('#') {
            continue;
        }
        let m = parts[0] == v.path
            || uuid_key
                .as_deref()
                .is_some_and(|k| k.eq_ignore_ascii_case(parts[0]))
            || part_key
                .as_deref()
                .is_some_and(|k| k.eq_ignore_ascii_case(parts[0]))
            || label_key.as_deref() == Some(parts[0]);
        if m {
            out.push(parts[1].replace("\\040", " "));
        }
    }
    out
}

#[cfg(test)]
mod label_tests {
    use super::check_label;

    #[test]
    fn test_check_label_edge_cases() {
        assert_eq!(check_label("data", "vfat").unwrap(), "DATA");
        assert!(check_label("Дані", "vfat").is_err(), "FAT32 labels must be ASCII");
        assert_eq!(check_label("Дані", "ext4").unwrap(), "Дані");
        assert_eq!(check_label("Мої фото", "ntfs").unwrap(), "Мої фото");
        // ext4 allows 16 bytes: 8 Ukrainian letters fit, 9 do not.
        assert!(check_label(&"ї".repeat(8), "ext4").is_ok());
        let err = check_label(&"ї".repeat(9), "ext4").unwrap_err();
        assert!(err.contains("bytes"), "{err}");
        assert!(check_label(&"a".repeat(17), "ext4").unwrap_err().contains("characters"));
        assert!(check_label("bad\u{7}bell", "ext4").is_err());
        assert!(check_label("-rf", "ext4").is_err());
        assert!(check_label("--help", "vfat").is_err());
        assert!(check_label("a/b", "ntfs").is_err());
        assert_eq!(check_label("", "ext4").unwrap(), "");
    }
}
