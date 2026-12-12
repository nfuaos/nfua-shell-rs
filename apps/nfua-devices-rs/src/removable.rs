//! Removable USB storage discovery (read-only).
//!
//! This one file is compiled into both `nfua-devices-rs` (`--removable`, `--eject`) and
//! `nfua-taskbar-rs` (tray icon + flyout, by `#[path]`), so both always agree on what may be
//! ejected. A disk counts only when **all** of these hold:
//! - it is a SCSI-style disk (`sd*`): never NVMe, MMC, loop, zram, dm, md or optical;
//! - the kernel says `removable == 1` and its sysfs path runs through a USB bus;
//! - it has media (size above 0);
//! - nothing on it, also through LUKS / LVM holders, is a system mount or active swap.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Test fixture root holding `sys/block`, `proc/mounts`, `proc/swaps` and `dev/disk/by-label`.
/// Honoured only inside a test harness.
pub const ENV_ROOT: &str = "NFUA_REMOVABLE_ROOT";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrivePartition {
    pub dev_name: String,
    pub dev_path: String,
    /// What is mounted: the partition itself or, for an unlocked volume, `/dev/mapper/...`.
    pub mounted_dev: String,
    pub mount_points: Vec<String>,
    pub label: String,
    /// An unlocked container sits on top, so it has to be locked before the power-off.
    pub unlocked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovableDrive {
    pub dev_name: String,
    pub dev_path: String,
    pub name: String,
    pub size_bytes: u64,
    pub partitions: Vec<DrivePartition>,
}

impl RemovableDrive {
    /// `Stick Co Ultra (32 GB)`
    pub fn title(&self) -> String {
        format!("{} ({})", self.name, capacity_label(self.size_bytes))
    }

    /// Second line of a drive row: volume labels and where they are mounted.
    pub fn places(&self) -> String {
        if self.partitions.is_empty() {
            return self.dev_path.clone();
        }
        let rows: Vec<String> = self
            .partitions
            .iter()
            .map(|p| {
                let name = if p.label.is_empty() { &p.dev_name } else { &p.label };
                match (p.mount_points.first(), p.label.is_empty()) {
                    (Some(mp), true) => mp.clone(),
                    (Some(mp), false) => format!("{name} — {mp}"),
                    (None, _) => format!("{name} (not mounted)"),
                }
            })
            .collect();
        rows.join(", ")
    }

    pub fn to_json(&self) -> Value {
        json!({
            "dev": self.dev_path,
            "name": self.name,
            "title": self.title(),
            "size_bytes": self.size_bytes,
            "mounted": self.partitions.iter().any(|p| !p.mount_points.is_empty()),
            "partitions": self.partitions.iter().map(|p| json!({
                "dev": p.dev_path,
                "mounts": p.mount_points,
                "label": p.label,
            })).collect::<Vec<_>>(),
        })
    }
}

/// Capacity as printed on the stick: sizes a little below a standard size get that size's name.
pub fn capacity_label(bytes: u64) -> String {
    const GB: f64 = 1e9;
    let gb = bytes as f64 / GB;
    if gb < 0.9 {
        return format!("{:.0} MB", bytes as f64 / 1e6);
    }
    let nominal = [1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0, 256.0, 512.0]
        .into_iter()
        .find(|n| gb <= *n && gb >= *n * 0.94)
        .unwrap_or(gb);
    if nominal >= 950.0 {
        let tb = format!("{:.1}", nominal / 1000.0);
        format!("{} TB", tb.trim_end_matches(".0"))
    } else {
        format!("{nominal:.0} GB")
    }
}

/// Undo `\040` (proc) and `\x20` (udev) escapes; works on bytes so UTF-8 names survive.
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' {
            if let Some(d) = s.get(i + 1..i + 4) {
                let v = match d.strip_prefix('x') {
                    Some(hex) => u8::from_str_radix(hex, 16),
                    None => u8::from_str_radix(d, 8),
                };
                if let Ok(v) = v {
                    out.push(v);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn read_trimmed(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn parse_mounts(text: &str) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for line in text.lines() {
        let mut cols = line.split_whitespace();
        if let (Some(dev), Some(mnt)) = (cols.next(), cols.next()) {
            if dev.starts_with("/dev/") {
                map.entry(unescape(dev)).or_default().push(unescape(mnt));
            }
        }
    }
    map
}

fn is_system_mount(mp: &str) -> bool {
    const EXACT: &[&str] = &["/", "/home", "/usr", "/var", "/etc", "/opt", "/srv", "/root", "/efi"];
    EXACT.contains(&mp) || mp == "/boot" || mp.starts_with("/boot/")
}

/// True when a component of the real sysfs path is a USB root hub (`usb1`, `usb2`, ...).
fn on_usb_bus(canonical: &Path) -> bool {
    canonical.components().any(|c| match c {
        Component::Normal(n) => n
            .to_str()
            .and_then(|s| s.strip_prefix("usb"))
            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())),
        _ => false,
    })
}

struct Scan {
    sys_block: PathBuf,
    mounts: HashMap<String, Vec<String>>,
    swaps: HashSet<String>,
    labels: HashMap<String, String>,
}

impl Scan {
    /// Device paths of everything stacked on `dir` (a disk or partition in sysfs): LUKS, LVM, RAID.
    fn stacked(&self, dir: &Path, depth: u8, out: &mut Vec<String>) {
        if depth == 0 {
            return;
        }
        for h in names_in(&dir.join("holders")) {
            let hdir = self.sys_block.join(&h);
            let dm = read_trimmed(&hdir.join("dm/name"));
            if !dm.is_empty() {
                out.push(format!("/dev/mapper/{dm}"));
            }
            out.push(format!("/dev/{h}"));
            self.stacked(&hdir, depth - 1, out);
        }
    }

    /// `None` when the volume belongs to the running system.
    fn volume(&self, name: &str, dir: &Path) -> Option<DrivePartition> {
        let dev_path = format!("/dev/{name}");
        let mut stacked = Vec::new();
        self.stacked(dir, 8, &mut stacked);
        let mut mounted_dev = dev_path.clone();
        let mut mount_points: Vec<String> = Vec::new();
        for dev in std::iter::once(&dev_path).chain(stacked.iter()) {
            if self.swaps.contains(dev) {
                return None;
            }
            if let Some(mps) = self.mounts.get(dev) {
                if mps.iter().any(|m| is_system_mount(m)) {
                    return None;
                }
                if mount_points.is_empty() {
                    mounted_dev = dev.clone();
                }
                mount_points.extend(mps.iter().cloned());
            }
        }
        Some(DrivePartition {
            dev_name: name.to_string(),
            label: self.labels.get(name).cloned().unwrap_or_default(),
            unlocked: !stacked.is_empty(),
            dev_path,
            mounted_dev,
            mount_points,
        })
    }

    fn drive(&self, name: &str) -> Option<RemovableDrive> {
        let dir = self.sys_block.join(name);
        if !name.starts_with("sd")
            || read_trimmed(&dir.join("removable")) != "1"
            || !on_usb_bus(&fs::canonicalize(&dir).ok()?)
        {
            return None;
        }
        let sectors: u64 = read_trimmed(&dir.join("size")).parse().unwrap_or(0);
        if sectors == 0 {
            return None;
        }
        // The whole disk is a volume too: a filesystem without a partition table.
        let whole = self.volume(name, &dir)?;
        let mut partitions = Vec::new();
        for part in names_in(&dir) {
            if part.starts_with(name) && dir.join(&part).join("partition").exists() {
                partitions.push(self.volume(&part, &dir.join(&part))?);
            }
        }
        if partitions.is_empty() && (!whole.mount_points.is_empty() || whole.unlocked) {
            partitions.push(whole);
        }
        let vendor = read_trimmed(&dir.join("device/vendor"));
        let model = read_trimmed(&dir.join("device/model"));
        let label = if model.to_lowercase().starts_with(&vendor.to_lowercase()) {
            model
        } else {
            format!("{vendor} {model}").trim().to_string()
        };
        Some(RemovableDrive {
            dev_name: name.to_string(),
            dev_path: format!("/dev/{name}"),
            name: if label.is_empty() { "USB drive".into() } else { label },
            size_bytes: sectors.saturating_mul(512),
            partitions,
        })
    }
}

/// Snapshot of `/proc/mounts`, `/proc/swaps`, `/dev/disk/by-label`, and `/sys/block`
/// captured once so callers scanning both USB disks and SD cards never re-read those tables.
#[allow(dead_code)]
pub(crate) struct SysBlockScan {
    pub(crate) drives: Vec<RemovableDrive>,
    pub(crate) block_names: Vec<String>,
    pub(crate) mounts: HashMap<String, Vec<String>>,
    pub(crate) swaps: HashSet<String>,
    pub(crate) labels: HashMap<String, String>,
}

/// Scan below `root` (`/` on a real machine), returning the shared sysfs/proc tables too.
#[allow(dead_code)]
pub(crate) fn scan_with_tables_in(root: &Path) -> Option<SysBlockScan> {
    let by_label = root.join("dev/disk/by-label");
    let labels = names_in(&by_label)
        .into_iter()
        .filter_map(|l| {
            let target = fs::read_link(by_label.join(&l)).ok()?;
            let dev = target.file_name()?.to_string_lossy().into_owned();
            Some((dev, unescape(&l)))
        })
        .collect();
    let swaps = fs::read_to_string(root.join("proc/swaps")).unwrap_or_default();
    // Without the mount table the system disk cannot be told apart: offer nothing.
    let mounts = fs::read_to_string(root.join("proc/mounts")).ok()?;
    let scan = Scan {
        sys_block: root.join("sys/block"),
        mounts: parse_mounts(&mounts),
        swaps: swaps
            .lines()
            .filter_map(|l| l.split_whitespace().next().map(unescape))
            .collect(),
        labels,
    };
    let block_names = names_in(&scan.sys_block);
    let drives = block_names
        .iter()
        .filter_map(|n| scan.drive(n))
        .collect();
    Some(SysBlockScan {
        drives,
        block_names,
        mounts: scan.mounts,
        swaps: scan.swaps,
        labels: scan.labels,
    })
}

/// Scan below `root` (`/` on a real machine).
pub fn scan_in(root: &Path) -> Vec<RemovableDrive> {
    scan_with_tables_in(root).map(|s| s.drives).unwrap_or_default()
}

pub fn scan() -> Vec<RemovableDrive> {
    let root = env::var_os(ENV_ROOT)
        .filter(|r| !r.is_empty() && nfua_common_rs::paths::in_test())
        .map_or_else(|| PathBuf::from("/"), PathBuf::from);
    scan_in(&root)
}

#[cfg(test)]
pub mod fixture {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fake machine laid out like real sysfs: `/sys/block/X` links into `/sys/devices/...`.
    pub struct Machine(pub PathBuf);

    impl Machine {
        pub fn new() -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let root = env::temp_dir().join(format!(
                "nfua-removable-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&root);
            for d in ["sys/block", "proc", "dev/disk/by-label"] {
                fs::create_dir_all(root.join(d)).unwrap();
            }
            fs::write(root.join("proc/swaps"), "Filename Type Size Used Priority\n").unwrap();
            fs::write(root.join("proc/mounts"), "").unwrap();
            Self(root)
        }

        /// `bus` is the part of the device path that tells the transport.
        pub fn disk(&self, bus: &str, name: &str, removable: bool, sectors: u64, parts: &[&str]) {
            let real = self.0.join("sys/devices").join(bus).join("block").join(name);
            fs::create_dir_all(real.join("device")).unwrap();
            fs::write(real.join("removable"), if removable { "1\n" } else { "0\n" }).unwrap();
            fs::write(real.join("size"), format!("{sectors}\n")).unwrap();
            fs::write(real.join("device/vendor"), "Stick Co \n").unwrap();
            fs::write(real.join("device/model"), "Ultra           \n").unwrap();
            for p in parts {
                fs::create_dir_all(real.join(p).join("holders")).unwrap();
                fs::write(real.join(p).join("partition"), "1\n").unwrap();
            }
            symlink(&real, self.0.join("sys/block").join(name)).unwrap();
        }

        pub fn mounts(&self, text: &str) {
            fs::write(self.0.join("proc/mounts"), text).unwrap();
        }
    }

    impl Drop for Machine {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::Machine;
    use super::*;

    const USB: &str = "pci0000:00/0000:00:14.0/usb1/1-2/1-2:1.0/host6/target6:0:0/6:0:0:0";
    const SATA: &str = "pci0000:00/0000:02:00.1/ata1/host0/target0:0:0/0:0:0:0";
    const STICK: u64 = 60_063_744; // a "32 GB" stick

    fn devs(m: &Machine) -> Vec<String> {
        scan_in(&m.0).into_iter().map(|d| d.dev_name).collect()
    }

    #[test]
    fn test_usb_stick_is_found_with_name_capacity_and_mounts() {
        let m = Machine::new();
        m.disk(USB, "sde", true, STICK, &["sde1"]);
        m.mounts("/dev/sde1 /run/media/user/MY\\040STICK vfat rw 0 0\n");
        std::os::unix::fs::symlink("../../sde1", m.0.join("dev/disk/by-label/MY\\x20STICK")).unwrap();
        let d = scan_in(&m.0);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].title(), "Stick Co Ultra (32 GB)");
        assert_eq!(d[0].dev_path, "/dev/sde");
        assert_eq!(d[0].partitions[0].mount_points, ["/run/media/user/MY STICK"]);
        assert_eq!(d[0].places(), "MY STICK — /run/media/user/MY STICK");
        assert_eq!(d[0].to_json()["mounted"], true);
    }

    #[test]
    fn test_internal_and_virtual_disks_are_rejected() {
        let m = Machine::new();
        // `removable` is set everywhere on purpose: the transport and name rules must hold alone.
        m.disk("pci0000:00/0000:04:00.0/nvme/nvme0", "nvme0n1", true, STICK, &["nvme0n1p1"]);
        m.disk(SATA, "sda", true, STICK, &["sda1"]);
        m.disk("virtual", "loop0", true, STICK, &[]);
        m.disk("virtual", "zram0", true, STICK, &[]);
        m.disk("virtual", "dm-0", true, STICK, &[]);
        m.disk("pci0000:00/usb2/2-1/host8", "sr0", true, STICK, &[]);
        m.disk("pci0000:00/mmc_host/mmc0", "mmcblk0", true, STICK, &[]);
        // Non-removable SATA, a fixed USB disk and an empty card reader.
        m.disk(SATA, "sdb", false, STICK, &["sdb1"]);
        m.disk("pci0000:00/usb2/2-1/host9", "sdc", false, STICK, &["sdc1"]);
        m.disk("pci0000:00/usb2/2-2/host10", "sdd", true, 0, &[]);
        assert!(devs(&m).is_empty(), "{:?}", devs(&m));
    }

    #[test]
    fn test_usb_word_elsewhere_in_the_path_is_not_a_usb_bus() {
        assert!(on_usb_bus(Path::new("/sys/devices/pci0/usb12/12-1/block/sde")));
        assert!(!on_usb_bus(Path::new("/sys/devices/usbstorage/ata1/block/sda")));
        assert!(!on_usb_bus(Path::new("/sys/devices/usb/ata1/block/sda")));
    }

    #[test]
    fn test_system_disk_on_usb_is_rejected() {
        for mp in ["/", "/boot", "/boot/efi", "/home", "/usr", "/var"] {
            let m = Machine::new();
            m.disk(USB, "sde", true, STICK, &["sde1", "sde2"]);
            // The system mount is not the only one of the partition, nor the last.
            m.mounts(&format!("/dev/sde2 {mp} ext4 rw 0 0\n/dev/sde2 /mnt/x ext4 rw 0 0\n"));
            assert!(devs(&m).is_empty(), "{mp}");
        }
        let m = Machine::new();
        m.disk(USB, "sde", true, STICK, &["sde1"]);
        fs::write(m.0.join("proc/swaps"), "Filename Type\n/dev/sde1 partition 1 0 -2\n").unwrap();
        assert!(devs(&m).is_empty(), "active swap");
        fs::remove_file(m.0.join("proc/swaps")).unwrap();
        assert_eq!(devs(&m), ["sde"]);
        fs::remove_file(m.0.join("proc/mounts")).unwrap();
        assert!(devs(&m).is_empty(), "no mount table: fail closed");
    }

    #[test]
    fn test_encrypted_volumes_follow_their_holders() {
        let m = Machine::new();
        m.disk(USB, "sde", true, STICK, &["sde1"]);
        m.disk("virtual", "dm-3", false, STICK, &[]);
        fs::create_dir_all(m.0.join("sys/block/dm-3/dm")).unwrap();
        fs::write(m.0.join("sys/block/dm-3/dm/name"), "luks-1\n").unwrap();
        fs::write(m.0.join("sys/block/sde/sde1/holders/dm-3"), "").unwrap();

        m.mounts("/dev/mapper/luks-1 /run/media/user/SAFE ext4 rw 0 0\n");
        let d = scan_in(&m.0);
        assert_eq!(d[0].partitions[0].mounted_dev, "/dev/mapper/luks-1");
        assert!(d[0].partitions[0].unlocked);

        m.mounts("/dev/mapper/luks-1 / ext4 rw 0 0\n");
        assert!(devs(&m).is_empty(), "encrypted system root on USB");
    }

    #[test]
    fn test_whole_disk_filesystem_and_unmounted_stick() {
        let m = Machine::new();
        m.disk(USB, "sde", true, STICK, &[]);
        assert_eq!(scan_in(&m.0)[0].places(), "/dev/sde");
        m.mounts("/dev/sde /mnt/stick vfat rw 0 0\n");
        assert_eq!(scan_in(&m.0)[0].places(), "/mnt/stick");
        m.mounts("/dev/sde / vfat rw 0 0\n");
        assert!(devs(&m).is_empty());
    }

    #[test]
    fn test_capacity_labels() {
        assert_eq!(capacity_label(30_752_636_928), "32 GB");
        assert_eq!(capacity_label(15_518_924_800), "16 GB");
        assert_eq!(capacity_label(123_060_879_360), "128 GB");
        assert_eq!(capacity_label(100_000_000_000), "100 GB");
        assert_eq!(capacity_label(1_000_204_886_016), "1 TB");
        assert_eq!(capacity_label(1_500_000_000_000), "1.5 TB");
        assert_eq!(capacity_label(64_000_000), "64 MB");
    }
}
