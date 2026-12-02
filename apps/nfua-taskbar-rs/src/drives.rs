//! Removable USB / SD drive monitor and safe-eject engine (`drives.py` parity).
//!
//! - Scans `/sys/block` + `/proc/mounts` (or a test root override) to detect removable
//!   USB/SD/MMC drives that have a non-zero capacity or mounted/mountable partitions.
//! - Identifies busy holder processes from `/proc/<pid>/{cwd,fd/*}` when unmount fails.
//! - Ejects via `udisksctl unmount -b <part>` followed by `udisksctl power-off -b <drive>`
//!   on a background thread (never touches real drives in automation / dry-run sessions!).
//! - Sends a desktop notification ("Safe To Remove Hardware" or busy warning).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrivePartition {
    pub dev_name: String,
    pub dev_path: String,
    pub mount_point: Option<String>,
    pub label: String,
    pub fs_type: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovableDrive {
    pub id: String,
    pub dev_name: String,
    pub dev_path: String,
    pub name: String,
    pub vendor: String,
    pub model: String,
    pub size_bytes: u64,
    pub partitions: Vec<DrivePartition>,
}

impl RemovableDrive {
    pub fn display_title(&self) -> String {
        if !self.name.trim().is_empty() {
            self.name.clone()
        } else {
            format!("Removable Drive ({})", self.dev_name)
        }
    }

    pub fn size_label(&self) -> String {
        format_bytes(self.size_bytes)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "dev": self.dev_path,
            "name": self.display_title(),
            "vendor": self.vendor,
            "model": self.model,
            "size_bytes": self.size_bytes,
            "size": self.size_label(),
            "partitions": self.partitions.iter().map(|p| json!({
                "dev": p.dev_path,
                "mount": p.mount_point,
                "label": p.label,
                "fs_type": p.fs_type,
                "size_bytes": p.size_bytes,
            })).collect::<Vec<_>>(),
        })
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.1} TB", b / TB)
    } else if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.0} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn unescape_mount_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = &s[i + 1..i + 4];
            if oct.bytes().all(|c| (b'0'..=b'7').contains(&c)) {
                if let Ok(val) = u8::from_str_radix(oct, 8) {
                    out.push(val as char);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Parse `/proc/mounts` into `device_path -> (mount_point, fs_type)`.
pub fn parse_proc_mounts(content: &str) -> HashMap<String, (String, String)> {
    let mut map = HashMap::new();
    for line in content.lines() {
        let mut cols = line.split_whitespace();
        let (Some(dev), Some(mnt), Some(fstype)) = (cols.next(), cols.next(), cols.next()) else {
            continue;
        };
        if !dev.starts_with("/dev/") {
            continue;
        }
        map.insert(
            dev.to_string(),
            (unescape_mount_path(mnt), fstype.to_string()),
        );
    }
    map
}

fn read_trimmed(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn read_sectors_bytes(path: &Path) -> u64 {
    read_trimmed(path)
        .parse::<u64>()
        .unwrap_or(0)
        .saturating_mul(512)
}

fn device_labels_by_dev(by_label_dir: &Path) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let Ok(rd) = fs::read_dir(by_label_dir) else {
        return out;
    };
    for ent in rd.flatten() {
        let label = unescape_mount_path(&ent.file_name().to_string_lossy());
        if let Ok(target) = fs::canonicalize(ent.path()) {
            out.insert(target.to_string_lossy().into_owned(), label);
        }
    }
    out
}

fn is_usb_or_mmc_path(dev_dir: &Path) -> bool {
    let canon = fs::canonicalize(dev_dir)
        .unwrap_or_else(|_| dev_dir.to_path_buf())
        .to_string_lossy()
        .to_lowercase();
    canon.contains("/usb") || canon.contains("/mmc")
}

/// Scan `sys_block` (e.g. `/sys/block`) + `mounts_path` (e.g. `/proc/mounts`) for removable drives.
pub fn scan_removable_drives_in(
    sys_block: &Path,
    mounts_path: &Path,
    by_label_dir: &Path,
) -> Vec<RemovableDrive> {
    let mounts_txt = fs::read_to_string(mounts_path).unwrap_or_default();
    let mounts = parse_proc_mounts(&mounts_txt);
    let labels = device_labels_by_dev(by_label_dir);

    let Ok(rd) = fs::read_dir(sys_block) else {
        return Vec::new();
    };

    let mut drives: BTreeMap<String, RemovableDrive> = BTreeMap::new();
    for ent in rd.flatten() {
        let dev_name = ent.file_name().to_string_lossy().into_owned();
        if dev_name.starts_with("loop")
            || dev_name.starts_with("ram")
            || dev_name.starts_with("zram")
            || dev_name.starts_with("dm-")
            || dev_name.starts_with("md")
            || dev_name.starts_with("sr")
        {
            continue;
        }
        let dir = ent.path();
        let rm = read_trimmed(&dir.join("removable")) == "1";
        let usb_or_mmc = is_usb_or_mmc_path(&dir);
        if !rm && !usb_or_mmc {
            continue;
        }
        let size_bytes = read_sectors_bytes(&dir.join("size"));
        if size_bytes == 0 {
            continue;
        }

        // Skip any device mounted as `/` or `/boot` or `/boot/efi` (system disk safety!)
        let dev_path = format!("/dev/{dev_name}");
        let mut partitions = Vec::new();
        let mut is_system_disk = false;

        if let Ok(sub_rd) = fs::read_dir(&dir) {
            let mut part_names: Vec<String> = sub_rd
                .flatten()
                .filter_map(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    if n.starts_with(&dev_name) && n.len() > dev_name.len() && e.path().join("partition").exists() {
                        Some(n)
                    } else {
                        None
                    }
                })
                .collect();
            part_names.sort();

            for pname in part_names {
                let pdev = format!("/dev/{pname}");
                let (mnt, fstype) = mounts
                    .get(&pdev)
                    .map(|(m, f)| (Some(m.clone()), f.clone()))
                    .unwrap_or((None, String::new()));
                if let Some(ref mp) = mnt {
                    if mp == "/" || mp == "/boot" || mp == "/boot/efi" || mp == "/home" {
                        is_system_disk = true;
                    }
                }
                let psize = read_sectors_bytes(&dir.join(&pname).join("size"));
                let label = labels.get(&pdev).cloned().unwrap_or_default();
                partitions.push(DrivePartition {
                    dev_name: pname,
                    dev_path: pdev,
                    mount_point: mnt,
                    label,
                    fs_type: fstype,
                    size_bytes: psize,
                });
            }
        }

        // Also check superfloppy (filesystem directly on whole block device, e.g. /dev/sde)
        if partitions.is_empty() {
            if let Some((mp, fstype)) = mounts.get(&dev_path) {
                if mp == "/" || mp == "/boot" || mp == "/boot/efi" || mp == "/home" {
                    is_system_disk = true;
                }
                let label = labels.get(&dev_path).cloned().unwrap_or_default();
                partitions.push(DrivePartition {
                    dev_name: dev_name.clone(),
                    dev_path: dev_path.clone(),
                    mount_point: Some(mp.clone()),
                    label,
                    fs_type: fstype.clone(),
                    size_bytes,
                });
            }
        }

        if is_system_disk {
            continue;
        }

        let vendor = read_trimmed(&dir.join("device").join("vendor"));
        let model = read_trimmed(&dir.join("device").join("model"));
        let name = match (vendor.is_empty(), model.is_empty()) {
            (false, false) => format!("{vendor} {model}"),
            (true, false) => model.clone(),
            (false, true) => vendor.clone(),
            (true, true) => format!("USB Drive ({dev_name})"),
        };

        drives.insert(
            dev_name.clone(),
            RemovableDrive {
                id: dev_name.clone(),
                dev_name,
                dev_path,
                name,
                vendor,
                model,
                size_bytes,
                partitions,
            },
        );
    }

    drives.into_values().collect()
}

pub fn scan_removable_drives() -> Vec<RemovableDrive> {
    scan_removable_drives_in(
        Path::new("/sys/block"),
        Path::new("/proc/mounts"),
        Path::new("/dev/disk/by-label"),
    )
}

/// Find process names holding open files or working directories under `mount_point`.
pub fn holders_of_mount(mount_point: &str) -> Vec<String> {
    if mount_point.is_empty() || mount_point == "/" {
        return Vec::new();
    }
    let prefix = format!("{}/", mount_point.trim_end_matches('/'));
    let my_pid = std::process::id();
    let mut names = BTreeSet::new();

    let Ok(rd) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    for ent in rd.flatten() {
        let fname = ent.file_name();
        let Some(s) = fname.to_str() else { continue };
        let Ok(pid) = s.parse::<u32>() else { continue };
        if pid == my_pid {
            continue;
        }
        let base = ent.path();
        let mut hit = false;
        if let Ok(cwd) = fs::read_link(base.join("cwd")) {
            let cs = cwd.to_string_lossy();
            if cs == mount_point || cs.starts_with(&prefix) {
                hit = true;
            }
        }
        if !hit {
            if let Ok(fds) = fs::read_dir(base.join("fd")) {
                for fd_ent in fds.flatten().take(2000) {
                    if let Ok(target) = fs::read_link(fd_ent.path()) {
                        let ts = target.to_string_lossy();
                        if ts == mount_point || ts.starts_with(&prefix) {
                            hit = true;
                            break;
                        }
                    }
                }
            }
        }
        if hit {
            let comm = read_trimmed(&base.join("comm"));
            if !comm.is_empty() {
                names.insert(comm);
            }
        }
    }
    names.into_iter().collect()
}

fn send_desktop_notification(summary: &str, body: &str) {
    let mut cmd = Command::new("notify-send");
    cmd.args(["-a", "Taskbar", summary, body])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _ = nfua_common_rs::paths::spawn_reaped(&mut cmd);
}

/// Safely unmount all mounted partitions of `drive` and power off the drive via `udisksctl`
/// on a background thread. Respects `dryrun`: in dry-run / automation mode, never invokes `udisksctl`.
pub fn eject_drive_async(drive: RemovableDrive, dryrun: bool) {
    if dryrun {
        return;
    }
    let _ = thread::Builder::new()
        .name(format!("eject-{}", drive.dev_name))
        .spawn(move || {
            let title = drive.display_title();
            for part in &drive.partitions {
                if let Some(ref mp) = part.mount_point {
                    let out = Command::new("udisksctl")
                        .args(["unmount", "--no-user-interaction", "-b", &part.dev_path])
                        .stdin(Stdio::null())
                        .output();
                    let ok = out.as_ref().is_ok_and(|o| o.status.success());
                    if !ok {
                        let busy = holders_of_mount(mp);
                        let body = if !busy.is_empty() {
                            format!(
                                "{title} is currently in use by: {}. Close those programs and try again.",
                                busy.join(", ")
                            )
                        } else {
                            let err = out
                                .ok()
                                .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| "Device is busy".into());
                            format!("Cannot eject {title}: {err}")
                        };
                        send_desktop_notification("Problem Ejecting Hardware", &body);
                        return;
                    }
                }
            }

            let po = Command::new("udisksctl")
                .args(["power-off", "--no-user-interaction", "-b", &drive.dev_path])
                .stdin(Stdio::null())
                .output();
            if po.as_ref().is_ok_and(|o| o.status.success()) {
                send_desktop_notification(
                    "Safe To Remove Hardware",
                    &format!("The '{title}' device can now be safely removed from the computer."),
                );
            } else {
                let err = po
                    .ok()
                    .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "Power-off failed".into());
                send_desktop_notification(
                    "Problem Ejecting Hardware",
                    &format!("Unmounted {title}, but power-off failed: {err}"),
                );
            }
        });
}

#[allow(dead_code)]
pub fn default_sysfs_paths() -> (PathBuf, PathBuf, PathBuf) {
    (
        PathBuf::from("/sys/block"),
        PathBuf::from("/proc/mounts"),
        PathBuf::from("/dev/disk/by-label"),
    )
}
